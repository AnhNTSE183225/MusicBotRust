use std::collections::HashSet;
use std::convert::Infallible;
use std::time::{Duration, Instant};
use axum::{
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{
        sse::{Event, KeepAlive},
        IntoResponse, Sse,
    },
    Json,
};
use futures::Stream;
use serde_json::json;
use serenity::all::{GuildId, UserId};
use tracing::{error, info, warn};

use crate::api::auth::{ensure_user_in_voice, extract_session, is_guild_admin, ApiRejection, AuthQuery, GuildAdmin};
use crate::api::AppState;
use crate::models::{AddSongRequest, IndexRequest, Song, SongStatus, UserSession, VolumeRequest};

pub fn resolve_user_voice_channel(state: &AppState, session_user_id: &str, guild_id: u64) -> Option<u64> {
    let uid_u64: u64 = session_user_id.parse().unwrap_or(0);
    state
        .serenity_cache
        .guild(GuildId::new(guild_id))
        .and_then(|guild| guild.voice_states.get(&UserId::new(uid_u64)).and_then(|vs| vs.channel_id))
        .map(|cid| cid.get())
}

pub fn build_requester_identity(session: &UserSession) -> (String, Option<String>) {
    let name = session
        .user
        .global_name
        .clone()
        .unwrap_or_else(|| session.user.username.clone());
    let avatar = session
        .user
        .avatar
        .as_ref()
        .map(|a| format!("https://cdn.discordapp.com/avatars/{}/{}.png?size=64", session.user.id, a));
    (name, avatar)
}

pub async fn ensure_voice_connected(
    state: &AppState,
    session_user_id: &str,
    guild_id: u64,
) -> Result<(), ApiRejection> {
    if state.voice_mgr.is_connected(guild_id).await {
        return Ok(());
    }

    let join_lock = state.voice_mgr.get_join_lock(guild_id);
    let _guard = join_lock.lock().await;

    // Re-check after acquiring the per-guild join lock so concurrent requests never double-join.
    if state.voice_mgr.is_connected(guild_id).await {
        return Ok(());
    }

    let channel_id = resolve_user_voice_channel(state, session_user_id, guild_id).ok_or_else(|| {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({ "detail": "You must be in a voice channel first to play music" })),
        )
    })?;

    info!("[Voice] Auto-summoning bot to user voice channel {} in guild {}", channel_id, guild_id);
    if let Err(e) = state.voice_mgr.join_channel(guild_id, channel_id).await {
        error!("[Voice] Auto-join failed: {}", e);
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "detail": format!("Failed to join voice channel: {}", e) })),
        ));
    }

    Ok(())
}

pub fn spawn_background_voice_join(state: AppState, user_id: String, guild_id: u64) {
    tokio::spawn(async move {
        if state.voice_mgr.is_connected(guild_id).await {
            return;
        }
        if let Err((_, Json(body))) = ensure_voice_connected(&state, &user_id, guild_id).await {
            let detail = body
                .get("detail")
                .and_then(|v| v.as_str())
                .unwrap_or("Failed to join voice channel");
            warn!(
                target: "musicbot::voice",
                guild_id = guild_id,
                "[Voice] Background auto-join failed: {}",
                detail
            );
            state
                .voice_mgr
                .record_playback_error(guild_id, detail.to_string())
                .await;
        }
    });
}

pub async fn get_queue(
    Path(guild_id): Path<String>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
    State(state): State<AppState>,
) -> Result<impl IntoResponse, ApiRejection> {
    let _ = extract_session(&headers, Some(&q), &state).await?;
    let gid_u64: u64 = guild_id.parse().unwrap_or(0);
    let queue_state = state.voice_mgr.get_queue_state(gid_u64).await;
    Ok(Json(queue_state))
}

