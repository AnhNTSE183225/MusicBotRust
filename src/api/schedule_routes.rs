use axum::{
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    Json,
};
use serde::Deserialize;
use serde_json::json;
use serenity::all::{ChannelType, GuildId};
use tracing::warn;

use crate::api::auth::{extract_session, is_guild_admin, ApiRejection, AuthQuery, AuthenticatedUser};
use crate::api::queue_routes::build_requester_identity;
use crate::api::AppState;
use crate::db;
use crate::models::{ServerChannel, ServerMember};

#[derive(Debug, Deserialize)]
pub struct DeleteOccurrenceQuery {
    pub occurrence: Option<String>,
}

async fn fetch_guild_members_list(state: &AppState, gid: GuildId) -> Vec<ServerMember> {
    let mut members = Vec::new();

    match state.discord_http.get_guild_members(gid, Some(1000), None).await {
        Ok(fetched) => {
            for m in fetched.into_iter().filter(|m| !m.user.bot) {
                members.push(ServerMember {
                    id: m.user.id.to_string(),
                    name: m.nick.unwrap_or(m.user.name),
                    avatar: m
                        .user
                        .avatar
                        .map(|a| format!("https://cdn.discordapp.com/avatars/{}/{}.png?size=64", m.user.id, a))
                        .unwrap_or_default(),
                });
            }
        }
        Err(e) => {
            warn!("[API] Failed to fetch guild members via HTTP for guild {}: {}", gid, e);
        }
    }

    if members.is_empty() {
        if let Some(guild) = state.serenity_cache.guild(gid) {
            for (uid, m) in guild.members.iter().filter(|(_, m)| !m.user.bot) {
                members.push(ServerMember {
                    id: uid.to_string(),
                    name: m.nick.clone().unwrap_or_else(|| m.user.name.clone()),
                    avatar: m
                        .user
                        .avatar
                        .map(|a| format!("https://cdn.discordapp.com/avatars/{}/{}.png?size=64", uid, a))
                        .unwrap_or_default(),
                });
            }
        }
    }

    members
}

fn channel_type_label(kind: ChannelType) -> Option<&'static str> {
    match kind {
        ChannelType::Stage => Some("stage"),
        ChannelType::Voice => Some("voice"),
        _ => None,
    }
}

async fn fetch_guild_voice_channels_list(state: &AppState, gid: GuildId) -> Vec<ServerChannel> {
    let mut channels = Vec::new();

    match state.discord_http.get_channels(gid).await {
        Ok(fetched) => {
            for ch in fetched {
                if let Some(kind) = channel_type_label(ch.kind) {
                    channels.push(ServerChannel {
                        id: ch.id.to_string(),
                        name: ch.name,
                        r#type: kind.to_string(),
                    });
                }
            }
        }
        Err(e) => {
            warn!("[API] Failed to fetch channels via HTTP for guild {}: {}", gid, e);
        }
    }

    if channels.is_empty() {
        if let Some(guild) = state.serenity_cache.guild(gid) {
            for (cid, ch) in &guild.channels {
                if let Some(kind) = channel_type_label(ch.kind) {
                    channels.push(ServerChannel {
                        id: cid.to_string(),
                        name: ch.name.clone(),
                        r#type: kind.to_string(),
                    });
                }
            }
        }
    }

    channels
}

fn validate_event_start_not_past(payload: &serde_json::Value) -> Result<(), ApiRejection> {
    let start_str = payload
        .get("start")
        .and_then(|v| v.as_str())
        .ok_or_else(|| (StatusCode::BAD_REQUEST, Json(json!({ "detail": "Missing start time for event" }))))?;

    let start_dt = chrono::DateTime::parse_from_rfc3339(start_str)
        .map(|dt| dt.with_timezone(&chrono::Utc))
        .or_else(|_| {
            chrono::NaiveDateTime::parse_from_str(start_str, "%Y-%m-%dT%H:%M:%S")
                .map(|ndt| ndt.and_utc())
        })
        .map_err(|e| {
            (
                StatusCode::BAD_REQUEST,
                Json(json!({ "detail": format!("Invalid start time format: {}", e) })),
            )
        })?;

    if start_dt < chrono::Utc::now() - chrono::Duration::minutes(1) {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({ "detail": "Cannot schedule an event in the past." })),
        ));
    }
    Ok(())
}

pub async fn get_guild_members(
    Path(guild_id): Path<String>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
    State(state): State<AppState>,
) -> Result<impl IntoResponse, ApiRejection> {
    let _ = extract_session(&headers, Some(&q), &state).await?;
    let gid = GuildId::new(guild_id.parse().unwrap_or(0));
    let members = fetch_guild_members_list(&state, gid).await;
    Ok(Json(json!({ "members": members })))
}

pub async fn get_guild_channels(
    Path(guild_id): Path<String>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
    State(state): State<AppState>,
) -> Result<impl IntoResponse, ApiRejection> {
    let _ = extract_session(&headers, Some(&q), &state).await?;
    let gid = GuildId::new(guild_id.parse().unwrap_or(0));
    let channels = fetch_guild_voice_channels_list(&state, gid).await;
    Ok(Json(json!({ "channels": channels })))
}

