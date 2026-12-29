use super::*;
use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use axum::{
    body::Body,
    http::{Method, Request},
};
use tower::ServiceExt;

use crate::api::create_router;
use crate::config::AppConfig;
use crate::models::{DiscordGuild, DiscordUser};
use crate::services::ingestion::{IngestionQueueService, YtDlpMetadataExtractor};
use crate::services::lyrics::LyricsService;
use crate::voice::manager::VoiceManager;
use crate::voice::playback::VoiceManagerSink;

fn build_test_members(users: &[(u64, &str)]) -> Vec<serde_json::Value> {
    users
        .iter()
        .map(|(uid, name)| {
            serde_json::json!({
                "user": {
                    "id": uid.to_string(),
                    "username": name,
                    "discriminator": "0",
                    "bot": false
                },
                "roles": [],
                "joined_at": "2024-01-01T00:00:00.000000+00:00",
                "deaf": false,
                "mute": false,
                "flags": 0
            })
        })
        .collect()
}

fn build_test_voice_states(channel_id: u64, users: &[(u64, &str)]) -> Vec<serde_json::Value> {
    users
        .iter()
        .map(|(uid, _)| {
            serde_json::json!({
                "user_id": uid.to_string(),
                "session_id": format!("sess-{}", uid),
                "channel_id": channel_id.to_string(),
                "deaf": false,
                "mute": false,
                "self_deaf": false,
                "self_mute": false,
                "self_video": false,
                "suppress": false
            })
        })
        .collect()
}

pub(crate) fn seed_test_voice_state(
    cache: &serenity::all::Cache,
    guild_id: u64,
    channel_id: u64,
    channel_name: &str,
    users: &[(u64, &str)],
) {
    let channels = serde_json::json!([{
        "id": channel_id.to_string(),
        "type": 2,
        "guild_id": guild_id.to_string(),
        "name": channel_name,
        "position": 0,
        "permission_overwrites": []
    }]);
    let guild_val = serde_json::json!({
        "id": guild_id.to_string(),
        "name": "Test Guild",
        "owner_id": "1",
        "verification_level": 0,
        "default_message_notifications": 0,
        "explicit_content_filter": 0,
        "roles": [],
        "emojis": [],
        "features": [],
        "mfa_level": 0,
        "system_channel_flags": 0,
        "channels": channels,
        "members": build_test_members(users),
        "voice_states": build_test_voice_states(channel_id, users),
        "presences": [],
        "threads": [],
        "member_count": users.len(),
        "nsfw_level": 0,
        "premium_tier": 0,
        "premium_progress_bar_enabled": false,
        "afk_timeout": 300,
        "preferred_locale": "en-US",
        "large": false,
        "joined_at": "2024-01-01T00:00:00.000000+00:00",
        "stage_instances": [],
        "guild_scheduled_events": [],
        "stickers": []
    });
    let mut event: serenity::all::GuildCreateEvent =
        serde_json::from_value(guild_val).expect("valid test GuildCreateEvent JSON");
    let _ = cache.update(&mut event);
}

async fn build_test_state() -> AppState {
    let db_url = format!(
        "sqlite:file:musicbot_auth_test_{}?mode=memory&cache=shared",
        uuid::Uuid::new_v4()
    );
    let pool = db::init_db(&db_url).await.expect("init in-memory db");

    let config = AppConfig {
        discord_token: "test-token".to_string(),
        discord_client_id: "test-client".to_string(),
        discord_client_secret: "test-secret".to_string(),
        discord_profile: "DEV".to_string(),
        admin_user_id: "1001".to_string(),
        host: "127.0.0.1".to_string(),
        port: 0,
        frontend_url: "https://test.musicbot.invalid".to_string(),
        discord_redirect_uri: "https://api.musicbot.invalid/callback".to_string(),
        database_url: db_url,
        default_volume: 0.75,
        log_level: "warn".to_string(),
        ai_model: "gemini-3.8-flash".to_string(),
        ingestion: crate::config::IngestionConfig::default(),
    };

    let serenity_cache = Arc::new(serenity::all::Cache::default());
    let songbird = songbird::Songbird::serenity();
    let voice_mgr = Arc::new(VoiceManager::new(
        songbird,
        serenity_cache.clone(),
        pool.clone(),
        config.default_volume,
    ));
    let ingestion_svc = Arc::new(IngestionQueueService::new(
        config.ingestion.clone(),
        Arc::new(YtDlpMetadataExtractor),
        Arc::new(VoiceManagerSink(voice_mgr.clone())),
    ));
    let lyrics_svc = Arc::new(LyricsService::new());

    let (theme_tx, _) = tokio::sync::watch::channel(crate::api::admin_routes::DEFAULT_THEME.to_string());

    AppState {
        config,
        pool,
        voice_mgr,
        ingestion_svc,
        lyrics_svc,
        http_client: reqwest::Client::new(),
        serenity_cache,
        mobile_auth_pending: Arc::new(RwLock::new(HashMap::new())),
        theme_tx,
    }
}

