use std::collections::HashMap;
use std::time::Duration;
use axum::{
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    response::{Html, IntoResponse, Redirect, Response},
    Json,
};
use serde::Deserialize;
use serde_json::json;
use serenity::all::{GuildId, UserId};
use tracing::{debug, error, warn};

use crate::api::auth::{extract_session, is_global_admin, is_guild_admin, ApiRejection, AuthQuery};
use crate::api::AppState;
use crate::db;
use crate::models::{DiscordGuild, DiscordUser, GuildSession, UserSession};

const MOBILE_AUTH_HTML_TEMPLATE: &str = r#"<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1" />
  <title>Music Bot Mobile Connected</title>
  <style>
    body {
      margin: 0;
      min-height: 100vh;
      display: flex;
      align-items: center;
      justify-content: center;
      background: #0b1014;
      color: #f4f7f9;
      font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, sans-serif;
      padding: 24px;
      box-sizing: border-box;
    }
    .card {
      max-width: 400px;
      width: 100%;
      background: #141c24;
      border: 1px solid rgba(255,255,255,0.12);
      border-radius: 20px;
      padding: 28px 24px;
      text-align: center;
      box-shadow: 0 20px 50px rgba(0,0,0,0.5);
    }
    .badge {
      width: 52px;
      height: 52px;
      border-radius: 16px;
      background: rgba(29, 185, 84, 0.16);
      border: 1px solid rgba(29, 185, 84, 0.45);
      color: #1db954;
      font-size: 26px;
      display: flex;
      align-items: center;
      justify-content: center;
      margin: 0 auto 16px;
    }
    h1 { font-size: 18px; margin: 0 0 8px; font-weight: 800; }
    p { font-size: 13px; color: #9aa7b4; line-height: 1.5; margin: 0 0 20px; }
    .btn {
      display: block;
      width: 100%;
      padding: 13px 16px;
      background: #1db954;
      color: #0b1014;
      font-weight: 800;
      font-size: 14px;
      border-radius: 12px;
      text-decoration: none;
      box-sizing: border-box;
      margin-bottom: 10px;
    }
    .btn-secondary {
      display: block;
      width: 100%;
      padding: 11px 16px;
      background: rgba(255,255,255,0.06);
      color: #f4f7f9;
      font-weight: 700;
      font-size: 12px;
      border-radius: 12px;
      text-decoration: none;
      box-sizing: border-box;
    }
  </style>
</head>
<body>
  <div class="card">
    <div class="badge">&#10003;</div>
    <h1>Signed in as @__USERNAME__</h1>
    <p>Discord authentication succeeded. Returning to <strong>MusicBotMobile</strong>...</p>
    <a class="btn" href="__DEEP_LINK__">Return to MusicBotMobile App</a>
    <a class="btn-secondary" href="__INTENT_LINK__">Open via Android Intent</a>
  </div>
  <script>
    window.location.replace("__DEEP_LINK__");
    setTimeout(function() {
      window.location.href = "__INTENT_LINK__";
    }, 800);
  </script>
</body>
</html>"#;

#[derive(Debug, Deserialize)]
pub struct LoginQuery {
    pub platform: Option<String>,
    pub mobile_state: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct CallbackQuery {
    pub code: Option<String>,
    pub state: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct MobilePollQuery {
    pub state: Option<String>,
}

fn internal_error(detail: impl Into<String>) -> ApiRejection {
    (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "detail": detail.into() })))
}

