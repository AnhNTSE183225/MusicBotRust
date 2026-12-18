use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{OnceLock, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};
use serde::{Deserialize, Serialize};
use tokio::process::Command;
use tracing::{info, warn};

use crate::services::youtube::{
    AUDIO_FORMAT_SPEC, DEFAULT_YOUTUBE_COOKIES_PATH, js_runtime_cli_args,
    resolve_youtube_cookies_path,
};

const MAX_COOKIES_BYTES: usize = 256 * 1024;
const EXPIRING_SOON_WINDOW_SECS: u64 = 7 * 24 * 3600;
const LIVE_VERIFY_PROBE_URL: &str = "https://www.youtube.com/watch?v=jNQXAC9IVRw";

const AUTH_COOKIE_NAMES: &[&str] = &[
    "SID",
    "HSID",
    "SSID",
    "APISID",
    "SAPISID",
    "LOGIN_INFO",
    "__Secure-1PSID",
    "__Secure-3PSID",
    "__Secure-1PAPISID",
    "__Secure-3PAPISID",
];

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

fn now_unix_secs() -> u64 {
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

struct ParsedCookieSummary {
    youtube_cookie_count: usize,
    earliest_auth_expiry: Option<u64>,
    has_expired_auth_cookie: bool,
}

fn is_youtube_or_google_domain(domain: &str) -> bool {
    let d = domain.trim_start_matches('.').to_ascii_lowercase();
    d == "youtube.com"
        || d.ends_with(".youtube.com")
        || d == "google.com"
        || d.ends_with(".google.com")
}

fn parse_netscape_cookies_summary(content: &str, now_secs: u64) -> ParsedCookieSummary {
    let mut youtube_cookie_count = 0usize;
    let mut earliest_auth_expiry: Option<u64> = None;
    let mut has_expired_auth_cookie = false;

    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || (line.starts_with('#') && !line.starts_with("#HttpOnly_")) {
            continue;
        }
        let cleaned = line.strip_prefix("#HttpOnly_").unwrap_or(line);
        let parts: Vec<&str> = cleaned.split('\t').collect();
        if parts.len() < 7 || !is_youtube_or_google_domain(parts[0]) {
            continue;
        }

        youtube_cookie_count += 1;
        let expiry = parts[4].trim().parse::<u64>().unwrap_or(0);
        let name = parts[5].trim();
        if AUTH_COOKIE_NAMES.contains(&name) && expiry > 0 {
            if expiry <= now_secs {
                has_expired_auth_cookie = true;
            }
            earliest_auth_expiry = Some(match earliest_auth_expiry {
                Some(prev) => prev.min(expiry),
                None => expiry,
            });
        }
    }

    ParsedCookieSummary {
        youtube_cookie_count,
        earliest_auth_expiry,
        has_expired_auth_cookie,
    }
}