async fn seed_session(
    state: &AppState,
    token: &str,
    user_id: &str,
    username: &str,
    guilds: Vec<DiscordGuild>,
) {
    let user = DiscordUser {
        id: user_id.to_string(),
        username: username.to_string(),
        discriminator: None,
        global_name: Some(username.to_string()),
        avatar: None,
    };
    db::save_session(&state.pool, token, &user, &guilds, "discord-access")
        .await
        .expect("seed session");
}

fn volume_request(guild_id: &str, token: Option<&str>, volume: i32) -> Request<Body> {
    let mut builder = Request::builder()
        .method(Method::POST)
        .uri(format!("/api/controls/{}/volume", guild_id))
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(t) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {}", t));
    }
    builder
        .body(Body::from(json!({ "volume": volume }).to_string()))
        .unwrap()
}

#[tokio::test]
async fn volume_control_rejects_unauthenticated_and_non_admin_users() {
    let state = build_test_state().await;
    seed_test_voice_state(&state.serenity_cache, 111, 555, "General", &[(999, "RegularListener")]);
    seed_session(
        &state,
        "tok-regular",
        "999",
        "RegularListener",
        vec![DiscordGuild {
            id: "111".to_string(),
            name: "Music Room".to_string(),
            icon: None,
            owner: Some(false),
            permissions: None,
        }],
    )
    .await;

    let app = create_router(state.clone());

    let resp = app
        .clone()
        .oneshot(volume_request("111", None, 10))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    let resp = app
        .clone()
        .oneshot(volume_request("111", Some("tok-regular"), 10))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let q = state.voice_mgr.get_queue_state(111).await;
    assert_eq!(q.volume, 75);
}

#[tokio::test]
async fn volume_control_allows_global_admin_and_guild_owner_with_cross_guild_isolation() {
    let state = build_test_state().await;
    seed_session(&state, "tok-global-admin", "1001", "BotAdmin", vec![]).await;
    seed_session(
        &state,
        "tok-guild-owner",
        "1002",
        "GuildOwner",
        vec![DiscordGuild {
            id: "111".to_string(),
            name: "Guild 111".to_string(),
            icon: None,
            owner: Some(true),
            permissions: None,
        }],
    )
    .await;

    let app = create_router(state.clone());

    let resp = app
        .clone()
        .oneshot(volume_request("111", Some("tok-global-admin"), 25))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    seed_test_voice_state(
        &state.serenity_cache,
        111,
        555,
        "General",
        &[(1001, "BotAdmin"), (1002, "GuildOwner")],
    );

    let resp = app
        .clone()
        .oneshot(volume_request("111", Some("tok-global-admin"), 40))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(state.voice_mgr.get_queue_state(111).await.volume, 40);

    let resp = app
        .clone()
        .oneshot(volume_request("111", Some("tok-guild-owner"), 55))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(state.voice_mgr.get_queue_state(111).await.volume, 55);

    let resp = app
        .clone()
        .oneshot(volume_request("222", Some("tok-guild-owner"), 10))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert_eq!(state.voice_mgr.get_queue_state(222).await.volume, 75);
}

#[tokio::test]
async fn voice_listener_details_returns_channel_name_and_sorted_humans() {
    let state = build_test_state().await;
    seed_test_voice_state(
        &state.serenity_cache,
        111,
        555,
        "Cozy Lounge",
        &[(2002, "Zoe"), (2001, "Alice")],
    );
    let (chan_name, listeners) = state.voice_mgr.get_voice_listener_details(111, Some(555));
    assert_eq!(chan_name.as_deref(), Some("Cozy Lounge"));
    let names: Vec<&str> = listeners.iter().map(|l| l.name.as_str()).collect();
    assert_eq!(names, vec!["Alice", "Zoe"]);
}

