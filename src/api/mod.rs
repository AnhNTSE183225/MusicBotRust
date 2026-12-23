pub mod admin_routes;
pub mod ai_routes;
pub mod auth;
pub mod auth_routes;
pub mod playlist_routes;
pub mod queue_routes;
pub mod schedule_routes;

use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::Instant;
use axum::{
    extract::Request,
    http::{header, Method},
    middleware::{self, Next},
    response::Response,
    routing::{delete, get, post, put},
    Router,
};
use reqwest::Client;
use serenity::all::{Cache, Http};
use sqlx::SqlitePool;
use tower_http::cors::{Any, CorsLayer};
use tower_http::trace::TraceLayer;
use tracing::{info, warn};
use crate::config::AppConfig;
use crate::services::ingestion::IngestionQueueService;
use crate::services::lyrics::LyricsService;
use crate::services::schedule::ScheduleService;
use crate::voice::manager::VoiceManager;

#[derive(Clone)]
pub struct AppState {
    pub config: AppConfig,
    pub pool: SqlitePool,
    pub voice_mgr: Arc<VoiceManager>,
    pub ingestion_svc: Arc<IngestionQueueService>,
    pub lyrics_svc: Arc<LyricsService>,
    pub schedule_svc: Arc<ScheduleService>,
    pub http_client: Client,
    pub discord_http: Arc<Http>,
    pub serenity_cache: Arc<Cache>,
    pub mobile_auth_pending: Arc<RwLock<HashMap<String, (String, Instant)>>>,
}

pub fn create_router(state: AppState) -> Router {
    // Build permissive CORS layer
    let cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::DELETE,
            Method::OPTIONS,
        ])
        .allow_headers([
            header::AUTHORIZATION,
            header::CONTENT_TYPE,
            header::ACCEPT,
            header::ORIGIN,
        ]);

    Router::new()
        .route("/login", get(auth_routes::login))
        .route("/api/login", get(auth_routes::login))
        .route("/callback", get(auth_routes::callback))
        .route("/auth/mobile/poll", get(auth_routes::poll_mobile_auth))
        .route("/api/auth/mobile/poll", get(auth_routes::poll_mobile_auth))
        .route("/api/me", get(auth_routes::get_me))
        .route("/api/logout", post(auth_routes::logout))
        .route("/api/guilds", get(auth_routes::get_guilds))
        .route("/api/voice_status", get(auth_routes::get_voice_status))
        .route("/api/queue/{guild_id}", get(queue_routes::get_queue).post(queue_routes::add_song))
        .route("/api/stream/{guild_id}", get(queue_routes::stream_queue))
        .route("/api/controls/{guild_id}/skip", post(queue_routes::control_skip))
        .route("/api/controls/{guild_id}/skipto", post(queue_routes::control_skipto))
        .route("/api/controls/{guild_id}/remove", post(queue_routes::control_remove))
        .route("/api/controls/{guild_id}/clear", post(queue_routes::control_clear))
        .route("/api/controls/{guild_id}/join", post(queue_routes::control_join))
        .route("/api/controls/{guild_id}/stop", post(queue_routes::control_stop))
        .route("/api/controls/{guild_id}/pause", post(queue_routes::control_pause))
        .route("/api/controls/{guild_id}/resume", post(queue_routes::control_resume))
        .route("/api/controls/{guild_id}/loop", post(queue_routes::control_loop))
        .route("/api/controls/{guild_id}/volume", post(queue_routes::control_volume))
        .route("/api/lyrics/{guild_id}", get(queue_routes::get_lyrics))
        .route("/api/playlist/{guild_id}/preview", post(playlist_routes::playlist_preview))
        .route("/api/playlist/{guild_id}/add", post(playlist_routes::playlist_add))
        .route("/api/ai/{guild_id}/suggest", post(ai_routes::ai_suggest))
        .route("/api/ai/{guild_id}/confirm", post(ai_routes::ai_confirm))
        .route("/api/ai/{guild_id}/confirm_batch", post(ai_routes::ai_confirm_batch))
        .route("/api/ai/{guild_id}/autoqueue", get(ai_routes::get_autoqueue).post(ai_routes::set_autoqueue))
        .route("/api/ai/keys", get(ai_routes::list_gemini_keys))
        .route("/api/ai/keys/contribute", post(ai_routes::contribute_gemini_key))
        .route("/api/ai/keys/{key_id}", delete(ai_routes::remove_gemini_key))
        .route(
            "/api/admin/youtube-cookies",
            get(admin_routes::get_youtube_cookies_status)
                .post(admin_routes::upload_youtube_cookies)
                .delete(admin_routes::delete_youtube_cookies),
        )
        .route(
            "/api/admin/youtube-cookies/verify",
            post(admin_routes::verify_youtube_cookies),
        )
        .route("/api/guild/{guild_id}/members", get(schedule_routes::get_guild_members))
        .route("/api/guild/{guild_id}/channels", get(schedule_routes::get_guild_channels))
        .route("/api/schedule/{guild_id}", get(schedule_routes::get_schedule).post(schedule_routes::create_schedule))
        .route("/api/schedule/{guild_id}/{event_id}", put(schedule_routes::update_schedule).delete(schedule_routes::delete_schedule))
        .route("/api/schedule/{guild_id}/{event_id}/respond", post(schedule_routes::respond_schedule))
        .layer(cors)
        .layer(middleware::from_fn(track_request_latency))
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

async fn track_request_latency(req: Request, next: Next) -> Response {
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let started = Instant::now();

    let res = next.run(req).await;
    let duration_ms = started.elapsed().as_millis() as u64;
    let status = res.status().as_u16();

    if duration_ms >= 1000 {
        warn!(
            target: "musicbot::http_latency",
            method = %method,
            path = %path,
            status = status,
            duration_ms = duration_ms,
            "[HTTP Slow] {} {} -> {} ({}ms)",
            method,
            path,
            status,
            duration_ms
        );
    } else {
        info!(
            target: "musicbot::http_latency",
            method = %method,
            path = %path,
            status = status,
            duration_ms = duration_ms,
            "[HTTP] {} {} -> {} ({}ms)",
            method,
            path,
            status,
            duration_ms
        );
    }

    res
}
