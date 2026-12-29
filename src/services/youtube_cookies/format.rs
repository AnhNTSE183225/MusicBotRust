use serde::Deserialize;

use super::{now_unix_secs, CookieHealthState};

const MAX_COOKIES_BYTES: usize = 256 * 1024;
const EXPIRING_SOON_WINDOW_SECS: u64 = 7 * 24 * 3600;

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

pub(super) struct ParsedCookieSummary {
    pub(super) youtube_cookie_count: usize,
    pub(super) earliest_auth_expiry: Option<u64>,
    pub(super) has_expired_auth_cookie: bool,
}

fn is_youtube_or_google_domain(domain: &str) -> bool {
    let d = domain.trim_start_matches('.').to_ascii_lowercase();
    d == "youtube.com"
        || d.ends_with(".youtube.com")
        || d == "google.com"
        || d.ends_with(".google.com")
}

pub(super) fn parse_netscape_cookies_summary(content: &str, now_secs: u64) -> ParsedCookieSummary {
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

pub(super) fn classify_cookie_health(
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

fn format_json_cookie_line(entry: JsonCookieEntry) -> Option<String> {
    let domain = entry.domain.trim();
    let name = entry.name.trim();
    if domain.is_empty() || name.is_empty() {
        return None;
    }
    let include_subdomains = if domain.starts_with('.') { "TRUE" } else { "FALSE" };
    let path = if entry.path.trim().is_empty() {
        "/"
    } else {
        entry.path.trim()
    };
    let secure = if entry.secure { "TRUE" } else { "FALSE" };
    let expiry = entry
        .expiration_date
        .filter(|v| v.is_finite() && *v > 0.0)
        .map(|v| v.floor() as u64)
        .unwrap_or(0);
    Some(format!(
        "{}\t{}\t{}\t{}\t{}\t{}\t{}",
        domain, include_subdomains, path, secure, expiry, name, entry.value
    ))
}

pub(super) fn try_convert_json_cookies_to_netscape(trimmed: &str) -> Option<String> {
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
    lines.extend(entries.into_iter().filter_map(format_json_cookie_line));
    Some(format!("{}\n", lines.join("\n")))
}

pub(super) fn normalize_netscape_cookies(raw: &str) -> Result<String, String> {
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
