use axum::{
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    Json,
};
use serde_json::json;
use tracing::info;

use crate::api::auth::{ensure_user_in_voice, extract_session, is_global_admin, ApiRejection, AuthQuery, GlobalAdmin};
use crate::api::playlist_routes::{build_queued_song, QueuedSongInput};
use crate::api::queue_routes::{
    add_song, build_requester_identity, ensure_voice_connected, spawn_background_voice_join,
};
use crate::api::AppState;
use crate::db;
use crate::models::{
    AIAutoQueueConfig, AIBatchConfirmRequest, AISearchRequest, AddSongRequest,
    ContributeKeyRequest, Song,
};

pub async fn ai_suggest(
    Path(_guild_id): Path<String>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
    State(state): State<AppState>,
    Json(req): Json<AISearchRequest>,
) -> Result<impl IntoResponse, ApiRejection> {
    let _ = extract_session(&headers, Some(&q), &state).await?;
    let queries = crate::services::ai::generate_search_queries(
        &state.http_client,
        &state.pool,
        &req.prompt,
        (req.count * 2) as usize,
    )
    .await
    .map_err(|e| {
        (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "detail": format!("AI service error: {}", e) })),
        )
    })?;

    let songs = crate::services::ai::search_songs(
        &queries,
        req.count as usize,
        &std::collections::HashSet::new(),
    )
    .await;

    Ok(Json(json!({
        "songs": songs,
        "prompt": req.prompt
    })))
}

pub async fn ai_confirm(
    Path(guild_id): Path<String>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
    State(state): State<AppState>,
    Json(req): Json<AddSongRequest>,
) -> Result<axum::response::Response, ApiRejection> {
    let has_preview_metadata = req
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .is_some();

    if !has_preview_metadata {
        return Ok(add_song(Path(guild_id), headers, Query(q), State(state), Json(req))
            .await?
            .into_response());
    }

    let session = extract_session(&headers, Some(&q), &state).await?;
    let gid_u64: u64 = guild_id.parse().unwrap_or(0);
    let already_connected = state.voice_mgr.is_connected(gid_u64).await;
    ensure_user_in_voice(&state, &session.user.id, gid_u64).await?;

    let (requester_name, requester_avatar) = build_requester_identity(&session);
    let title = req
        .title
        .unwrap_or_else(|| "YouTube Track".to_string());
    let song = build_queued_song(QueuedSongInput {
        url: req.url,
        title,
        artist: req.artist,
        thumbnail: req.thumbnail,
        duration: req.duration.unwrap_or(0.0),
        user_id: &session.user.id,
        requester_name: &requester_name,
        requester_avatar: &requester_avatar,
    });
    let queue_id = song.queue_id.clone();

    let _ = state.voice_mgr.enqueue_batch(gid_u64, vec![song]).await;
    if !already_connected {
        spawn_background_voice_join(state.clone(), session.user.id, gid_u64);
    }

    Ok((
        StatusCode::ACCEPTED,
        Json(json!({
            "status": "queued",
            "queue_id": queue_id
        })),
    )
        .into_response())
}

pub async fn ai_confirm_batch(
    Path(guild_id): Path<String>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
    State(state): State<AppState>,
    Json(req): Json<AIBatchConfirmRequest>,
) -> Result<impl IntoResponse, ApiRejection> {
    let session = extract_session(&headers, Some(&q), &state).await?;
    let gid_u64: u64 = guild_id.parse().unwrap_or(0);
    ensure_user_in_voice(&state, &session.user.id, gid_u64).await?;

    ensure_voice_connected(&state, &session.user.id, gid_u64).await?;
    let (requester_name, requester_avatar) = build_requester_identity(&session);

    let songs: Vec<Song> = req
        .songs
        .into_iter()
        .map(|s| {
            build_queued_song(QueuedSongInput {
                url: s.url,
                title: s.title.unwrap_or_else(|| "YouTube Track".to_string()),
                artist: s.artist,
                thumbnail: s.thumbnail,
                duration: s.duration.unwrap_or(0.0),
                user_id: &session.user.id,
                requester_name: &requester_name,
                requester_avatar: &requester_avatar,
            })
        })
        .collect();

    let added = state.voice_mgr.enqueue_batch(gid_u64, songs).await.unwrap_or(0);
    Ok(Json(json!({ "status": "success", "added_count": added })))
}