pub async fn add_song(
    Path(guild_id): Path<String>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
    State(state): State<AppState>,
    Json(req): Json<AddSongRequest>,
) -> Result<impl IntoResponse, ApiRejection> {
    let session = extract_session(&headers, Some(&q), &state).await?;
    let gid_u64: u64 = guild_id.parse().unwrap_or(0);
    let clean_query = crate::services::youtube::sanitize_query(&req.url);
    if clean_query.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({ "detail": "Please enter a song name or YouTube URL" })),
        ));
    }

    let already_connected = state.voice_mgr.is_connected(gid_u64).await;
    ensure_user_in_voice(&state, &session.user.id, gid_u64).await?;

    let (requester_name, requester_avatar) = build_requester_identity(&session);
    let queue_id = uuid::Uuid::new_v4().to_string();
    let placeholder_url = if crate::services::youtube::is_youtube_link(&clean_query) {
        clean_query.clone()
    } else {
        String::new()
    };

    let placeholder = Song {
        url: placeholder_url,
        title: clean_query.clone(),
        artist: Some("Waiting to resolve…".to_string()),
        thumbnail: None,
        duration: 0.0,
        status: SongStatus::Pending,
        requester_id: Some(session.user.id.clone()),
        requester_name: Some(requester_name.clone()),
        requester_avatar: requester_avatar.clone(),
        requester_handle: Some(requester_name.clone()),
        queue_id: Some(queue_id.clone()),
        error: None,
        stream_url: None,
        stream_user_agent: None,
    };

    let job = crate::services::ingestion::IngestionJob {
        queue_id: queue_id.clone(),
        guild_id: gid_u64,
        raw_query: clean_query,
        requester_id: session.user.id.clone(),
        requester_name,
        requester_avatar,
        submitted_at: Instant::now(),
    };

    // Enqueue placeholder before starting the worker so the placeholder is always visible in
    // submission order; remove it if backpressure rejects the job.
    let position = state.voice_mgr.enqueue_placeholder(gid_u64, placeholder).await;
    if let Err(err) = state.ingestion_svc.enqueue(job) {
        let _ = state
            .voice_mgr
            .remove_target(gid_u64, Some(&queue_id), 0)
            .await;
        return Err((
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({ "detail": err.to_string() })),
        ));
    }

    if !already_connected {
        spawn_background_voice_join(state.clone(), session.user.id, gid_u64);
    }

    Ok((
        StatusCode::ACCEPTED,
        Json(json!({
            "status": "queued",
            "queue_id": queue_id,
            "position": position
        })),
    ))
}

pub async fn stream_queue(
    Path(guild_id): Path<String>,
    Query(q): Query<AuthQuery>,
    State(state): State<AppState>,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, ApiRejection> {
    let _ = extract_session(&HeaderMap::new(), Some(&q), &state).await?;
    let gid_u64: u64 = guild_id.parse().unwrap_or(0);
    let notifier = state.voice_mgr.subscribe_notify(gid_u64);

    let stream = async_stream::stream! {
        loop {
            let current_state = state.voice_mgr.get_queue_state(gid_u64).await;
            if let Ok(json_str) = serde_json::to_string(&current_state) {
                yield Ok(Event::default().data(json_str));
            }
            tokio::select! {
                _ = notifier.notified() => {}
                _ = tokio::time::sleep(Duration::from_millis(1000)) => {}
            }
        }
    };

    Ok(Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(15))))
}

fn vote_response(passed: bool, current_votes: u32, req_votes: u32) -> Json<serde_json::Value> {
    Json(json!({
        "status": "success",
        "executed": passed,
        "votes": current_votes,
        "required": req_votes
    }))
}

pub async fn control_skip(
    Path(guild_id): Path<String>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
    State(state): State<AppState>,
) -> Result<impl IntoResponse, ApiRejection> {
    let session = extract_session(&headers, Some(&q), &state).await?;
    let gid_u64: u64 = guild_id.parse().unwrap_or(0);
    let uid_u64: u64 = session.user.id.parse().unwrap_or(0);
    ensure_user_in_voice(&state, &session.user.id, gid_u64).await?;

    let is_admin = is_guild_admin(&state, &session, gid_u64);
    let is_requester = state
        .voice_mgr
        .get_queue_state(gid_u64)
        .await
        .current
        .and_then(|c| c.requester_id)
        .map(|r| r == session.user.id)
        .unwrap_or(false);

    if is_admin || is_requester {
        let _ = state.voice_mgr.skip(gid_u64).await;
        return Ok(Json(json!({ "status": "success", "executed": true })));
    }

    let (passed, current_votes, req_votes) = state.voice_mgr.vote_skip(gid_u64, uid_u64).await;
    if passed {
        let _ = state.voice_mgr.skip(gid_u64).await;
    }
    Ok(vote_response(passed, current_votes, req_votes))
}

