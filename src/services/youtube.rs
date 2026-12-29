mod metadata;
mod strategies;
#[cfg(test)]
mod tests;

use regex::Regex;

pub use crate::services::youtube_preview::{
    preview_playlist, search_song_preview, DEFAULT_PLAYLIST_PAGE_SIZE,
};
pub use metadata::{extract_song_metadata, fetch_stream_url_for_url};
pub(crate) use strategies::probe_cli_version;
pub use strategies::{
    build_ytdlp_dump_json_command, js_runtime_cli_args, log_ytdlp_runtime_diagnostics,
    resolve_youtube_cookies_path, StreamStrategy, AUDIO_FORMAT_SPEC, DEFAULT_YOUTUBE_COOKIES_PATH,
    PIPE_STREAM_STRATEGIES,
};

pub fn sanitize_query(query: &str) -> String {
    let q = query.trim();
    if let Ok(re) = Regex::new(r#"src=["']([^"']+)["']"#) {
        if let Some(matched) = re.captures(q).and_then(|caps| caps.get(1)) {
            return matched.as_str().trim().to_string();
        }
    }
    q.to_string()
}

pub fn is_youtube_link(query: &str) -> bool {
    let clean = sanitize_query(query).to_lowercase();
    Regex::new(r"^(https?://)?([a-z0-9-]+\.)?(youtube\.com|youtu\.be)/")
        .map(|re| re.is_match(&clean))
        .unwrap_or(false)
}

pub fn resolve_metadata_target(clean: &str) -> String {
    if is_youtube_link(clean) {
        clean.to_string()
    } else {
        format!("ytsearch1:{}", clean)
    }
}

pub(crate) fn is_rate_limit_or_bot_check(raw_err: &str) -> bool {
    let lower = raw_err.to_lowercase();
    lower.contains("not a bot")
        || lower.contains("too many requests")
        || lower.contains("http error 429")
}

const UNAVAILABLE_PATTERNS: &[(&[&str], &str)] = &[
    (&["private video"], "Video is private and unavailable."),
    (
        &[
            "video unavailable",
            "this video is not available",
            "has been removed",
            "account associated with this video has been terminated",
        ],
        "Video is unavailable or has been removed from YouTube.",
    ),
    (
        &["sign in", "confirm your age", "age-restricted"],
        "Video requires YouTube sign-in or age verification.",
    ),
    (
        &["copyright"],
        "Video is blocked due to a copyright restriction.",
    ),
    (
        &["403", "forbidden", "429"],
        "Video stream is blocked or rate-limited by YouTube (HTTP 403/429).",
    ),
    (
        &["requested format is not available"],
        "No playable audio stream is available for this video.",
    ),
];

pub fn format_unavailable_reason(raw_err: &str) -> String {
    let lower = raw_err.to_lowercase();
    if is_rate_limit_or_bot_check(&lower) {
        return "YouTube rate-limited or bot-checked this server (HTTP 429). Configure data/youtube_cookies.txt or retry shortly.".to_string();
    }
    for (needles, message) in UNAVAILABLE_PATTERNS {
        if needles.iter().any(|needle| lower.contains(needle)) {
            return (*message).to_string();
        }
    }
    let first_line = raw_err
        .lines()
        .find(|l| !l.trim().is_empty())
        .map(|l| l.trim().trim_start_matches("ERROR:").trim())
        .unwrap_or("Unknown extraction error");
    format!("Video is unavailable or having issues: {}", first_line)
}
