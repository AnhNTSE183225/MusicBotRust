use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use axum::{
    body::Body,
    http::{header, Method, Request, StatusCode},
};
use tower::ServiceExt;

use crate::api::{create_router, AppState};
use crate::config::{AppConfig, IngestionConfig};
use crate::db;
use crate::models::{DiscordGuild, DiscordUser, Song, SongStatus};
use crate::services::ingestion::{IngestionQueueService, YtDlpMetadataExtractor};
use crate::services::lyrics::LyricsService;
use crate::voice::manager::VoiceManager;
use crate::voice::playback::VoiceManagerSink;

async fn build_route_test_state() -> AppState {
    let db_url = format!(
        "sqlite:file:musicbot_queue_test_{}?mode=memory&cache=shared",
        uuid::Uuid::new_v4()
    );
    let pool = db::init_db(&db_url).await.expect("init in-memory db");
    let config = AppConfig {
        discord_token: "test-token".to_string(),
        discord_client_id: "test-client".to_string(),
        discord_client_secret: "test-secret".to_string(),
        discord_profile: "DEV".to_string(),
        admin_user_id: "admin-1".to_string(),
        host: "127.0.0.1".to_string(),
        port: 0,
        frontend_url: "https://test.musicbot.invalid".to_string(),
        discord_redirect_uri: "https://api.musicbot.invalid/callback".to_string(),
        database_url: db_url,
        default_volume: 0.75,
        log_level: "warn".to_string(),
        ai_model: "gemini-3.8-flash".to_string(),
        ingestion: IngestionConfig::default(),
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

    let user = DiscordUser {
        id: "2001".to_string(),
        username: "Alice".to_string(),
        discriminator: None,
        global_name: Some("Alice".to_string()),
        avatar: None,
    };
    let guilds = vec![DiscordGuild {
        id: "111".to_string(),
        name: "Guild".to_string(),
        icon: None,
        owner: Some(false),
        permissions: None,
    }];
    db::save_session(&pool, "tok-alice", &user, &guilds, "access")
        .await
        .expect("seed session");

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

#[tokio::test]
async fn add_song_rejects_empty_query_and_users_outside_voice() {
    let state = build_route_test_state().await;
    let app = create_router(state);

    let empty_req = Request::builder()
        .method(Method::POST)
        .uri("/api/queue/111")
        .header(header::AUTHORIZATION, "Bearer tok-alice")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"url":"   "}"#))
        .unwrap();
    assert_eq!(app.clone().oneshot(empty_req).await.unwrap().status(), StatusCode::BAD_REQUEST);

    let no_vc_req = Request::builder()
        .method(Method::POST)
        .uri("/api/queue/111")
        .header(header::AUTHORIZATION, "Bearer tok-alice")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"url":"lofi beats"}"#))
        .unwrap();
    assert_eq!(app.oneshot(no_vc_req).await.unwrap().status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn control_remove_targets_stable_queue_id_even_after_shifts() {
    let state = build_route_test_state().await;
    let make_pending = |qid: &str, title: &str| Song {
        url: String::new(),
        title: title.to_string(),
        artist: None,
        thumbnail: None,
        duration: 0.0,
        status: SongStatus::Pending,
        requester_id: Some("user-1".to_string()),
        requester_name: Some("Alice".to_string()),
        requester_avatar: None,
        requester_handle: Some("Alice".to_string()),
        queue_id: Some(qid.to_string()),
        error: None,
        stream_url: None,
        stream_user_agent: None,
    };

    state.voice_mgr.enqueue_placeholder(111, make_pending("qid-1", "First")).await;
    state.voice_mgr.enqueue_placeholder(111, make_pending("qid-2", "Second")).await;
    state.voice_mgr.enqueue_placeholder(111, make_pending("qid-3", "Third")).await;

    crate::api::auth::tests::seed_test_voice_state(
        &state.serenity_cache,
        111,
        555,
        "General",
        &[(2001, "Alice")],
    );

    let app = create_router(state.clone());
    let remove_req = Request::builder()
        .method(Method::POST)
        .uri("/api/controls/111/remove")
        .header(header::AUTHORIZATION, "Bearer tok-alice")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"index":1,"queue_id":"qid-2"}"#))
        .unwrap();
    assert_eq!(app.oneshot(remove_req).await.unwrap().status(), StatusCode::OK);

    let titles: Vec<String> = state
        .voice_mgr
        .get_queue_state(111)
        .await
        .queue
        .into_iter()
        .map(|s| s.title)
        .collect();
    assert_eq!(titles, vec!["First".to_string(), "Third".to_string()]);
}

#[tokio::test]
async fn skipto_refuses_pending_tracks_safely() {
    let state = build_route_test_state().await;
    let pending = Song {
        url: String::new(),
        title: "Still Loading".to_string(),
        artist: None,
        thumbnail: None,
        duration: 0.0,
        status: SongStatus::Loading,
        requester_id: Some("user-1".to_string()),
        requester_name: Some("Alice".to_string()),
        requester_avatar: None,
        requester_handle: Some("Alice".to_string()),
        queue_id: Some("qid-load".to_string()),
        error: None,
        stream_url: None,
        stream_user_agent: None,
    };
    state.voice_mgr.enqueue_placeholder(111, pending).await;

    let selected = state
        .voice_mgr
        .skipto_target(111, Some("qid-load"), 1)
        .await
        .expect("skipto_target");
    assert!(!selected);
}
