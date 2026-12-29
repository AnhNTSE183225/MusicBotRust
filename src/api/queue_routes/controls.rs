use std::collections::HashSet;
use axum::{
    extract::{Path, Query, State},
    http::HeaderMap,
    response::IntoResponse,
    Json,
};
use serde_json::json;
use tracing::info;

use crate::api::auth::{
    ensure_user_in_voice, extract_session, is_guild_admin, ApiRejection, AuthQuery, GuildAdmin,
};
use crate::api::AppState;
use crate::models::{IndexRequest, UserSession, VolumeRequest};

use super::ensure_voice_connected;

pub(super) struct VoiceControlContext {
    pub session: UserSession,
    pub guild_id: u64,
    pub user_id: u64,
}

pub(super) async fn require_voice_context(
    guild_id: &str,
    headers: &HeaderMap,
    query: &AuthQuery,
    state: &AppState,
) -> Result<VoiceControlContext, ApiRejection> {
    let session = extract_session(headers, Some(query), state).await?;
    let gid_u64: u64 = guild_id.parse().unwrap_or(0);
    let uid_u64: u64 = session.user.id.parse().unwrap_or(0);
    ensure_user_in_voice(state, &session.user.id, gid_u64).await?;
    Ok(VoiceControlContext {
        session,
        guild_id: gid_u64,
        user_id: uid_u64,
    })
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
    let ctx = require_voice_context(&guild_id, &headers, &q, &state).await?;

    let is_admin = is_guild_admin(&state, &ctx.session, ctx.guild_id);
    let is_requester = state
        .voice_mgr
        .get_queue_state(ctx.guild_id)
        .await
        .current
        .and_then(|c| c.requester_id)
        .map(|r| r == ctx.session.user.id)
        .unwrap_or(false);

    if is_admin || is_requester {
        let _ = state.voice_mgr.skip(ctx.guild_id).await;
        return Ok(Json(json!({ "status": "success", "executed": true })));
    }

    let (passed, current_votes, req_votes) = state.voice_mgr.vote_skip(ctx.guild_id, ctx.user_id).await;
    if passed {
        let _ = state.voice_mgr.skip(ctx.guild_id).await;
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
    let ctx = require_voice_context(&guild_id, &headers, &q, &state).await?;
    let _ = state
        .voice_mgr
        .skipto_target(ctx.guild_id, req.queue_id.as_deref(), req.index.max(0) as usize)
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
    let ctx = require_voice_context(&guild_id, &headers, &q, &state).await?;
    if let Some(removed_qid) = state
        .voice_mgr
        .remove_target(ctx.guild_id, req.queue_id.as_deref(), req.index.max(0) as usize)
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
    let ctx = require_voice_context(&guild_id, &headers, &q, &state).await?;
    let removed_ids = state.voice_mgr.clear(ctx.guild_id).await;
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
    let ctx = require_voice_context(&guild_id, &headers, &q, &state).await?;

    if is_guild_admin(&state, &ctx.session, ctx.guild_id) {
        state.ingestion_svc.cancel_guild_jobs(ctx.guild_id, &HashSet::new());
        let _ = state.voice_mgr.leave_channel(ctx.guild_id).await;
        return Ok(Json(json!({ "status": "success", "executed": true })));
    }

    let (passed, current_votes, req_votes) = state.voice_mgr.vote_stop(ctx.guild_id, ctx.user_id).await;
    if passed {
        state.ingestion_svc.cancel_guild_jobs(ctx.guild_id, &HashSet::new());
        let _ = state.voice_mgr.leave_channel(ctx.guild_id).await;
    }
    Ok(vote_response(passed, current_votes, req_votes))
}

pub async fn control_pause(
    Path(guild_id): Path<String>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
    State(state): State<AppState>,
) -> Result<impl IntoResponse, ApiRejection> {
    let ctx = require_voice_context(&guild_id, &headers, &q, &state).await?;

    if is_guild_admin(&state, &ctx.session, ctx.guild_id) {
        let _ = state.voice_mgr.pause(ctx.guild_id).await;
        return Ok(Json(json!({ "status": "success", "executed": true })));
    }

    let (passed, current_votes, req_votes) = state.voice_mgr.vote_pause(ctx.guild_id, ctx.user_id).await;
    if passed {
        let _ = state.voice_mgr.pause(ctx.guild_id).await;
    }
    Ok(vote_response(passed, current_votes, req_votes))
}

pub async fn control_resume(
    Path(guild_id): Path<String>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
    State(state): State<AppState>,
) -> Result<impl IntoResponse, ApiRejection> {
    let ctx = require_voice_context(&guild_id, &headers, &q, &state).await?;

    if is_guild_admin(&state, &ctx.session, ctx.guild_id) {
        let _ = state.voice_mgr.resume(ctx.guild_id).await;
        return Ok(Json(json!({ "status": "success", "executed": true })));
    }

    let (passed, current_votes, req_votes) = state.voice_mgr.vote_resume(ctx.guild_id, ctx.user_id).await;
    if passed {
        let _ = state.voice_mgr.resume(ctx.guild_id).await;
    }
    Ok(vote_response(passed, current_votes, req_votes))
}

pub async fn control_loop(
    Path(guild_id): Path<String>,
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
    State(state): State<AppState>,
) -> Result<impl IntoResponse, ApiRejection> {
    let ctx = require_voice_context(&guild_id, &headers, &q, &state).await?;
    let cur_state = state.voice_mgr.get_queue_state(ctx.guild_id).await;
    let _ = state.voice_mgr.set_loop(ctx.guild_id, !cur_state.loop_enabled).await;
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