async fn exchange_oauth_code(state: &AppState, code: &str) -> Result<String, ApiRejection> {
    let params = [
        ("client_id", state.config.discord_client_id.as_str()),
        ("client_secret", state.config.discord_client_secret.as_str()),
        ("grant_type", "authorization_code"),
        ("code", code),
        ("redirect_uri", state.config.discord_redirect_uri.as_str()),
    ];

    let token_res = state
        .http_client
        .post("https://discord.com/api/oauth2/token")
        .form(&params)
        .send()
        .await
        .map_err(|e| internal_error(format!("Discord token request failed: {}", e)))?;

    if !token_res.status().is_success() {
        let err_body = token_res.text().await.unwrap_or_default();
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({ "detail": format!("OAuth failed: {}", err_body) })),
        ));
    }

    let token_val: serde_json::Value = token_res
        .json()
        .await
        .map_err(|e| internal_error(e.to_string()))?;

    Ok(token_val
        .get("access_token")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string())
}

async fn fetch_discord_user(state: &AppState, access_token: &str) -> Result<DiscordUser, ApiRejection> {
    let user_res = state
        .http_client
        .get("https://discord.com/api/users/@me")
        .bearer_auth(access_token)
        .send()
        .await
        .map_err(|e| internal_error(e.to_string()))?;

    user_res
        .json::<DiscordUser>()
        .await
        .map_err(|e| internal_error(e.to_string()))
}

async fn fetch_discord_guilds(state: &AppState, access_token: &str) -> Result<Vec<DiscordGuild>, ApiRejection> {
    let guilds_res = state
        .http_client
        .get("https://discord.com/api/users/@me/guilds")
        .bearer_auth(access_token)
        .header("User-Agent", "MusicBot/1.0")
        .send()
        .await
        .map_err(|e| internal_error(e.to_string()))?;

    match guilds_res.json::<Vec<DiscordGuild>>().await {
        Ok(g) => {
            debug!("[Auth] Successfully fetched {} user guilds from Discord", g.len());
            Ok(g)
        }
        Err(e) => {
            warn!("[Auth] Failed to deserialize @me/guilds: {}", e);
            Ok(vec![])
        }
    }
}

fn complete_mobile_callback(state: &AppState, mobile_key: &str, username: &str, session_id: &str) -> Response {
    let clean_key = mobile_key.trim();
    if !clean_key.is_empty() {
        if let Ok(mut map) = state.mobile_auth_pending.write() {
            let now = std::time::Instant::now();
            map.retain(|_, (_, created)| now.duration_since(*created) < Duration::from_secs(300));
            map.insert(clean_key.to_string(), (session_id.to_string(), now));
        }
    }

    let deep_link = format!("musicbot://auth-callback?token={}", session_id);
    let intent_link = format!(
        "intent://auth-callback?token={}#Intent;scheme=musicbot;package=com.musicbot.musicbot_mobile;end",
        session_id
    );
    let html = MOBILE_AUTH_HTML_TEMPLATE
        .replace("__USERNAME__", username)
        .replace("__DEEP_LINK__", &deep_link)
        .replace("__INTENT_LINK__", &intent_link);

    Html(html).into_response()
}

pub async fn login(
    Query(q): Query<LoginQuery>,
    State(state): State<AppState>,
) -> impl IntoResponse {
    let encoded_redirect: String =
        url::form_urlencoded::byte_serialize(state.config.discord_redirect_uri.as_bytes()).collect();
    let mut url = format!(
        "https://discord.com/api/oauth2/authorize?client_id={}&redirect_uri={}&response_type=code&scope=identify%20guilds",
        state.config.discord_client_id, encoded_redirect
    );

    let is_mobile = q
        .platform
        .as_deref()
        .map(|p| p.eq_ignore_ascii_case("mobile"))
        .unwrap_or(false)
        || q.mobile_state.as_deref().map(|s| !s.is_empty()).unwrap_or(false);

    if is_mobile {
        let state_key = q
            .mobile_state
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("app");
        let oauth_state = format!("mobile:{}", state_key.trim());
        let encoded_state: String =
            url::form_urlencoded::byte_serialize(oauth_state.as_bytes()).collect();
        url.push_str(&format!("&state={}", encoded_state));
    }

    debug!("[Auth] /login invoked (mobile={}), redirecting to Discord: {}", is_mobile, url);
    Redirect::temporary(&url)
}