pub async fn control_skipto(
    Path(guild_id): Path<String>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
    State(state): State<AppState>,
    Json(req): Json<IndexRequest>,
) -> Result<impl IntoResponse, ApiRejection> {
    let session = extract_session(&headers, Some(&q), &state).await?;
    let gid_u64: u64 = guild_id.parse().unwrap_or(0);
    ensure_user_in_voice(&state, &session.user.id, gid_u64).await?;
    let _ = state
        .voice_mgr
        .skipto_target(gid_u64, req.queue_id.as_deref(), req.index.max(0) as usize)
        .await;
    Ok(Json(json!({ "status": "success" })))
}

pub async fn control_remove(
    Path(guild_id): Path<String>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
    State(state): State<AppState>,
    Json(req): Json<IndexRequest>,
) -> Result<impl IntoResponse, ApiRejection> {
    let session = extract_session(&headers, Some(&q), &state).await?;
    let gid_u64: u64 = guild_id.parse().unwrap_or(0);
    ensure_user_in_voice(&state, &session.user.id, gid_u64).await?;
    if let Some(removed_qid) = state
        .voice_mgr
        .remove_target(gid_u64, req.queue_id.as_deref(), req.index.max(0) as usize)
        .await
    {
        state.ingestion_svc.cancel_job(&removed_qid);
    }
    Ok(Json(json!({ "status": "success" })))
}

pub async fn control_clear(
    Path(guild_id): Path<String>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
    State(state): State<AppState>,
) -> Result<impl IntoResponse, ApiRejection> {
    let session = extract_session(&headers, Some(&q), &state).await?;
    let gid_u64: u64 = guild_id.parse().unwrap_or(0);
    ensure_user_in_voice(&state, &session.user.id, gid_u64).await?;
    let removed_ids = state.voice_mgr.clear(gid_u64).await;
    state.ingestion_svc.cancel_jobs(&removed_ids);
    Ok(Json(json!({ "status": "success" })))
}

pub async fn control_join(
    Path(guild_id): Path<String>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
    State(state): State<AppState>,
) -> Result<impl IntoResponse, ApiRejection> {
    let session = extract_session(&headers, Some(&q), &state).await?;
    let gid_u64: u64 = guild_id.parse().unwrap_or(0);
    ensure_voice_connected(&state, &session.user.id, gid_u64).await?;
    Ok(Json(json!({ "status": "success" })))
}

pub async fn control_stop(
    Path(guild_id): Path<String>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
    State(state): State<AppState>,
) -> Result<impl IntoResponse, ApiRejection> {
    let session = extract_session(&headers, Some(&q), &state).await?;
    let gid_u64: u64 = guild_id.parse().unwrap_or(0);
    let uid_u64: u64 = session.user.id.parse().unwrap_or(0);
    ensure_user_in_voice(&state, &session.user.id, gid_u64).await?;

    if is_guild_admin(&state, &session, gid_u64) {
        state.ingestion_svc.cancel_guild_jobs(gid_u64, &HashSet::new());
        let _ = state.voice_mgr.leave_channel(gid_u64).await;
        return Ok(Json(json!({ "status": "success", "executed": true })));
    }

    let (passed, current_votes, req_votes) = state.voice_mgr.vote_stop(gid_u64, uid_u64).await;
    if passed {
        state.ingestion_svc.cancel_guild_jobs(gid_u64, &HashSet::new());
        let _ = state.voice_mgr.leave_channel(gid_u64).await;
    }
    Ok(vote_response(passed, current_votes, req_votes))
}

pub async fn control_pause(
    Path(guild_id): Path<String>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
    State(state): State<AppState>,
) -> Result<impl IntoResponse, ApiRejection> {
    let session = extract_session(&headers, Some(&q), &state).await?;
    let gid_u64: u64 = guild_id.parse().unwrap_or(0);
    let uid_u64: u64 = session.user.id.parse().unwrap_or(0);
    ensure_user_in_voice(&state, &session.user.id, gid_u64).await?;

    if is_guild_admin(&state, &session, gid_u64) {
        let _ = state.voice_mgr.pause(gid_u64).await;
        return Ok(Json(json!({ "status": "success", "executed": true })));
    }

    let (passed, current_votes, req_votes) = state.voice_mgr.vote_pause(gid_u64, uid_u64).await;
    if passed {
        let _ = state.voice_mgr.pause(gid_u64).await;
    }
    Ok(vote_response(passed, current_votes, req_votes))
}