pub async fn get_autoqueue(
    Path(guild_id): Path<String>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
    State(state): State<AppState>,
) -> Result<impl IntoResponse, ApiRejection> {
    let _ = extract_session(&headers, Some(&q), &state).await?;
    let gid_u64: u64 = guild_id.parse().unwrap_or(0);
    let state_arc = state.voice_mgr.get_or_create_state(gid_u64).await;
    let s = state_arc.read().await;

    Ok(Json(json!({
        "enabled": s.ai_auto_enabled,
        "prompt": s.ai_prompt,
        "count": 5,
        "threshold": 2,
        "set_by_name": s.ai_set_by_name,
        "set_by_avatar": s.ai_set_by_avatar
    })))
}

pub async fn set_autoqueue(
    Path(guild_id): Path<String>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
    State(state): State<AppState>,
    Json(mut cfg): Json<AIAutoQueueConfig>,
) -> Result<impl IntoResponse, ApiRejection> {
    let session = extract_session(&headers, Some(&q), &state).await?;
    let gid_u64: u64 = guild_id.parse().unwrap_or(0);
    ensure_user_in_voice(&state, &session.user.id, gid_u64).await?;

    if cfg.enabled {
        ensure_voice_connected(&state, &session.user.id, gid_u64).await?;
    }

    cfg.set_by_name = Some(session.user.username.clone());
    cfg.set_by_avatar = session
        .user
        .avatar
        .map(|a| format!("https://cdn.discordapp.com/avatars/{}/{}.png?size=64", session.user.id, a));

    let _ = db::save_autoqueue_config(&state.pool, &guild_id, &cfg).await;

    let state_arc = state.voice_mgr.get_or_create_state(gid_u64).await;
    {
        let mut s = state_arc.write().await;
        s.ai_auto_enabled = cfg.enabled;
        s.ai_prompt = cfg.prompt.clone();
        s.ai_set_by_name = cfg.set_by_name.clone();
        s.ai_set_by_avatar = cfg.set_by_avatar.clone();
    }

    if cfg.enabled && !cfg.prompt.is_empty() {
        state.voice_mgr.check_autoqueue(gid_u64).await;
    }

    Ok(Json(json!({ "status": "ok", "config": cfg })))
}

pub async fn list_gemini_keys(
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
    State(state): State<AppState>,
) -> Result<impl IntoResponse, ApiRejection> {
    let session = extract_session(&headers, Some(&q), &state).await?;
    let keys = db::get_all_gemini_keys_for_display(&state.pool).await;
    let total_active = keys.iter().filter(|k| k.is_active && k.status == "healthy").count();
    let is_admin = is_global_admin(&state, &session.user.id);

    Ok(Json(json!({
        "keys": keys,
        "total_active": total_active,
        "total_keys": keys.len(),
        "is_admin": is_admin
    })))
}

pub async fn contribute_gemini_key(
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
    State(state): State<AppState>,
    Json(req): Json<ContributeKeyRequest>,
) -> Result<impl IntoResponse, ApiRejection> {
    let session = extract_session(&headers, Some(&q), &state).await?;
    let key = req.api_key.trim();
    if key.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({ "detail": "API key is required" })),
        ));
    }

    let probe = crate::services::ai::verify_gemini_api_key(&state.http_client, key).await;
    if probe.status == "invalid" {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({ "detail": probe.message })),
        ));
    }
    if probe.status == "error" {
        return Err((
            StatusCode::BAD_GATEWAY,
            Json(json!({ "detail": probe.message })),
        ));
    }
    let is_active = probe.status == "healthy" || probe.status == "quota_exceeded";

    let key_id = db::add_gemini_key(
        &state.pool,
        db::NewGeminiKey {
            api_key: key,
            user_id: &session.user.id,
            username: &session.user.username,
            avatar: session.user.avatar.as_deref(),
            status: &probe.status,
            status_msg: &probe.message,
            cooldown_secs: probe.retry_delay,
            is_active,
        },
    )
    .await
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "detail": e.to_string() }))))?;

    Ok(Json(json!({
        "status": "success",
        "key_status": probe.status,
        "message": probe.message,
        "key_id": key_id
    })))
}

pub async fn remove_gemini_key(
    Path(key_id): Path<i64>,
    GlobalAdmin(admin): GlobalAdmin,
    State(state): State<AppState>,
) -> Result<impl IntoResponse, ApiRejection> {
    let deleted = db::delete_gemini_key(&state.pool, key_id).await.unwrap_or(false);
    if !deleted {
        return Err((
            StatusCode::NOT_FOUND,
            Json(json!({ "detail": "Key not found" })),
        ));
    }

    info!(
        target: "musicbot::auth_audit",
        user_id = %admin.user.id,
        username = %admin.user.username,
        key_id = key_id,
        "[Admin] Deleted Gemini API key #{} by {}",
        key_id,
        admin.user.username
    );

    Ok(Json(json!({ "status": "success" })))
}
