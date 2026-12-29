use std::path::Path;
use std::time::Instant;
use tracing::{info, warn};

use crate::models::{Song, SongStatus};

use super::strategies::{
    build_ytdlp_dump_json_command, detect_js_runtimes, resolve_youtube_cookies_path,
    StreamStrategy, METADATA_STRATEGIES,
};
use super::{
    format_unavailable_reason, is_rate_limit_or_bot_check, resolve_metadata_target, sanitize_query,
};

async fn run_ytdlp_dump_json(
    target: &str,
    strategy: &StreamStrategy,
    cookies_path: Option<&Path>,
) -> Result<std::process::Output, Box<dyn std::error::Error + Send + Sync>> {
    let mut cmd = build_ytdlp_dump_json_command(target, strategy, cookies_path);
    let output = cmd.output().await?;
    Ok(output)
}

async fn run_metadata_strategy(
    target: &str,
    strategy: &StreamStrategy,
    cookies_path: Option<&Path>,
) -> Result<(serde_json::Value, &'static str), String> {
    use crate::services::ytdlp_worker::{extract_metadata_warm, WorkerExtractOutcome};

    let runtimes = detect_js_runtimes();
    match extract_metadata_warm(target, strategy, runtimes, cookies_path).await {
        WorkerExtractOutcome::Ok(val) => return Ok((val, "warm_worker")),
        WorkerExtractOutcome::ExtractionError(err) => return Err(err),
        WorkerExtractOutcome::WorkerUnavailable(reason) => {
            warn!(
                target: "musicbot::youtube",
                client = strategy.label,
                "[YouTube] Warm worker unavailable ({}), falling back to CLI yt-dlp",
                reason
            );
        }
    }

    let output = run_ytdlp_dump_json(target, strategy, cookies_path)
        .await
        .map_err(|e| e.to_string())?;
    if output.status.success() {
        let json_str = String::from_utf8_lossy(&output.stdout);
        let val: serde_json::Value = serde_json::from_str(&json_str).map_err(|e| e.to_string())?;
        Ok((val, "cli_fallback"))
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_string())
    }
}

async fn fetch_direct_metadata(
    target: &str,
) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
    let started = Instant::now();
    let cookies_path = resolve_youtube_cookies_path();
    let mut last_err = String::new();

    for strategy in METADATA_STRATEGIES {
        let outcome = run_metadata_strategy(target, strategy, cookies_path.as_deref()).await;
        let duration_ms = started.elapsed().as_millis() as u64;
        match outcome {
            Ok((val, engine)) => {
                let has_stream_url = val.get("url").and_then(|v| v.as_str()).is_some();
                info!(
                    target: "musicbot::youtube",
                    duration_ms = duration_ms,
                    client = strategy.label,
                    engine = engine,
                    has_stream_url = has_stream_url,
                    cookies_configured = cookies_path.is_some(),
                    query = %target,
                    "[YouTube] Extracted direct metadata in {}ms (strategy={}, engine={}, cached_stream={})",
                    duration_ms,
                    strategy.label,
                    engine,
                    has_stream_url
                );
                if cookies_path.is_some() {
                    crate::services::youtube_cookies::record_cookie_auth_success();
                }
                return Ok(val);
            }
            Err(err) => {
                last_err = err;
                warn!(
                    target: "musicbot::youtube",
                    duration_ms = duration_ms,
                    query = %target,
                    client = strategy.label,
                    "[YouTube] Metadata strategy '{}' failed: {}",
                    strategy.label,
                    last_err
                );
                if is_rate_limit_or_bot_check(&last_err) {
                    crate::services::youtube_cookies::record_cookie_auth_failure(&last_err);
                    break;
                }
            }
        }
    }

    Err(format_unavailable_reason(&last_err).into())
}

pub(super) fn song_from_metadata_json(
    val: &serde_json::Value,
    fallback_url: &str,
    requester_id: Option<String>,
    requester_name: Option<String>,
    requester_avatar: Option<String>,
) -> Song {
    let title = val
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or("Unknown Title")
        .to_string();
    let artist = ["artist", "uploader", "channel"]
        .into_iter()
        .find_map(|field| {
            val.get(field)
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        });
    let thumbnail = val.get("thumbnail").and_then(|v| v.as_str()).map(|s| s.to_string());
    let duration = val.get("duration").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let webpage_url = val
        .get("webpage_url")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| fallback_url.to_string());
    let stream_url = val
        .get("url")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    let stream_user_agent = val
        .get("http_headers")
        .and_then(|h| h.get("User-Agent"))
        .and_then(|u| u.as_str())
        .map(|s| s.to_string());

    Song {
        url: webpage_url,
        title,
        artist,
        thumbnail,
        duration,
        status: SongStatus::Ready,
        requester_id,
        requester_handle: requester_name.clone(),
        requester_name,
        requester_avatar,
        queue_id: Some(uuid::Uuid::new_v4().to_string()),
        error: None,
        stream_url,
        stream_user_agent,
    }
}

pub async fn extract_song_metadata(
    query: &str,
    requester_id: Option<String>,
    requester_name: Option<String>,
    requester_avatar: Option<String>,
) -> Result<Song, Box<dyn std::error::Error + Send + Sync>> {
    let started = Instant::now();
    let clean = sanitize_query(query);

    let target = resolve_metadata_target(&clean);
    let val = fetch_direct_metadata(&target).await?;
    let song = song_from_metadata_json(&val, query, requester_id, requester_name, requester_avatar);

    let total_ms = started.elapsed().as_millis() as u64;
    info!(
        target: "musicbot::youtube",
        duration_ms = total_ms,
        title = %song.title,
        "[YouTube] Song metadata ready in {}ms: {}",
        total_ms,
        song.title
    );

    Ok(song)
}

/// Resolves only the direct audio stream URL and User-Agent for an existing YouTube URL,
/// used to prefetch the upcoming queued track so transitions hit direct ffmpeg (~350ms).
pub async fn fetch_stream_url_for_url(
    url: &str,
) -> Result<(String, Option<String>), Box<dyn std::error::Error + Send + Sync>> {
    let val = fetch_direct_metadata(url).await?;
    let stream_url = val
        .get("url")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .ok_or_else(|| "No direct stream URL returned by yt-dlp".to_string())?;
    let user_agent = val
        .get("http_headers")
        .and_then(|h| h.get("User-Agent"))
        .and_then(|u| u.as_str())
        .map(|s| s.to_string());
    Ok((stream_url, user_agent))
}