pub async fn control_resume(
    Path(guild_id): Path<String>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
    State(state): State<AppState>,
) -> Result<impl IntoResponse, ApiRejection> {
    let session = extract_session(&headers, Some(&q), &state).await?;
    let gid_u64: u64 = guild_id.parse().unwrap_or(0);
    let uid_u64: u64 = session.user.id.parse().unwrap_or(0);
    ensure_user_in_voice(&state, &session.user.id, gid_u64).await?;

    if is_guild_admin(&state, &session, gid_u64) {
        let _ = state.voice_mgr.resume(gid_u64).await;
        return Ok(Json(json!({ "status": "success", "executed": true })));
    }

    let (passed, current_votes, req_votes) = state.voice_mgr.vote_resume(gid_u64, uid_u64).await;
    if passed {
        let _ = state.voice_mgr.resume(gid_u64).await;
    }
    Ok(vote_response(passed, current_votes, req_votes))
}

pub async fn control_loop(
    Path(guild_id): Path<String>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
    State(state): State<AppState>,
) -> Result<impl IntoResponse, ApiRejection> {
    let session = extract_session(&headers, Some(&q), &state).await?;
    let gid_u64: u64 = guild_id.parse().unwrap_or(0);
    ensure_user_in_voice(&state, &session.user.id, gid_u64).await?;
    let cur_state = state.voice_mgr.get_queue_state(gid_u64).await;
    let _ = state.voice_mgr.set_loop(gid_u64, !cur_state.loop_enabled).await;
    Ok(Json(json!({ "status": "success" })))
}

pub async fn control_volume(
    admin: GuildAdmin,
    State(state): State<AppState>,
    Json(req): Json<VolumeRequest>,
) -> Result<impl IntoResponse, ApiRejection> {
    ensure_user_in_voice(&state, &admin.session.user.id, admin.guild_id).await?;
    let clamped = req.volume.clamp(0, 200);
    info!(
        target: "musicbot::audio_control",
        user_id = %admin.session.user.id,
        username = %admin.session.user.username,
        guild_id = admin.guild_id,
        volume = clamped,
        "[Control] Master volume set to {}% by admin {}",
        clamped,
        admin.session.user.username
    );
    let _ = state.voice_mgr.set_volume(admin.guild_id, clamped).await;
    Ok(Json(json!({ "status": "success", "volume": clamped })))
}

pub async fn get_lyrics(
    Path(guild_id): Path<String>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
    State(state): State<AppState>,
) -> Result<impl IntoResponse, ApiRejection> {
    let _ = extract_session(&headers, Some(&q), &state).await?;
    let gid_u64: u64 = guild_id.parse().unwrap_or(0);
    let queue_state = state.voice_mgr.get_queue_state(gid_u64).await;

    let Some(current) = queue_state.current else {
        return Ok(Json(json!({ "lyrics": null, "error": "Nothing currently playing" })));
    };

    let artist = current.artist.unwrap_or_default();
    let video_id = crate::services::lyrics::extract_video_id(&current.url);
    let lyrics = state
        .lyrics_svc
        .get_lyrics(&current.title, &artist, current.duration, video_id.as_deref())
        .await;
    Ok(Json(json!({ "lyrics": lyrics })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::{Arc, RwLock};
    use axum::{
        body::Body,
        http::{header, Method, Request},
    };
    use tower::ServiceExt;

    use crate::api::create_router;
    use crate::config::{AppConfig, IngestionConfig};
    use crate::db;
    use crate::models::{DiscordGuild, DiscordUser};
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

        AppState {
            config,
            pool,
            voice_mgr,
            ingestion_svc,
            lyrics_svc,
            http_client: reqwest::Client::new(),
            serenity_cache,
            mobile_auth_pending: Arc::new(RwLock::new(HashMap::new())),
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

        // Seed Alice into voice channel 555 in guild 111
        crate::api::auth::tests::seed_test_voice_state(
            &state.serenity_cache,
            111,
            555,
            "General",
            &[(2001, "Alice")],
        );

        let app = create_router(state.clone());
        // Pass stale index=1 alongside queue_id="qid-2" -> must remove "Second"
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
}
