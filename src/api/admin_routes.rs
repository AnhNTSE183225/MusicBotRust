use std::convert::Infallible;
use std::time::Duration;
use axum::{
    extract::State,
    http::StatusCode,
    response::{
        sse::{Event, KeepAlive},
        IntoResponse, Sse,
    },
    Json,
};
use futures::Stream;
use serde::Deserialize;
use serde_json::json;
use tracing::info;

use crate::api::auth::{is_global_admin, ApiRejection, AuthenticatedUser, GlobalAdmin};
use crate::api::AppState;
use crate::db;
use crate::services::youtube_cookies;

pub const DEFAULT_THEME: &str = "inferno";
pub const ACTIVE_THEME_SETTING_KEY: &str = "active_theme";
const SUPPORTED_THEMES: &[&str] = &["newyear", "inferno", "christmas", "emerald"];
const THEME_STREAM_KEEPALIVE_SECS: u64 = 25;

pub fn is_supported_theme(value: &str) -> bool {
    SUPPORTED_THEMES.contains(&value)
}

#[derive(Debug, Deserialize)]
pub struct UpdateThemeRequest {
    pub theme: String,
}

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

pub async fn get_active_theme(State(state): State<AppState>) -> impl IntoResponse {
    let theme = state.theme_tx.borrow().clone();
    Json(json!({ "theme": theme }))
}

pub async fn stream_active_theme(
    State(state): State<AppState>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let mut rx = state.theme_tx.subscribe();

    let stream = async_stream::stream! {
        let initial = rx.borrow_and_update().clone();
        if let Ok(payload) = serde_json::to_string(&json!({ "theme": initial })) {
            yield Ok(Event::default().data(payload));
        }

        while rx.changed().await.is_ok() {
            let next = rx.borrow_and_update().clone();
            if let Ok(payload) = serde_json::to_string(&json!({ "theme": next })) {
                yield Ok(Event::default().data(payload));
            }
        }
    };

    Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(THEME_STREAM_KEEPALIVE_SECS)))
}

pub async fn set_active_theme(
    GlobalAdmin(admin): GlobalAdmin,
    State(state): State<AppState>,
    Json(req): Json<UpdateThemeRequest>,
) -> Result<impl IntoResponse, ApiRejection> {
    let normalized = req.theme.trim().to_ascii_lowercase();
    if !is_supported_theme(&normalized) {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({
                "detail": format!(
                    "Unsupported theme '{}'. Allowed themes: {}",
                    req.theme,
                    SUPPORTED_THEMES.join(", ")
                )
            })),
        ));
    }

    db::set_bot_setting(&state.pool, ACTIVE_THEME_SETTING_KEY, &normalized)
        .await
        .map_err(|err| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "detail": format!("Failed to persist theme: {}", err) })),
            )
        })?;

    let previous = state.theme_tx.send_replace(normalized.clone());

    info!(
        target: "musicbot::auth_audit",
        user_id = %admin.user.id,
        username = %admin.user.username,
        previous_theme = %previous,
        next_theme = %normalized,
        "[Admin] Updated global theme: {} -> {} by {}",
        previous,
        normalized,
        admin.user.username
    );

    Ok(Json(json!({ "theme": normalized })))
}
