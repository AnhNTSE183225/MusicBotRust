use axum::{
    extract::{FromRequestParts, Path, Query},
    http::{header, request::Parts, HeaderMap, StatusCode},
    Json,
};
use serde::Deserialize;
use serde_json::json;
use serenity::all::{GuildId, UserId};
use tracing::warn;

use crate::api::AppState;
use crate::db;
use crate::models::UserSession;

pub type ApiRejection = (StatusCode, Json<serde_json::Value>);

#[derive(Debug, Deserialize)]
pub struct AuthQuery {
    pub token: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GuildPathParam {
    guild_id: String,
}

/// Single source of truth for global bot administrator checks.
pub fn is_global_admin(state: &AppState, user_id: &str) -> bool {
    !state.config.admin_user_id.is_empty() && user_id == state.config.admin_user_id
}

/// Single source of truth for guild ownership checks across both Serenity's live cache
/// and the user's OAuth session guild list.
pub fn is_guild_owner(state: &AppState, session: &UserSession, guild_id: u64) -> bool {
    let uid_u64: u64 = session.user.id.parse().unwrap_or(0);
    let cache_owner = if uid_u64 > 0 && guild_id > 0 {
        state
            .serenity_cache
            .guild(GuildId::new(guild_id))
            .map(|g| g.owner_id == UserId::new(uid_u64))
            .unwrap_or(false)
    } else {
        false
    };

    if cache_owner {
        return true;
    }

    let guild_id_str = guild_id.to_string();
    session
        .guilds
        .iter()
        .any(|g| g.id == guild_id_str && g.owner.unwrap_or(false))
}

/// Single source of truth for guild administrator checks (global bot admin OR guild owner).
/// Shared by `/api/guilds` (`is_admin` UI flag), vote-bypass controls,
/// and the compile-time `GuildAdmin` extractor so UI and backend enforcement can never drift.
pub fn is_guild_admin(state: &AppState, session: &UserSession, guild_id: u64) -> bool {
    is_global_admin(state, &session.user.id) || is_guild_owner(state, session, guild_id)
}

/// Ensures the authenticated user is currently in a voice channel in `guild_id`.
/// When the bot is already connected, the user must share the bot's voice channel.
pub async fn ensure_user_in_voice(
    state: &AppState,
    user_id: &str,
    guild_id: u64,
) -> Result<u64, ApiRejection> {
    let user_channel = crate::api::queue_routes::resolve_user_voice_channel(state, user_id, guild_id)
        .ok_or_else(|| {
            (
                StatusCode::FORBIDDEN,
                Json(json!({ "detail": "Join a voice channel in this server to control playback." })),
            )
        })?;

    if state.voice_mgr.is_connected(guild_id).await {
        if let Some(bot_channel) = state.voice_mgr.get_active_channel_id(guild_id).await {
            if bot_channel != user_channel {
                return Err((
                    StatusCode::FORBIDDEN,
                    Json(json!({ "detail": "Join the same voice channel as the bot to control playback." })),
                ));
            }
        }
    }

    Ok(user_channel)
}

pub async fn extract_session(
    headers: &HeaderMap,
    query: Option<&AuthQuery>,
    state: &AppState,
) -> Result<UserSession, ApiRejection> {
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|h| h.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer ").or_else(|| s.strip_prefix("bearer ")))
        .map(|s| s.trim().to_string())
        .or_else(|| query.and_then(|q| q.token.clone()));

    let token = match token {
        Some(t) if !t.is_empty() => t,
        _ => {
            return Err((
                StatusCode::UNAUTHORIZED,
                Json(json!({ "detail": "Missing authentication token" })),
            ))
        }
    };

    match db::get_session(&state.pool, &token).await {
        Some(sess) => Ok(sess),
        None => Err((
            StatusCode::UNAUTHORIZED,
            Json(json!({ "detail": "Invalid or expired session" })),
        )),
    }
}

/// Type-safe Axum extractor enforcing a valid authenticated session.
#[derive(Debug, Clone)]
pub struct AuthenticatedUser(pub UserSession);

impl FromRequestParts<AppState> for AuthenticatedUser {
    type Rejection = ApiRejection;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let query = Query::<AuthQuery>::from_request_parts(parts, state)
            .await
            .ok()
            .map(|q| q.0);
        let session = extract_session(&parts.headers, query.as_ref(), state).await?;
        Ok(Self(session))
    }
}

/// Type-safe Axum extractor enforcing global bot administrator privileges.
/// Handlers taking `GlobalAdmin` cannot execute unless the caller matches `config.admin_user_id`.
#[derive(Debug, Clone)]
pub struct GlobalAdmin(pub UserSession);

impl FromRequestParts<AppState> for GlobalAdmin {
    type Rejection = ApiRejection;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let AuthenticatedUser(session) =
            AuthenticatedUser::from_request_parts(parts, state).await?;

        if !is_global_admin(state, &session.user.id) {
            warn!(
                target: "musicbot::auth_audit",
                user_id = %session.user.id,
                username = %session.user.username,
                path = %parts.uri.path(),
                "[Auth] Denied global-admin endpoint for non-admin user"
            );
            return Err((
                StatusCode::FORBIDDEN,
                Json(json!({ "detail": "Only administrators can perform this action" })),
            ));
        }

        Ok(Self(session))
    }
}

/// Type-safe Axum extractor enforcing guild administrator privileges for `{guild_id}` routes.
/// Handlers taking `GuildAdmin` cannot execute unless the caller is the global bot admin
/// or the owner of the target `{guild_id}` guild.
#[derive(Debug, Clone)]
pub struct GuildAdmin {
    pub session: UserSession,
    pub guild_id: u64,
}

impl FromRequestParts<AppState> for GuildAdmin {
    type Rejection = ApiRejection;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let AuthenticatedUser(session) =
            AuthenticatedUser::from_request_parts(parts, state).await?;

        let Path(GuildPathParam { guild_id: guild_id_str }) =
            Path::<GuildPathParam>::from_request_parts(parts, state)
                .await
                .map_err(|_| {
                    (
                        StatusCode::BAD_REQUEST,
                        Json(json!({ "detail": "Missing or invalid guild_id path parameter" })),
                    )
                })?;

        let guild_id: u64 = guild_id_str.parse().map_err(|_| {
            (
                StatusCode::BAD_REQUEST,
                Json(json!({ "detail": "Invalid guild ID" })),
            )
        })?;

        if !is_guild_admin(state, &session, guild_id) {
            warn!(
                target: "musicbot::auth_audit",
                user_id = %session.user.id,
                username = %session.user.username,
                guild_id = guild_id,
                path = %parts.uri.path(),
                "[Auth] Denied guild-admin endpoint for non-admin user"
            );
            return Err((
                StatusCode::FORBIDDEN,
                Json(json!({ "detail": "Only server administrators can perform this action" })),
            ));
        }

        Ok(Self {
            session,
            guild_id,
        })
    }
}

#[cfg(test)]
pub(crate) mod tests;
