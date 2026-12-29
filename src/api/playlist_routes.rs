use axum::{
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    Json,
};
use serde_json::json;

use crate::api::auth::{ensure_user_in_voice, extract_session, ApiRejection, AuthQuery};
use crate::api::queue_routes::{build_requester_identity, ensure_voice_connected};
use crate::api::AppState;
use crate::models::{AddPlaylistRequest, AddSongRequest, PlaylistPreviewRequest, Song, SongStatus};

pub struct QueuedSongInput<'a> {
    pub url: String,
    pub title: String,
    pub artist: Option<String>,
    pub thumbnail: Option<String>,
    pub duration: f64,
    pub user_id: &'a str,
    pub requester_name: &'a str,
    pub requester_avatar: &'a Option<String>,
}

pub fn build_queued_song(input: QueuedSongInput<'_>) -> Song {
    Song {
        url: input.url,
        title: input.title,
        artist: input.artist,
        thumbnail: input.thumbnail,
        duration: input.duration,
        status: SongStatus::Ready,
        requester_id: Some(input.user_id.to_string()),
        requester_name: Some(input.requester_name.to_string()),
        requester_avatar: input.requester_avatar.clone(),
        requester_handle: Some(input.requester_name.to_string()),
        queue_id: Some(uuid::Uuid::new_v4().to_string()),
        error: None,
        stream_url: None,
        stream_user_agent: None,
    }
}

fn songs_from_track_requests(
    track_reqs: Vec<AddSongRequest>,
    start_index: Option<i32>,
    end_index: Option<i32>,
    user_id: &str,
    requester_name: &str,
    requester_avatar: &Option<String>,
) -> Vec<Song> {
    let start = start_index.unwrap_or(1).max(1) as usize;
    let end = end_index.map(|e| e as usize).unwrap_or(track_reqs.len());

    track_reqs
        .into_iter()
        .enumerate()
        .filter_map(|(i, t)| {
            let track_idx = i + 1;
            if track_idx < start || track_idx > end {
                return None;
            }
            Some(build_queued_song(QueuedSongInput {
                url: t.url,
                title: t.title.unwrap_or_else(|| format!("Track {}", track_idx)),
                artist: t.artist,
                thumbnail: t.thumbnail,
                duration: t.duration.unwrap_or(0.0),
                user_id,
                requester_name,
                requester_avatar,
            }))
        })
        .collect()
}

pub async fn playlist_preview(
    Path(_guild_id): Path<String>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
    State(state): State<AppState>,
    Json(req): Json<PlaylistPreviewRequest>,
) -> Result<impl IntoResponse, ApiRejection> {
    let _ = extract_session(&headers, Some(&q), &state).await?;
    let offset = req.offset.unwrap_or(0);
    let limit = req.limit.unwrap_or(crate::services::youtube::DEFAULT_PLAYLIST_PAGE_SIZE);
    match crate::services::youtube::preview_playlist(&req.url, offset, limit).await {
        Ok(res) => Ok(Json(json!(res))),
        Err(e) => Err((
            StatusCode::BAD_REQUEST,
            Json(json!({ "detail": format!("Failed to preview playlist: {}", e) })),
        )),
    }
}

pub async fn playlist_add(
    Path(guild_id): Path<String>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
    State(state): State<AppState>,
    Json(req): Json<AddPlaylistRequest>,
) -> Result<impl IntoResponse, ApiRejection> {
    let session = extract_session(&headers, Some(&q), &state).await?;
    let gid_u64: u64 = guild_id.parse().unwrap_or(0);
    ensure_user_in_voice(&state, &session.user.id, gid_u64).await?;

    ensure_voice_connected(&state, &session.user.id, gid_u64).await?;
    let (requester_name, requester_avatar) = build_requester_identity(&session);

    let songs = if let Some(track_reqs) = req.tracks {
        songs_from_track_requests(
            track_reqs,
            req.start_index,
            req.end_index,
            &session.user.id,
            &requester_name,
            &requester_avatar,
        )
    } else if let Some(url) = req.url {
        let start = req.start_index.unwrap_or(1).max(1) as usize;
        let offset = start.saturating_sub(1);
        let limit = req
            .end_index
            .map(|e| (e as usize).max(start) - start + 1)
            .unwrap_or(crate::services::youtube::DEFAULT_PLAYLIST_PAGE_SIZE);
        let preview = crate::services::youtube::preview_playlist(&url, offset, limit)
            .await
            .map_err(|e| (StatusCode::BAD_REQUEST, Json(json!({ "detail": e.to_string() }))))?;
        let end = req.end_index.map(|e| e as usize).unwrap_or(offset + preview.tracks.len());

        preview
            .tracks
            .into_iter()
            .filter(|t| {
                let idx = t.index as usize;
                idx >= start && idx <= end
            })
            .map(|t| {
                build_queued_song(QueuedSongInput {
                    url: t.url,
                    title: t.title,
                    artist: Some(t.artist),
                    thumbnail: Some(t.thumbnail),
                    duration: t.duration,
                    user_id: &session.user.id,
                    requester_name: &requester_name,
                    requester_avatar: &requester_avatar,
                })
            })
            .collect()
    } else {
        Vec::new()
    };

    let added_count = state.voice_mgr.enqueue_batch(gid_u64, songs).await.unwrap_or(0);
    Ok(Json(json!({
        "status": "success",
        "added_count": added_count,
        "playlist_title": req.title.unwrap_or_else(|| "YouTube Playlist".to_string())
    })))
}
