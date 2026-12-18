use axum::{
    extract::State,
    http::StatusCode,
    response::IntoResponse,
    Json,
};
use serde::Deserialize;
use serde_json::json;
use tracing::info;

use crate::api::auth::{is_global_admin, ApiRejection, AuthenticatedUser, GlobalAdmin};
use crate::api::AppState;
use crate::services::youtube_cookies;

#[derive(Debug, Deserialize)]
pub struct UploadYoutubeCookiesRequest {
    pub content: String,
    #[serde(default = "default_verify")]
    pub verify: bool,
}

fn default_verify() -> bool {
    true
}

pub async fn get_youtube_cookies_status(
    AuthenticatedUser(session): AuthenticatedUser,
    State(state): State<AppState>,
) -> Result<impl IntoResponse, ApiRejection> {
    let is_admin = is_global_admin(&state, &session.user.id);
    let status = youtube_cookies::inspect_cookies_status();
    Ok(Json(json!({
        "is_admin": is_admin,
        "status": status
    })))
}

pub async fn upload_youtube_cookies(
    GlobalAdmin(admin): GlobalAdmin,
    Json(req): Json<UploadYoutubeCookiesRequest>,
) -> Result<impl IntoResponse, ApiRejection> {
    let saved_status = youtube_cookies::save_youtube_cookies(&req.content).map_err(|msg| {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({ "detail": msg })),
        )
    })?;

    info!(
        target: "musicbot::auth_audit",
        user_id = %admin.user.id,
        username = %admin.user.username,
        cookie_count = saved_status.cookie_count,
        "[Admin] Updated YouTube cookies ({} entries) by {}",
        saved_status.cookie_count,
        admin.user.username
    );

    if req.verify {
        let probe = youtube_cookies::verify_cookies_live().await;
        return Ok(Json(json!({
            "verified": probe.verified,
            "message": probe.message,
            "status": probe.status
        })));
    }

    Ok(Json(json!({
        "verified": true,
        "message": format!("Saved {} YouTube cookie(s).", saved_status.cookie_count),
        "status": saved_status
    })))
}

pub async fn verify_youtube_cookies(
    GlobalAdmin(admin): GlobalAdmin,
) -> Result<impl IntoResponse, ApiRejection> {
    info!(
        target: "musicbot::auth_audit",
        user_id = %admin.user.id,
        username = %admin.user.username,
        "[Admin] Triggered live YouTube cookies verification by {}",
        admin.user.username
    );
    let probe = youtube_cookies::verify_cookies_live().await;
    Ok(Json(probe))
}

pub async fn delete_youtube_cookies(
    GlobalAdmin(admin): GlobalAdmin,
) -> Result<impl IntoResponse, ApiRejection> {
    let status = youtube_cookies::delete_youtube_cookies().map_err(|msg| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "detail": msg })),
        )
    })?;

    info!(
        target: "musicbot::auth_audit",
        user_id = %admin.user.id,
        username = %admin.user.username,
        "[Admin] Cleared YouTube cookies by {}",
        admin.user.username
    );

    Ok(Json(json!({
        "status": status,
        "message": "YouTube cookies cleared."
    })))
}
