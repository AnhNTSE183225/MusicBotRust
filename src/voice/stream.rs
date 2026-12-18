use std::io::Read;
use std::process::{Command, Stdio};
use std::time::Instant;
use songbird::input::ChildContainer;
use tracing::{info, warn};

use crate::models::Song;
use crate::services::youtube::{
    js_runtime_cli_args, resolve_youtube_cookies_path, StreamStrategy, PIPE_STREAM_STRATEGIES,
};

type BoxError = Box<dyn std::error::Error + Send + Sync>;
pub type PrebufferedStream = (Vec<u8>, ChildContainer);

const BROWSER_HTTP_HEADERS: &str = "Accept: text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8\r\nAccept-Language: en-us,en;q=0.5\r\nSec-Fetch-Mode: navigate\r\n";

fn spawn_direct_ffmpeg(stream_url: &str, user_agent: Option<&str>) -> Result<ChildContainer, BoxError> {
    let mut cmd = Command::new("ffmpeg");
    cmd.args([
        "-v",
        "warning",
        "-rw_timeout",
        "8000000",
        "-reconnect",
        "1",
        "-reconnect_streamed",
        "1",
        "-reconnect_on_http_error",
        "5xx",
        "-reconnect_delay_max",
        "3",
        "-headers",
        BROWSER_HTTP_HEADERS,
    ]);
    if let Some(ua) = user_agent {
        cmd.args(["-user_agent", ua]);
    }
    cmd.args([
        "-vn",
        "-i",
        stream_url,
        "-f",
        "f32le",
        "-ar",
        "48000",
        "-ac",
        "2",
        "pipe:1",
    ])
    .stdout(Stdio::piped())
    .stderr(Stdio::inherit());

    let ffmpeg = cmd.spawn()?;
    Ok(ChildContainer::from(vec![ffmpeg]))
}

