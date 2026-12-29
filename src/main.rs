mod api;
mod config;
mod db;
mod models;
mod services;
mod voice;

use std::net::SocketAddr;
use std::sync::Arc;
use serenity::all::{Client, GatewayIntents, Ready};
use serenity::async_trait;
use serenity::client::EventHandler;
use songbird::SerenityInit;
use tracing::{error, info};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

use crate::api::AppState;
use crate::config::AppConfig;
use crate::services::ingestion::{IngestionQueueService, YtDlpMetadataExtractor};
use crate::services::lyrics::LyricsService;
use crate::voice::manager::VoiceManager;
use crate::voice::playback::VoiceManagerSink;

struct BotEventHandler;

#[async_trait]
impl EventHandler for BotEventHandler {
    async fn ready(&self, _: serenity::client::Context, ready: Ready) {
        info!("[Discord] Gateway ready! Logged in as: {}#{}", ready.user.name, ready.user.discriminator.map(|d| d.to_string()).unwrap_or_default());
    }
}

fn init_tracing(config: &AppConfig) {
    let default_filter =
        if config.discord_profile == "DEV" || config.log_level.to_uppercase() == "DEBUG" {
            "musicbot=debug,tower_http=debug,axum=debug,songbird=info"
        } else {
            "musicbot=info,tower_http=info,songbird=info"
        };

    let env_filter = std::env::var("RUST_LOG").unwrap_or_else(|_| default_filter.to_string());
    let use_json = config.discord_profile == "PROD"
        || std::env::var("LOG_FORMAT")
            .map(|v| v.eq_ignore_ascii_case("json"))
            .unwrap_or(false);

    if use_json {
        tracing_subscriber::registry()
            .with(tracing_subscriber::EnvFilter::new(env_filter))
            .with(
                tracing_subscriber::fmt::layer()
                    .json()
                    .with_current_span(true)
                    .with_span_list(false),
            )
            .init();
    } else {
        tracing_subscriber::registry()
            .with(tracing_subscriber::EnvFilter::new(env_filter))
            .with(tracing_subscriber::fmt::layer())
            .init();
    }
}

async fn build_app_router(
    config: &AppConfig,
    pool: sqlx::SqlitePool,
) -> Result<(axum::Router, Client), Box<dyn std::error::Error + Send + Sync>> {
    let intents = GatewayIntents::GUILDS
        | GatewayIntents::GUILD_VOICE_STATES
        | GatewayIntents::GUILD_MEMBERS;

    let songbird_manager = songbird::Songbird::serenity();
    let discord_client = Client::builder(&config.discord_token, intents)
        .event_handler(BotEventHandler)
        .register_songbird_with(songbird_manager.clone())
        .await?;

    let serenity_cache = discord_client.cache.clone();
    let voice_mgr = Arc::new(VoiceManager::new(
        songbird_manager,
        serenity_cache.clone(),
        pool.clone(),
        config.default_volume,
    ));

    let ingestion_svc = Arc::new(IngestionQueueService::new(
        config.ingestion.clone(),
        Arc::new(YtDlpMetadataExtractor),
        Arc::new(VoiceManagerSink(voice_mgr.clone())),
    ));
    ingestion_svc.clone().start_workers();

    let persisted_theme = db::get_bot_setting(&pool, api::admin_routes::ACTIVE_THEME_SETTING_KEY)
        .await
        .filter(|value| api::admin_routes::is_supported_theme(value))
        .unwrap_or_else(|| api::admin_routes::DEFAULT_THEME.to_string());
    let (theme_tx, _) = tokio::sync::watch::channel(persisted_theme);

    let lyrics_svc = Arc::new(LyricsService::new());
    let app_state = AppState {
        config: config.clone(),
        pool,
        voice_mgr,
        ingestion_svc,
        lyrics_svc,
        http_client: reqwest::Client::builder().build().unwrap_or_default(),
        serenity_cache,
        mobile_auth_pending: Arc::new(std::sync::RwLock::new(std::collections::HashMap::new())),
        theme_tx,
    };

    Ok((api::create_router(app_state), discord_client))
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let config = match AppConfig::load() {
        Ok(cfg) => cfg,
        Err(e) => {
            eprintln!("[Startup Error] Failed to load configuration: {:?}", e);
            return Err(e);
        }
    };
    crate::services::ai::configure_default_model(&config.ai_model);

    init_tracing(&config);
    install_panic_hook();

    info!("Starting MusicBot (Rust Engine)...");
    info!("Active Discord Profile: {}", config.discord_profile);
    info!("Log Level: {}", config.log_level);
    info!("API Listening on {}:{}", config.host, config.port);
    crate::services::youtube::log_ytdlp_runtime_diagnostics();
    tokio::spawn(crate::services::ytdlp_worker::warm_up_worker());

    let pool = db::init_db(&config.database_url).await?;
    info!("Database initialized at {}", config.database_url);

    let (router, mut discord_client) = build_app_router(&config, pool).await?;

    tokio::spawn(async move {
        if let Err(e) = discord_client.start().await {
            error!("[Discord] Client runtime error: {:?}", e);
        }
    });

    let addr: SocketAddr = format!("{}:{}", config.host, config.port).parse()?;
    let listener = match tokio::net::TcpListener::bind(addr).await {
        Ok(l) => l,
        Err(e) => {
            error!("[Server] Failed to bind to http://{}: {}. (Port {} may already be in use)", addr, e, config.port);
            return Err(e.into());
        }
    };
    info!("MusicBot HTTP Server running at http://{}", addr);

    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown_signal())
        .await?;

    info!("MusicBot HTTP server completed serving. Main exiting cleanly.");
    Ok(())
}

async fn wait_for_ctrl_c() {
    match tokio::signal::ctrl_c().await {
        Ok(()) => info!("[Shutdown] Ctrl+C signal received!"),
        Err(err) => error!("[Shutdown] Failed to listen for Ctrl+C signal: {}", err),
    }
}

#[cfg(unix)]
async fn wait_for_terminate() {
    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .expect("failed to install signal handler")
        .recv()
        .await;
}

#[cfg(not(unix))]
async fn wait_for_terminate() {
    std::future::pending::<()>().await;
}

async fn shutdown_signal() {
    let reason = tokio::select! {
        () = wait_for_ctrl_c() => "Ctrl+C",
        () = wait_for_terminate() => "SIGTERM",
    };
    info!("[Shutdown] Shutdown triggered via {}; shutting down gracefully...", reason);
}

fn install_panic_hook() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic_info| {
        let location = panic_info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "unknown".to_string());

        let payload = if let Some(s) = panic_info.payload().downcast_ref::<&str>() {
            *s
        } else if let Some(s) = panic_info.payload().downcast_ref::<String>() {
            s.as_str()
        } else {
            "non-string panic payload"
        };

        let backtrace = std::backtrace::Backtrace::force_capture();
        error!(
            target: "musicbot::panic",
            location = %location,
            payload = %payload,
            backtrace = %backtrace,
            "[PANIC] Unrecoverable panic at {}: {}",
            location,
            payload
        );

        default_hook(panic_info);
    }));
}
