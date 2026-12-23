use std::process::Stdio;
use std::time::Instant;
use tokio::process::Command;
use tracing::{info, warn};

use crate::models::{PlaylistPreviewResponse, PlaylistTrackItem, Song, SongStatus};
use crate::services::youtube::{
    format_unavailable_reason, is_rate_limit_or_bot_check, is_youtube_link,
    resolve_youtube_cookies_path, sanitize_query,
};

pub const DEFAULT_PLAYLIST_PAGE_SIZE: usize = 20;

fn pick_flat_entry_thumbnail(entry: &serde_json::Value, video_id: &str) -> Option<String> {
    if let Some(t) = entry.get("thumbnail").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
        return Some(t.to_string());
    }
    if let Some(arr) = entry.get("thumbnails").and_then(|v| v.as_array()) {
        if let Some(last_url) = arr
            .iter()
            .rev()
            .filter_map(|item| item.get("url").and_then(|u| u.as_str()))
            .find(|s| !s.is_empty())
        {
            return Some(last_url.to_string());
        }
    }
    if !video_id.is_empty() {
        return Some(format!("https://i.ytimg.com/vi/{}/hqdefault.jpg", video_id));
    }
    None
}

/// Parses a `yt-dlp --flat-playlist --dump-single-json --playlist-end 1 ytsearch1:...` response
/// into a lightweight preview `Song` (no stream URL extraction / Deno JS solver needed).
pub fn parse_flat_search_preview_json(
    val: &serde_json::Value,
    requester_name: Option<String>,
) -> Option<Song> {
    let entry = val.get("entries")?.as_array()?.first()?;
    let id = entry.get("id").and_then(|v| v.as_str()).unwrap_or("").trim();
    let raw_url = entry.get("url").and_then(|v| v.as_str()).unwrap_or("").trim();
    let url = if raw_url.starts_with("http") {
        raw_url.to_string()
    } else if !id.is_empty() {
        format!("https://www.youtube.com/watch?v={}", id)
    } else {
        return None;
    };

    let title = entry
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or("Unknown Title")
        .to_string();
    let artist = entry
        .get("artist")
        .or_else(|| entry.get("channel"))
        .or_else(|| entry.get("uploader"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let duration = entry.get("duration").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let thumbnail = pick_flat_entry_thumbnail(entry, id);

    Some(Song {
        url,
        title,
        artist,
        thumbnail,
        duration,
        status: SongStatus::Ready,
        requester_id: None,
        requester_handle: requester_name.clone(),
        requester_name,
        requester_avatar: None,
        queue_id: Some(uuid::Uuid::new_v4().to_string()),
        error: None,
        stream_url: None,
        stream_user_agent: None,
    })
}

/// Fast lightweight search preview for AI suggestions/auto-queue.
/// Uses `--flat-playlist` so it skips Deno JS challenge solving and audio stream URL extraction.
pub async fn search_song_preview(
    query: &str,
    requester_name: Option<String>,
) -> Result<Song, Box<dyn std::error::Error + Send + Sync>> {
    let started = Instant::now();
    let clean = sanitize_query(query);
    let search_spec = if is_youtube_link(&clean) {
        clean.clone()
    } else {
        format!("ytsearch1:{}", clean)
    };

    let mut cmd = Command::new("yt-dlp");
    cmd.args([
        "--flat-playlist",
        "--dump-single-json",
        "--playlist-end",
        "1",
        "--no-warnings",
        "--force-ipv4",
    ]);
    let cookies_path = resolve_youtube_cookies_path();
    if let Some(cookies) = &cookies_path {
        cmd.arg("--cookies").arg(cookies);
    }

    let output = tokio::time::timeout(
        tokio::time::Duration::from_secs(10),
        cmd.arg(&search_spec)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output(),
    )
    .await
    .map_err(|_| format!("Search preview timed out for '{}'", clean))??;

    let duration_ms = started.elapsed().as_millis() as u64;
    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr).trim().to_string();
        if is_rate_limit_or_bot_check(&err) {
            crate::services::youtube_cookies::record_cookie_auth_failure(&err);
        }
        warn!(
            target: "musicbot::youtube",
            duration_ms = duration_ms,
            query = %clean,
            "[YouTube] Fast preview search failed ({}ms): {}",
            duration_ms,
            err
        );
        return Err(format_unavailable_reason(&err).into());
    }

    let json_str = String::from_utf8_lossy(&output.stdout);
    let val: serde_json::Value = serde_json::from_str(&json_str)?;
    let song = parse_flat_search_preview_json(&val, requester_name)
        .ok_or_else(|| format!("No search results found for '{}'", clean))?;

    info!(
        target: "musicbot::youtube",
        duration_ms = duration_ms,
        title = %song.title,
        cookies_configured = cookies_path.is_some(),
        "[YouTube] Preview resolved in {}ms: {}",
        duration_ms,
        song.title
    );
    Ok(song)
}