pub async fn get_schedule(
    Path(guild_id): Path<String>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
    State(state): State<AppState>,
) -> Result<impl IntoResponse, ApiRejection> {
    let _ = extract_session(&headers, Some(&q), &state).await?;
    let gid = GuildId::new(guild_id.parse().unwrap_or(0));

    let events = db::get_schedule_events(&state.pool, &guild_id).await;
    let members = fetch_guild_members_list(&state, gid).await;
    let channels = fetch_guild_voice_channels_list(&state, gid).await;

    Ok(Json(json!({
        "events": events,
        "members": members,
        "channels": channels
    })))
}

pub async fn create_schedule(
    Path(guild_id): Path<String>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
    State(state): State<AppState>,
    Json(payload): Json<serde_json::Value>,
) -> Result<impl IntoResponse, ApiRejection> {
    let session = extract_session(&headers, Some(&q), &state).await?;
    let (organizer_name, avatar) = build_requester_identity(&session);
    validate_event_start_not_past(&payload)?;

    match db::create_schedule_event(
        &state.pool,
        &guild_id,
        payload,
        &session.user.id,
        &organizer_name,
        avatar.as_deref(),
    )
    .await
    {
        Ok(ev) => {
            let svc = state.schedule_svc.clone();
            let ev_clone = ev.clone();
            tokio::spawn(async move {
                svc.send_event_invitations(&ev_clone, None).await;
            });
            Ok(Json(json!({ "status": "ok", "event": ev })))
        }
        Err(e) => Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "detail": format!("Failed to create schedule: {}", e) })),
        )),
    }
}

pub async fn update_schedule(
    Path((guild_id, event_id)): Path<(String, String)>,
    AuthenticatedUser(session): AuthenticatedUser,
    State(state): State<AppState>,
    Json(payload): Json<serde_json::Value>,
) -> Result<impl IntoResponse, ApiRejection> {
    let gid_u64: u64 = guild_id.parse().unwrap_or(0);
    let is_admin = is_guild_admin(&state, &session, gid_u64);

    if let Some(start_str) = payload.get("start").and_then(|v| v.as_str()) {
        if let Ok(start_dt) = chrono::DateTime::parse_from_rfc3339(start_str) {
            if start_dt.with_timezone(&chrono::Utc) < chrono::Utc::now() - chrono::Duration::minutes(1) {
                return Err((
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "detail": "Cannot reschedule an event to a past date or time." })),
                ));
            }
        }
    }

    let existing = db::get_schedule_event(&state.pool, &event_id).await;
    match db::update_schedule_event(&state.pool, &event_id, &payload, &session.user.id, is_admin).await {
        Ok(Some(ev)) => {
            if let Some(old_ev) = existing {
                let svc = state.schedule_svc.clone();
                let updated_clone = ev.clone();
                let editor_id = session.user.id.clone();
                tokio::spawn(async move {
                    svc.send_event_update_notifications(&old_ev, &updated_clone, Some(&editor_id)).await;
                });
            }
            Ok(Json(json!({ "status": "ok", "event": ev })))
        }
        Ok(None) => Err((StatusCode::NOT_FOUND, Json(json!({ "detail": "Event not found" })))),
        Err(e) => Err((StatusCode::FORBIDDEN, Json(json!({ "detail": e.to_string() })))),
    }
}

pub async fn delete_schedule(
    Path((guild_id, event_id)): Path<(String, String)>,
    Query(del_q): Query<DeleteOccurrenceQuery>,
    AuthenticatedUser(session): AuthenticatedUser,
    State(state): State<AppState>,
) -> Result<impl IntoResponse, ApiRejection> {
    let gid_u64: u64 = guild_id.parse().unwrap_or(0);
    let is_admin = is_guild_admin(&state, &session, gid_u64);

    match db::delete_schedule_event(
        &state.pool,
        &event_id,
        &session.user.id,
        is_admin,
        del_q.occurrence.as_deref(),
    )
    .await
    {
        Ok(true) => Ok(Json(json!({ "status": "ok" }))),
        Ok(false) => Err((StatusCode::NOT_FOUND, Json(json!({ "detail": "Event not found" })))),
        Err(e) => Err((StatusCode::FORBIDDEN, Json(json!({ "detail": e.to_string() })))),
    }
}

pub async fn respond_schedule(
    Path((_guild_id, event_id)): Path<(String, String)>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
    State(state): State<AppState>,
    Json(payload): Json<serde_json::Value>,
) -> Result<impl IntoResponse, ApiRejection> {
    let session = extract_session(&headers, Some(&q), &state).await?;
    let key = payload.get("key").and_then(|v| v.as_str()).unwrap_or("");
    let status = payload.get("status").and_then(|v| v.as_str()).unwrap_or("accepted");
    let scope = payload.get("scope").and_then(|v| v.as_str()).unwrap_or("occurrence");

    match db::respond_schedule_event(&state.pool, &event_id, &session.user.id, key, status, scope).await {
        Some(ev) => Ok(Json(json!({ "status": "ok", "event": ev }))),
        None => Err((StatusCode::NOT_FOUND, Json(json!({ "detail": "Event not found" })))),
    }
}