fn spawn_ytdlp_ffmpeg_pipeline(
    song_url: &str,
    strategy: &StreamStrategy,
) -> Result<ChildContainer, BoxError> {
    let cookies_path = resolve_youtube_cookies_path();
    let mut ytdl_cmd = Command::new("yt-dlp");
    ytdl_cmd.args([
        "--no-playlist",
        "--force-ipv4",
        "--retries",
        "3",
        "--fragment-retries",
        "3",
    ]);
    if let Some(cookies) = &cookies_path {
        ytdl_cmd.arg("--cookies").arg(cookies);
    }
    if let Some(clients) = strategy.player_clients {
        ytdl_cmd.args(["--extractor-args", &format!("youtube:player_client={}", clients)]);
    }
    if strategy.use_js_runtime || cookies_path.is_some() {
        ytdl_cmd.args(js_runtime_cli_args(strategy.allow_remote_ejs));
    }
    let mut ytdl = ytdl_cmd
        .args([
            "-o",
            "-",
            "-f",
            strategy.format_spec,
            "--no-warnings",
            song_url,
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()?;

    let ytdl_stdout = ytdl.stdout.take().ok_or("Failed to capture yt-dlp stdout")?;

    let ffmpeg = Command::new("ffmpeg")
        .args([
            "-v", "warning", "-vn", "-i", "pipe:0", "-f", "f32le", "-ar", "48000", "-ac", "2",
            "pipe:1",
        ])
        .stdin(ytdl_stdout)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()?;

    Ok(ChildContainer::from(vec![ytdl, ffmpeg]))
}

async fn prebuffer_audio(mut container: ChildContainer) -> Result<PrebufferedStream, BoxError> {
    tokio::task::spawn_blocking(move || {
        let mut initial = Vec::with_capacity(192_000);
        let mut temp_buf = [0u8; 16384];
        while initial.len() < 192_000 {
            match container.read(&mut temp_buf) {
                Ok(0) => break,
                Ok(n) => initial.extend_from_slice(&temp_buf[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    warn!("[Voice] Error pre-buffering audio: {}", e);
                    break;
                }
            }
        }
        (initial, container)
    })
    .await
    .map_err(|e| Box::new(e) as BoxError)
}

async fn try_direct_stream(
    guild_id: u64,
    song: &Song,
    direct_url: &str,
) -> Result<Option<PrebufferedStream>, BoxError> {
    let started = Instant::now();
    let direct_container = spawn_direct_ffmpeg(direct_url, song.stream_user_agent.as_deref())?;
    let (bytes, container) = prebuffer_audio(direct_container).await?;
    let elapsed_ms = started.elapsed().as_millis() as u64;

    if !bytes.is_empty() {
        info!(
            target: "musicbot::voice",
            guild_id = guild_id,
            duration_ms = elapsed_ms,
            bytes = bytes.len(),
            mode = "direct_stream_url",
            track = %song.title,
            "[Voice] Pre-buffered '{}' via direct URL ({} bytes in {}ms)",
            song.title,
            bytes.len(),
            elapsed_ms
        );
        return Ok(Some((bytes, container)));
    }

    drop(container);
    warn!(
        target: "musicbot::voice",
        guild_id = guild_id,
        duration_ms = elapsed_ms,
        track = %song.title,
        "[Voice] Direct stream URL yielded 0 bytes for '{}', cascading through yt-dlp fallbacks",
        song.title
    );
    Ok(None)
}

async fn try_ytdlp_pipe_strategy(
    guild_id: u64,
    song: &Song,
    strategy: &StreamStrategy,
) -> Result<Option<PrebufferedStream>, BoxError> {
    let label = strategy.label;
    let started = Instant::now();
    let pipe_container = spawn_ytdlp_ffmpeg_pipeline(&song.url, strategy)?;
    let (bytes, container) = prebuffer_audio(pipe_container).await?;
    let elapsed_ms = started.elapsed().as_millis() as u64;

    if !bytes.is_empty() {
        info!(
            target: "musicbot::voice",
            guild_id = guild_id,
            duration_ms = elapsed_ms,
            bytes = bytes.len(),
            mode = "ytdlp_pipe",
            client = label,
            track = %song.title,
            "[Voice] Pre-buffered '{}' via yt-dlp pipe [strategy={}] ({} bytes in {}ms)",
            song.title,
            label,
            bytes.len(),
            elapsed_ms
        );
        return Ok(Some((bytes, container)));
    }

    drop(container);
    warn!(
        target: "musicbot::voice",
        guild_id = guild_id,
        duration_ms = elapsed_ms,
        client = label,
        track = %song.title,
        "[Voice] yt-dlp pipe [strategy={}] yielded 0 bytes for '{}', trying next fallback",
        label,
        song.title
    );
    Ok(None)
}

/// Attempts cached direct ffmpeg playback first, then iterates through yt-dlp pipe
/// strategies whenever a stream yields 0 bytes (e.g. HTTP 403 Forbidden or expired URL).
pub async fn open_audio_stream(
    guild_id: u64,
    song: &Song,
) -> Result<Option<PrebufferedStream>, BoxError> {
    if let Some(direct_url) = &song.stream_url {
        if let Some(stream) = try_direct_stream(guild_id, song, direct_url).await? {
            return Ok(Some(stream));
        }
    }

    for strategy in PIPE_STREAM_STRATEGIES {
        if let Some(stream) = try_ytdlp_pipe_strategy(guild_id, song, strategy).await? {
            return Ok(Some(stream));
        }
    }

    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::youtube::extract_song_metadata;

    #[tokio::test]
    #[ignore = "Live network test against YouTube for GitHub issue #1 tracks"]
    async fn live_streams_issue_1_tracks_without_403() -> Result<(), BoxError> {
        let urls = [
            "https://www.youtube.com/watch?v=IrpAOQT-JqA",
            "https://www.youtube.com/watch?v=7IgvTSmRmr4",
        ];

        for url in urls {
            let song = extract_song_metadata(url, None, None, None).await?;
            let stream = open_audio_stream(0, &song)
                .await?
                .ok_or_else(|| format!("open_audio_stream yielded 0 bytes for {}", url))?;
            assert!(
                !stream.0.is_empty(),
                "expected non-empty prebuffered PCM audio for {}",
                song.title
            );
            println!(
                "VERIFIED STREAM OK: '{}' -> {} prebuffered PCM bytes",
                song.title,
                stream.0.len()
            );
        }
        Ok(())
    }
}
