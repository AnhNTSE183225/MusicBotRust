mod format;
#[cfg(test)]
mod tests;
mod verify;

pub use verify::verify_cookies_live;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{OnceLock, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};
use serde::Serialize;
use tracing::info;

use crate::services::youtube::{resolve_youtube_cookies_path, DEFAULT_YOUTUBE_COOKIES_PATH};

use format::{classify_cookie_health, normalize_netscape_cookies, parse_netscape_cookies_summary};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CookieHealthState {
    Missing,
    Healthy,
    ExpiringSoon,
    Expired,
}

#[derive(Debug, Clone, Serialize)]
pub struct YoutubeCookieStatus {
    pub state: CookieHealthState,
    pub cookie_count: usize,
    pub updated_at: Option<u64>,
    pub earliest_auth_expiry: Option<u64>,
    pub last_error: Option<String>,
    pub last_error_at: Option<u64>,
    pub last_verified_at: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CookieVerifyResult {
    pub verified: bool,
    pub message: String,
    pub status: YoutubeCookieStatus,
}

#[derive(Debug, Default)]
struct CookieRuntimeState {
    last_error: Option<String>,
    last_error_at: Option<u64>,
    last_verified_at: Option<u64>,
}

static RUNTIME_STATE: OnceLock<RwLock<CookieRuntimeState>> = OnceLock::new();

fn runtime_state() -> &'static RwLock<CookieRuntimeState> {
    RUNTIME_STATE.get_or_init(|| RwLock::new(CookieRuntimeState::default()))
}

pub(super) fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn record_cookie_auth_success() {
    if let Ok(mut guard) = runtime_state().write() {
        guard.last_error = None;
        guard.last_error_at = None;
        guard.last_verified_at = Some(now_unix_secs());
    }
}

pub fn record_cookie_auth_failure(reason: &str) {
    let sanitized = reason
        .lines()
        .find(|l| !l.trim().is_empty())
        .map(|l| l.trim().trim_start_matches("ERROR:").trim())
        .unwrap_or("YouTube authentication or rate-limit failure")
        .chars()
        .take(220)
        .collect::<String>();

    if let Ok(mut guard) = runtime_state().write() {
        guard.last_error = Some(sanitized);
        guard.last_error_at = Some(now_unix_secs());
    }
}

fn reset_runtime_failure() {
    if let Ok(mut guard) = runtime_state().write() {
        guard.last_error = None;
        guard.last_error_at = None;
    }
}

pub fn target_youtube_cookies_path() -> PathBuf {
    if let Ok(env_path) = std::env::var("YOUTUBE_COOKIES_PATH") {
        let trimmed = env_path.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    PathBuf::from(DEFAULT_YOUTUBE_COOKIES_PATH)
}

fn file_mtime_secs(path: &Path) -> Option<u64> {
    fs::metadata(path)
        .ok()?
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs())
}

pub fn inspect_cookies_status() -> YoutubeCookieStatus {
    let (last_error, last_error_at, last_verified_at) = runtime_state()
        .read()
        .map(|g| (g.last_error.clone(), g.last_error_at, g.last_verified_at))
        .unwrap_or((None, None, None));

    let Some(path) = resolve_youtube_cookies_path() else {
        return YoutubeCookieStatus {
            state: CookieHealthState::Missing,
            cookie_count: 0,
            updated_at: None,
            earliest_auth_expiry: None,
            last_error,
            last_error_at,
            last_verified_at,
        };
    };

    let content = fs::read_to_string(&path).unwrap_or_default();
    let now_secs = now_unix_secs();
    let updated_at = file_mtime_secs(&path);
    let summary = parse_netscape_cookies_summary(&content, now_secs);
    let state =
        classify_cookie_health(&summary, now_secs, updated_at, last_error_at, last_verified_at);

    YoutubeCookieStatus {
        state,
        cookie_count: summary.youtube_cookie_count,
        updated_at,
        earliest_auth_expiry: summary.earliest_auth_expiry,
        last_error,
        last_error_at,
        last_verified_at,
    }
}

#[cfg(unix)]
fn restrict_cookie_file_permissions(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn restrict_cookie_file_permissions(_path: &Path) {}

pub fn save_youtube_cookies(raw_content: &str) -> Result<YoutubeCookieStatus, String> {
    let normalized = normalize_netscape_cookies(raw_content)?;
    let target_path = target_youtube_cookies_path();

    if let Some(parent) = target_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("Failed to create cookies directory: {}", e))?;
        }
    }

    let tmp_path = target_path.with_extension("txt.tmp");
    fs::write(&tmp_path, normalized.as_bytes())
        .map_err(|e| format!("Failed to write temporary cookies file: {}", e))?;
    restrict_cookie_file_permissions(&tmp_path);
    fs::rename(&tmp_path, &target_path)
        .map_err(|e| format!("Failed to save cookies file: {}", e))?;
    restrict_cookie_file_permissions(&target_path);

    reset_runtime_failure();
    let status = inspect_cookies_status();
    info!(
        target: "musicbot::youtube",
        cookie_count = status.cookie_count,
        state = ?status.state,
        "[YouTube] Saved {} YouTube/Google cookie(s) to {}",
        status.cookie_count,
        target_path.display()
    );
    Ok(status)
}

pub fn delete_youtube_cookies() -> Result<YoutubeCookieStatus, String> {
    let target_path = target_youtube_cookies_path();
    if target_path.is_file() {
        fs::remove_file(&target_path)
            .map_err(|e| format!("Failed to remove cookies file: {}", e))?;
    }
    reset_runtime_failure();
    Ok(inspect_cookies_status())
}
