mod controls;
#[cfg(test)]
mod tests;

pub use controls::{
    control_clear, control_join, control_loop, control_pause, control_remove, control_resume,
    control_skip, control_skipto, control_stop, control_volume,
};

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

use crate::api::auth::{ensure_user_in_voice, extract_session, ApiRejection, AuthQuery};
use crate::api::AppState;
use crate::models::{AddSongRequest, Song, SongStatus, UserSession};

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
    let mut queue_state = state.voice_mgr.get_queue_state(gid_u64).await;
    queue_state.theme = Some(state.theme_tx.borrow().clone());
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
    let mut theme_rx = state.theme_tx.subscribe();

    let stream = async_stream::stream! {
        loop {
            let mut current_state = state.voice_mgr.get_queue_state(gid_u64).await;
            current_state.theme = Some(theme_rx.borrow_and_update().clone());
            if let Ok(json_str) = serde_json::to_string(&current_state) {
                yield Ok(Event::default().data(json_str));
            }
            tokio::select! {
                _ = notifier.notified() => {}
                _ = theme_rx.changed() => {}
                _ = tokio::time::sleep(Duration::from_millis(1000)) => {}
            }
        }
    };

    Ok(Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(15))))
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
