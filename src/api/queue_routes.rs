use std::convert::Infallible;
use std::time::Duration;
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
use tracing::{error, info};

use crate::api::auth::{extract_session, is_guild_admin, ApiRejection, AuthQuery, GuildAdmin};
use crate::api::AppState;
use crate::models::{AddSongRequest, IndexRequest, UserSession, VolumeRequest};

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

    if !state.voice_mgr.is_connected(gid_u64).await
        && resolve_user_voice_channel(&state, &session.user.id, gid_u64).is_none()
    {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({ "detail": "You must be in a voice channel first to play music" })),
        ));
    }

    let (requester_name, requester_avatar) = build_requester_identity(&session);

    let (voice_res, meta_res) = tokio::join!(
        ensure_voice_connected(&state, &session.user.id, gid_u64),
        crate::services::youtube::extract_song_metadata(
            &req.url,
            Some(session.user.id.clone()),
            Some(requester_name),
            requester_avatar,
        )
    );

    voice_res?;
    let song = meta_res.map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "detail": format!("Failed to extract track metadata: {}", e) })),
        )
    })?;

    if let Err(e) = state.voice_mgr.enqueue_song(gid_u64, song).await {
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "detail": format!("Failed to queue track: {}", e) })),
        ));
    }

    Ok(Json(json!({ "status": "success" })))
}

pub async fn stream_queue(
    Path(guild_id): Path<String>,
    Query(q): Query<AuthQuery>,
    State(state): State<AppState>,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, ApiRejection> {
    let _ = extract_session(&HeaderMap::new(), Some(&q), &state).await?;
    let gid_u64: u64 = guild_id.parse().unwrap_or(0);

    let stream = async_stream::stream! {
        loop {
            let current_state = state.voice_mgr.get_queue_state(gid_u64).await;
            if let Ok(json_str) = serde_json::to_string(&current_state) {
                yield Ok(Event::default().data(json_str));
            }
            tokio::time::sleep(Duration::from_millis(1000)).await;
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
    let _ = extract_session(&headers, Some(&q), &state).await?;
    let gid_u64: u64 = guild_id.parse().unwrap_or(0);
    let _ = state.voice_mgr.skipto(gid_u64, req.index as usize).await;
    Ok(Json(json!({ "status": "success" })))
}

pub async fn control_remove(
    Path(guild_id): Path<String>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
    State(state): State<AppState>,
    Json(req): Json<IndexRequest>,
) -> Result<impl IntoResponse, ApiRejection> {
    let _ = extract_session(&headers, Some(&q), &state).await?;
    let gid_u64: u64 = guild_id.parse().unwrap_or(0);
    let _ = state.voice_mgr.remove(gid_u64, req.index as usize).await;
    Ok(Json(json!({ "status": "success" })))
}

pub async fn control_clear(
    Path(guild_id): Path<String>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
    State(state): State<AppState>,
) -> Result<impl IntoResponse, ApiRejection> {
    let _ = extract_session(&headers, Some(&q), &state).await?;
    let gid_u64: u64 = guild_id.parse().unwrap_or(0);
    let _ = state.voice_mgr.clear(gid_u64).await;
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

    if is_guild_admin(&state, &session, gid_u64) {
        let _ = state.voice_mgr.leave_channel(gid_u64).await;
        return Ok(Json(json!({ "status": "success", "executed": true })));
    }

    let (passed, current_votes, req_votes) = state.voice_mgr.vote_stop(gid_u64, uid_u64).await;
    if passed {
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
    let _ = extract_session(&headers, Some(&q), &state).await?;
    let gid_u64: u64 = guild_id.parse().unwrap_or(0);
    let cur_state = state.voice_mgr.get_queue_state(gid_u64).await;
    let _ = state.voice_mgr.set_loop(gid_u64, !cur_state.loop_enabled).await;
    Ok(Json(json!({ "status": "success" })))
}

pub async fn control_volume(
    admin: GuildAdmin,
    State(state): State<AppState>,
    Json(req): Json<VolumeRequest>,
) -> Result<impl IntoResponse, ApiRejection> {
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