#[tokio::test]
async fn global_admin_extractor_blocks_non_admin_key_deletion() {
    let state = build_test_state().await;
    seed_session(&state, "tok-regular", "user-999", "RegularListener", vec![]).await;

    let app = create_router(state);
    let req = Request::builder()
        .method(Method::DELETE)
        .uri("/api/ai/keys/1")
        .header(header::AUTHORIZATION, "Bearer tok-regular")
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn global_admin_extractor_blocks_non_admin_youtube_cookies_mutations() {
    let state = build_test_state().await;
    seed_session(&state, "tok-regular", "user-999", "RegularListener", vec![]).await;

    let app = create_router(state);
    let post_req = Request::builder()
        .method(Method::POST)
        .uri("/api/admin/youtube-cookies")
        .header(header::AUTHORIZATION, "Bearer tok-regular")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"content":"test","verify":false}"#))
        .unwrap();
    let post_resp = app.clone().oneshot(post_req).await.unwrap();
    assert_eq!(post_resp.status(), StatusCode::FORBIDDEN);

    let del_req = Request::builder()
        .method(Method::DELETE)
        .uri("/api/admin/youtube-cookies")
        .header(header::AUTHORIZATION, "Bearer tok-regular")
        .body(Body::empty())
        .unwrap();
    let del_resp = app.oneshot(del_req).await.unwrap();
    assert_eq!(del_resp.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn global_theme_endpoints_enforce_owner_only_updates_and_persist() {
    let state = build_test_state().await;
    seed_session(&state, "tok-regular", "999", "RegularListener", vec![]).await;
    seed_session(&state, "tok-owner", "1001", "BotOwner", vec![]).await;
    let pool = state.pool.clone();
    let mut theme_rx = state.theme_tx.subscribe();
    let app = create_router(state);

    // Public GET /api/theme works without authentication
    let get_req = Request::builder()
        .method(Method::GET)
        .uri("/api/theme")
        .body(Body::empty())
        .unwrap();
    let get_resp = app.clone().oneshot(get_req).await.unwrap();
    assert_eq!(get_resp.status(), StatusCode::OK);

    // Unauthenticated PUT -> 401
    let unauth_put = Request::builder()
        .method(Method::PUT)
        .uri("/api/admin/theme")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"theme":"newyear"}"#))
        .unwrap();
    assert_eq!(
        app.clone().oneshot(unauth_put).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );

    // Non-owner PUT -> 403
    let non_owner_put = Request::builder()
        .method(Method::PUT)
        .uri("/api/admin/theme")
        .header(header::AUTHORIZATION, "Bearer tok-regular")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"theme":"newyear"}"#))
        .unwrap();
    assert_eq!(
        app.clone().oneshot(non_owner_put).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );

    // Owner PUT invalid theme -> 400
    let invalid_put = Request::builder()
        .method(Method::PUT)
        .uri("/api/admin/theme")
        .header(header::AUTHORIZATION, "Bearer tok-owner")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"theme":"cyberpunk"}"#))
        .unwrap();
    assert_eq!(
        app.clone().oneshot(invalid_put).await.unwrap().status(),
        StatusCode::BAD_REQUEST
    );

    // Owner PUT valid theme -> 200, persists to SQLite, broadcasts on watch channel
    let valid_put = Request::builder()
        .method(Method::PUT)
        .uri("/api/admin/theme")
        .header(header::AUTHORIZATION, "Bearer tok-owner")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"theme":"newyear"}"#))
        .unwrap();
    assert_eq!(
        app.clone().oneshot(valid_put).await.unwrap().status(),
        StatusCode::OK
    );

    assert!(theme_rx.has_changed().unwrap_or(false));
    assert_eq!(theme_rx.borrow_and_update().as_str(), "newyear");
    let persisted = db::get_bot_setting(&pool, crate::api::admin_routes::ACTIVE_THEME_SETTING_KEY)
        .await;
    assert_eq!(persisted.as_deref(), Some("newyear"));
}