fn parse_playlist_track_item(e: &serde_json::Value, index: i32) -> PlaylistTrackItem {
    let id = e.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let e_title = e
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or("Track")
        .to_string();
    let artist = e
        .get("uploader")
        .or_else(|| e.get("channel"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let duration = e.get("duration").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let track_url = e
        .get("url")
        .and_then(|v| v.as_str())
        .map(|s| {
            if s.starts_with("http") {
                s.to_string()
            } else {
                format!("https://www.youtube.com/watch?v={}", s)
            }
        })
        .unwrap_or_else(|| format!("https://www.youtube.com/watch?v={}", id));
    let thumb = e
        .get("thumbnail")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| format!("https://i.ytimg.com/vi/{}/hqdefault.jpg", id));

    PlaylistTrackItem {
        index,
        id,
        title: e_title,
        artist,
        duration,
        url: track_url,
        thumbnail: thumb,
    }
}

/// Parses a `yt-dlp --flat-playlist -J` payload sliced via `--playlist-items (offset+1):(offset+limit+1)`.
pub fn parse_playlist_preview_json(
    val: &serde_json::Value,
    offset: usize,
    limit: usize,
) -> PlaylistPreviewResponse {
    let page_limit = limit.clamp(1, 50);
    let title = val
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or("YouTube Playlist")
        .to_string();
    let uploader = val
        .get("uploader")
        .or_else(|| val.get("channel"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let playlist_thumb = val
        .get("thumbnail")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    let entries = val
        .get("entries")
        .and_then(|v| v.as_array())
        .map(|v| v.as_slice())
        .unwrap_or(&[]);

    // Requesting page_limit + 1 items lets us detect more tracks even on endless Mix (RD...) feeds
    // where playlist_count is null.
    let has_more_from_probe = entries.len() > page_limit;
    let slice_len = entries.len().min(page_limit);

    let tracks: Vec<PlaylistTrackItem> = entries[..slice_len]
        .iter()
        .enumerate()
        .map(|(i, e)| parse_playlist_track_item(e, (offset + i + 1) as i32))
        .collect();

    let thumbnail = if playlist_thumb.is_empty() && !tracks.is_empty() {
        tracks[0].thumbnail.clone()
    } else {
        playlist_thumb
    };

    let known_count = val
        .get("playlist_count")
        .and_then(|v| v.as_u64())
        .map(|n| n as usize);
    let loaded_end = offset + tracks.len();
    let has_more = has_more_from_probe || known_count.map(|c| loaded_end < c).unwrap_or(false);
    let total_tracks = known_count.map(|c| c.max(loaded_end)).unwrap_or(loaded_end);

    PlaylistPreviewResponse {
        title,
        uploader,
        thumbnail,
        total_tracks,
        offset,
        has_more,
        tracks,
    }
}

pub async fn preview_playlist(
    url: &str,
    offset: usize,
    limit: usize,
) -> Result<PlaylistPreviewResponse, Box<dyn std::error::Error + Send + Sync>> {
    let started = Instant::now();
    let clean = sanitize_query(url);
    let page_limit = limit.clamp(1, 50);
    let start_item = offset + 1;
    let fetch_end = offset + page_limit + 1;
    let range_arg = format!("{}:{}", start_item, fetch_end);

    let mut cmd = Command::new("yt-dlp");
    cmd.arg("--flat-playlist")
        .args(["--playlist-items", &range_arg])
        .arg("--no-warnings")
        .arg("-J");
    if let Some(cookies) = resolve_youtube_cookies_path() {
        cmd.arg("--cookies").arg(cookies);
    }
    let fut = cmd
        .arg(&clean)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output();

    let output = match tokio::time::timeout(tokio::time::Duration::from_secs(20), fut).await {
        Ok(res) => res?,
        Err(_) => {
            warn!(
                target: "musicbot::youtube",
                duration_ms = started.elapsed().as_millis() as u64,
                url = %clean,
                range = %range_arg,
                "[YouTube] Playlist preview timed out after 20s"
            );
            return Err("Playlist preview timed out. Try pasting a public playlist or YouTube Mix URL with a video ID.".into());
        }
    };

    let duration_ms = started.elapsed().as_millis() as u64;
    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr);
        warn!(
            target: "musicbot::youtube",
            duration_ms = duration_ms,
            url = %clean,
            range = %range_arg,
            "[YouTube] Playlist preview failed ({}ms): {}",
            duration_ms,
            err.trim()
        );
        return Err(format_unavailable_reason(&err).into());
    }

    let json_str = String::from_utf8_lossy(&output.stdout);
    let val: serde_json::Value = serde_json::from_str(&json_str)?;
    let parsed = parse_playlist_preview_json(&val, offset, page_limit);

    info!(
        target: "musicbot::youtube",
        duration_ms = duration_ms,
        url = %clean,
        range = %range_arg,
        returned = parsed.tracks.len(),
        has_more = parsed.has_more,
        "[YouTube] Playlist preview extracted {} tracks in {}ms (has_more={})",
        parsed.tracks.len(),
        duration_ms,
        parsed.has_more
    );

    Ok(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_paginated_playlist_preview_with_probe_item() {
        let entries: Vec<serde_json::Value> = (1..=21)
            .map(|i| serde_json::json!({ "id": format!("vid{}", i), "title": format!("Song {}", i), "duration": 120.0 }))
            .collect();
        let payload = serde_json::json!({
            "title": "Mix - Test",
            "entries": entries
        });

        let page1 = parse_playlist_preview_json(&payload, 0, 20);
        assert_eq!(page1.tracks.len(), 20);
        assert!(page1.has_more);
        assert_eq!(page1.tracks[0].index, 1);
        assert_eq!(page1.tracks[19].index, 20);

        let page2_entries: Vec<serde_json::Value> = (21..=25)
            .map(|i| serde_json::json!({ "id": format!("vid{}", i), "title": format!("Song {}", i), "duration": 100.0 }))
            .collect();
        let payload2 = serde_json::json!({
            "title": "Mix - Test",
            "playlist_count": 25,
            "entries": page2_entries
        });
        let page2 = parse_playlist_preview_json(&payload2, 20, 20);
        assert_eq!(page2.tracks.len(), 5);
        assert!(!page2.has_more);
        assert_eq!(page2.tracks[0].index, 21);
        assert_eq!(page2.tracks[4].index, 25);
        assert_eq!(page2.total_tracks, 25);
    }

    #[test]
    fn parses_flat_search_preview_json_without_stream_url() {
        let payload = serde_json::json!({
            "entries": [{
                "id": "hQ5x8pHoIPA",
                "title": "Nujabes - Feather",
                "channel": "Nujabes Official",
                "duration": 176.0,
                "url": "https://www.youtube.com/watch?v=hQ5x8pHoIPA",
                "thumbnails": [
                    { "url": "https://i.ytimg.com/vi/hQ5x8pHoIPA/default.jpg" },
                    { "url": "https://i.ytimg.com/vi/hQ5x8pHoIPA/hqdefault.jpg" }
                ]
            }]
        });

        let song = parse_flat_search_preview_json(&payload, Some("AI Assistant".to_string()))
            .expect("should parse preview song");
        assert_eq!(song.title, "Nujabes - Feather");
        assert_eq!(song.artist.as_deref(), Some("Nujabes Official"));
        assert_eq!(song.duration, 176.0);
        assert_eq!(song.url, "https://www.youtube.com/watch?v=hQ5x8pHoIPA");
        assert_eq!(
            song.thumbnail.as_deref(),
            Some("https://i.ytimg.com/vi/hQ5x8pHoIPA/hqdefault.jpg")
        );
        assert!(song.stream_url.is_none());
    }
}