async fn persist_user_session(
    state: &AppState,
    user: &DiscordUser,
    guilds: &[DiscordGuild],
    access_token: &str,
) -> Result<String, ApiRejection> {
    let session_id = uuid::Uuid::new_v4().to_string();
    if let Err(e) = db::save_session(&state.pool, &session_id, user, guilds, access_token).await {
        error!("[Auth] Failed to save session to SQLite: {}", e);
        return Err(internal_error(format!("Failed to save session: {}", e)));
    }
    debug!("[Auth] Created session {} for user {} ({})", session_id, user.username, user.id);
    Ok(session_id)
}

pub async fn callback(
    Query(q): Query<CallbackQuery>,
    State(state): State<AppState>,
) -> Result<Response, ApiRejection> {
    debug!("[Auth] /callback invoked with query: {:?}", q);
    let code = q
        .code
        .filter(|c| !c.is_empty())
        .ok_or_else(|| (StatusCode::BAD_REQUEST, Json(json!({ "detail": "No code provided" }))))?;

    let access_token = exchange_oauth_code(&state, &code).await?;
    let user = fetch_discord_user(&state, &access_token).await?;
    let guilds = fetch_discord_guilds(&state, &access_token).await?;
    let session_id = persist_user_session(&state, &user, &guilds, &access_token).await?;

    if let Some(mobile_key) = q.state.as_deref().and_then(|s| s.strip_prefix("mobile:")) {
        return Ok(complete_mobile_callback(&state, mobile_key, &user.username, &session_id));
    }

    let separator = if state.config.frontend_url.contains('?') { "&" } else { "?" };
    let redirect_url = format!("{}{}token={}", state.config.frontend_url, separator, session_id);
    Ok(Redirect::temporary(&redirect_url).into_response())
}

pub async fn poll_mobile_auth(
    Query(q): Query<MobilePollQuery>,
    State(state): State<AppState>,
) -> impl IntoResponse {
    let key = q.state.unwrap_or_default();
    let clean_key = key.strip_prefix("mobile:").unwrap_or(&key).trim().to_string();
    if clean_key.is_empty() {
        return Json(json!({ "authenticated": false }));
    }
    if let Ok(mut map) = state.mobile_auth_pending.write() {
        let now = std::time::Instant::now();
        map.retain(|_, (_, created)| now.duration_since(*created) < Duration::from_secs(300));
        if let Some((token, _)) = map.remove(&clean_key) {
            return Json(json!({
                "authenticated": true,
                "token": token,
            }));
        }
    }
    Json(json!({ "authenticated": false }))
}

pub async fn get_me(
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
    State(state): State<AppState>,
) -> Result<impl IntoResponse, ApiRejection> {
    let session = extract_session(&headers, Some(&q), &state).await?;
    let global_admin = is_global_admin(&state, &session.user.id);
    Ok(Json(json!({
        "user": session.user,
        "is_global_admin": global_admin
    })))
}

pub async fn logout(
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
    State(state): State<AppState>,
) -> Result<impl IntoResponse, ApiRejection> {
    if let Ok(session) = extract_session(&headers, Some(&q), &state).await {
        let _ = db::delete_session(&state.pool, &session.session_id).await;
    }
    Ok(Json(json!({ "status": "success" })))
}

fn format_guild_icon(guild_id: &str, icon: String) -> String {
    if icon.starts_with("http") {
        icon
    } else {
        format!("https://cdn.discordapp.com/icons/{}/{}.png", guild_id, icon)
    }
}