fn classify_cookie_health(
    summary: &ParsedCookieSummary,
    now_secs: u64,
    updated_at: Option<u64>,
    last_error_at: Option<u64>,
    last_verified_at: Option<u64>,
) -> CookieHealthState {
    if summary.youtube_cookie_count == 0 {
        return CookieHealthState::Missing;
    }

    let runtime_failed_after_update = match last_error_at {
        Some(err_ts) => {
            err_ts >= updated_at.unwrap_or(0) && err_ts >= last_verified_at.unwrap_or(0)
        }
        None => false,
    };

    if runtime_failed_after_update || summary.has_expired_auth_cookie {
        return CookieHealthState::Expired;
    }

    if let Some(exp) = summary.earliest_auth_expiry {
        if exp <= now_secs + EXPIRING_SOON_WINDOW_SECS {
            return CookieHealthState::ExpiringSoon;
        }
    }

    CookieHealthState::Healthy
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
    let state = classify_cookie_health(&summary, now_secs, updated_at, last_error_at, last_verified_at);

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

#[derive(Debug, Deserialize)]
struct JsonCookieEntry {
    domain: String,
    name: String,
    value: String,
    #[serde(default = "default_cookie_path")]
    path: String,
    #[serde(default)]
    secure: bool,
    #[serde(rename = "expirationDate", alias = "expiry", alias = "expires", default)]
    expiration_date: Option<f64>,
}

fn default_cookie_path() -> String {
    "/".to_string()
}

fn try_convert_json_cookies_to_netscape(trimmed: &str) -> Option<String> {
    if !trimmed.starts_with('[') && !trimmed.starts_with('{') {
        return None;
    }
    let val: serde_json::Value = serde_json::from_str(trimmed).ok()?;
    let raw_list = if val.is_array() {
        val
    } else {
        val.get("cookies")?.clone()
    };
    let entries: Vec<JsonCookieEntry> = serde_json::from_value(raw_list).ok()?;
    if entries.is_empty() {
        return None;
    }

    let mut lines = Vec::with_capacity(entries.len() + 1);
    lines.push("# Netscape HTTP Cookie File".to_string());
    for entry in entries {
        let domain = entry.domain.trim();
        let name = entry.name.trim();
        if domain.is_empty() || name.is_empty() {
            continue;
        }
        let include_subdomains = if domain.starts_with('.') { "TRUE" } else { "FALSE" };
        let path = if entry.path.trim().is_empty() { "/" } else { entry.path.trim() };
        let secure = if entry.secure { "TRUE" } else { "FALSE" };
        let expiry = entry
            .expiration_date
            .filter(|v| v.is_finite() && *v > 0.0)
            .map(|v| v.floor() as u64)
            .unwrap_or(0);
        lines.push(format!(
            "{}\t{}\t{}\t{}\t{}\t{}\t{}",
            domain, include_subdomains, path, secure, expiry, name, entry.value
        ));
    }
    Some(format!("{}\n", lines.join("\n")))
}

fn normalize_netscape_cookies(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Cookies content cannot be empty.".to_string());
    }
    if trimmed.len() > MAX_COOKIES_BYTES {
        return Err("Cookies file is too large (max 256 KB).".to_string());
    }

    let candidate = try_convert_json_cookies_to_netscape(trimmed)
        .unwrap_or_else(|| trimmed.replace("\r\n", "\n"));

    let summary = parse_netscape_cookies_summary(&candidate, now_unix_secs());
    if summary.youtube_cookie_count == 0 {
        return Err(
            "No valid YouTube/Google cookies found. Paste either Netscape cookies.txt or Cookie-Editor JSON from youtube.com."
                .to_string(),
        );
    }

    let normalized = if candidate.starts_with("# Netscape HTTP Cookie File")
        || candidate.starts_with("# HTTP Cookie File")
    {
        format!("{}\n", candidate.trim_end())
    } else {
        format!("# Netscape HTTP Cookie File\n{}\n", candidate.trim_end())
    };
    Ok(normalized)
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

pub async fn verify_cookies_live() -> CookieVerifyResult {
    let Some(path) = resolve_youtube_cookies_path() else {
        return CookieVerifyResult {
            verified: false,
            message: "No YouTube cookies file is currently configured.".to_string(),
            status: inspect_cookies_status(),
        };
    };

    let mut cmd = Command::new("yt-dlp");
    cmd.args(["--dump-json", "--no-playlist", "--no-warnings", "--force-ipv4"])
        .args(["-f", AUDIO_FORMAT_SPEC])
        .arg("--cookies")
        .arg(&path)
        .args(js_runtime_cli_args(true))
        .arg(LIVE_VERIFY_PROBE_URL)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let output = match tokio::time::timeout(std::time::Duration::from_secs(20), cmd.output()).await {
        Ok(Ok(out)) => out,
        Ok(Err(e)) => {
            let msg = format!("Failed to execute yt-dlp: {}", e);
            record_cookie_auth_failure(&msg);
            return CookieVerifyResult {
                verified: false,
                message: msg,
                status: inspect_cookies_status(),
            };
        }
        Err(_) => {
            let msg = "Live yt-dlp verification timed out after 20s.".to_string();
            record_cookie_auth_failure(&msg);
            return CookieVerifyResult {
                verified: false,
                message: msg,
                status: inspect_cookies_status(),
            };
        }
    };

    if output.status.success() {
        record_cookie_auth_success();
        info!(target: "musicbot::youtube", "[YouTube] Live cookies verification succeeded");
        return CookieVerifyResult {
            verified: true,
            message: "YouTube cookies verified live with yt-dlp!".to_string(),
            status: inspect_cookies_status(),
        };
    }

    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let msg = crate::services::youtube::format_unavailable_reason(&stderr);
    warn!(target: "musicbot::youtube", "[YouTube] Live cookies verification failed: {}", stderr);
    record_cookie_auth_failure(&msg);
    CookieVerifyResult {
        verified: false,
        message: msg,
        status: inspect_cookies_status(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_VALID_COOKIES: &str = "# Netscape HTTP Cookie File\n\
.youtube.com\tTRUE\t/\tTRUE\t1999999999\tSAPISID\tdummy_val\n\
.youtube.com\tTRUE\t/\tTRUE\t1999999999\t__Secure-3PSID\tdummy_val2\n\
#HttpOnly_.youtube.com\tTRUE\t/\tTRUE\t0\tVISITOR_INFO1_LIVE\tsession_val\n";

    #[test]
    fn parses_healthy_expiring_and_expired_auth_cookies() {
        let healthy_now = 1_900_000_000;
        let summary = parse_netscape_cookies_summary(SAMPLE_VALID_COOKIES, healthy_now);
        assert_eq!(summary.youtube_cookie_count, 3);
        assert_eq!(summary.earliest_auth_expiry, Some(1_999_999_999));
        assert!(!summary.has_expired_auth_cookie);
        assert_eq!(
            classify_cookie_health(&summary, healthy_now, Some(healthy_now), None, None),
            CookieHealthState::Healthy
        );

        let soon_now = 1_999_999_999 - 2 * 24 * 3600;
        assert_eq!(
            classify_cookie_health(&summary, soon_now, Some(soon_now), None, None),
            CookieHealthState::ExpiringSoon
        );

        let expired_now = 2_000_000_001;
        let expired_summary = parse_netscape_cookies_summary(SAMPLE_VALID_COOKIES, expired_now);
        assert!(expired_summary.has_expired_auth_cookie);
        assert_eq!(
            classify_cookie_health(&expired_summary, expired_now, Some(healthy_now), None, None),
            CookieHealthState::Expired
        );
    }

    #[test]
    fn runtime_failure_after_update_marks_cookies_expired() {
        let now = 1_900_000_000;
        let summary = parse_netscape_cookies_summary(SAMPLE_VALID_COOKIES, now);
        assert_eq!(
            classify_cookie_health(&summary, now, Some(now - 60), Some(now - 10), None),
            CookieHealthState::Expired
        );
        // Once verified again after the error, state returns to Healthy
        assert_eq!(
            classify_cookie_health(&summary, now, Some(now - 60), Some(now - 10), Some(now)),
            CookieHealthState::Healthy
        );
    }

    #[test]
    fn rejects_invalid_or_non_youtube_cookie_payloads() {
        assert!(normalize_netscape_cookies("").is_err());
        assert!(normalize_netscape_cookies("not a cookie file").is_err());
        assert!(normalize_netscape_cookies(".example.com\tTRUE\t/\tTRUE\t1999999999\tSID\tfoo").is_err());
        assert!(normalize_netscape_cookies(SAMPLE_VALID_COOKIES).is_ok());
    }

    #[test]
    fn converts_cookie_editor_json_array_to_netscape_format() {
        let json_payload = r#"[
            {
                "domain": ".youtube.com",
                "expirationDate": 1999999999.5,
                "hostOnly": false,
                "httpOnly": true,
                "name": "SAPISID",
                "path": "/",
                "secure": true,
                "session": false,
                "value": "dummy_val"
            },
            {
                "domain": "www.youtube.com",
                "hostOnly": true,
                "httpOnly": false,
                "name": "PREF",
                "path": "/",
                "secure": false,
                "session": true,
                "value": "tz=UTC"
            }
        ]"#;
        let normalized = normalize_netscape_cookies(json_payload).expect("valid JSON cookies");
        assert!(normalized.starts_with("# Netscape HTTP Cookie File\n"));
        assert!(normalized.contains(".youtube.com\tTRUE\t/\tTRUE\t1999999999\tSAPISID\tdummy_val"));
        assert!(normalized.contains("www.youtube.com\tFALSE\t/\tFALSE\t0\tPREF\ttz=UTC"));
        let summary = parse_netscape_cookies_summary(&normalized, 1_900_000_000);
        assert_eq!(summary.youtube_cookie_count, 2);
        assert_eq!(summary.earliest_auth_expiry, Some(1_999_999_999));
    }
}