fn resolve_cached_guild_details(
    state: &AppState,
    g_id: GuildId,
    user_id_u64: u64,
    user_guild_opt: Option<&DiscordGuild>,
) -> (String, Option<String>, Option<String>, Option<String>) {
    let mut guild_name = user_guild_opt
        .map(|g| g.name.clone())
        .unwrap_or_else(|| "Discord Server".to_string());
    let mut guild_icon = user_guild_opt.and_then(|g| g.icon.clone());
    let mut user_channel_id = None;
    let mut user_channel_name = None;

    if let Some(guild) = state.serenity_cache.guild(g_id) {
        guild_name = guild.name.clone();
        if guild_icon.is_none() {
            guild_icon = guild.icon.map(|ic| ic.to_string());
        }
        if let Some(c_id) = guild.voice_states.get(&UserId::new(user_id_u64)).and_then(|vs| vs.channel_id) {
            user_channel_id = Some(c_id.to_string());
            user_channel_name = guild.channels.get(&c_id).map(|ch| ch.name.clone());
        }
    }

    (guild_name, guild_icon, user_channel_id, user_channel_name)
}

async fn build_fallback_guild_sessions(state: &AppState, session: &UserSession) -> Vec<GuildSession> {
    let mut list = Vec::with_capacity(session.guilds.len());
    for g in &session.guilds {
        let gid_u64: u64 = g.id.parse().unwrap_or(0);
        let bot_connected = state.voice_mgr.is_connected(gid_u64).await;
        let is_admin = is_guild_admin(state, session, gid_u64);
        list.push(GuildSession {
            id: g.id.clone(),
            name: g.name.clone(),
            icon: g.icon.as_ref().map(|ic| format!("https://cdn.discordapp.com/icons/{}/{}.png", g.id, ic)),
            channel_id: None,
            channel_name: None,
            bot_connected,
            bot_channel_name: None,
            listener_count: 0,
            is_admin,
        });
    }
    list
}

pub async fn get_guilds(
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
    State(state): State<AppState>,
) -> Result<impl IntoResponse, ApiRejection> {
    let session = extract_session(&headers, Some(&q), &state).await?;
    let user_id_u64: u64 = session.user.id.parse().unwrap_or(0);
    debug!("[API] /api/guilds invoked by user {} ({})", session.user.username, session.user.id);

    let user_guild_map: HashMap<_, _> = session
        .guilds
        .iter()
        .map(|g| (g.id.clone(), g.clone()))
        .collect();

    let cached_guilds = state.serenity_cache.guilds();
    debug!("[API] User has {} guilds in session; Serenity cache has {} guilds", user_guild_map.len(), cached_guilds.len());

    let mut guild_list = Vec::new();
    for g_id in cached_guilds {
        let g_id_str = g_id.to_string();
        let user_guild_opt = user_guild_map.get(&g_id_str);
        if user_guild_opt.is_none() && !user_guild_map.is_empty() {
            continue;
        }
        let bot_connected = state.voice_mgr.is_connected(g_id.get()).await;
        let (bot_channel_name, listener_count) = if bot_connected {
            let active_cid = state.voice_mgr.get_active_channel_id(g_id.get()).await;
            let (name, listeners) = state.voice_mgr.get_voice_listener_details(g_id.get(), active_cid);
            (name, listeners.len() as u32)
        } else {
            (None, 0)
        };
        let (guild_name, guild_icon, channel_id, channel_name) =
            resolve_cached_guild_details(&state, g_id, user_id_u64, user_guild_opt);
        let is_admin = is_guild_admin(&state, &session, g_id.get());

        guild_list.push(GuildSession {
            id: g_id_str.clone(),
            name: guild_name,
            icon: guild_icon.map(|ic| format_guild_icon(&g_id_str, ic)),
            channel_id,
            channel_name,
            bot_connected,
            bot_channel_name,
            listener_count,
            is_admin,
        });
    }

    if guild_list.is_empty() {
        guild_list = build_fallback_guild_sessions(&state, &session).await;
    }

    Ok(Json(json!({ "guilds": guild_list })))
}

pub async fn get_voice_status(
    headers: HeaderMap,
    Query(q): Query<AuthQuery>,
    State(state): State<AppState>,
) -> Result<impl IntoResponse, ApiRejection> {
    get_guilds(headers, Query(q), State(state)).await
}
