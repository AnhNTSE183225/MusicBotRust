use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;
use tokio::process::Command;
use tracing::{info, warn};

pub const AUDIO_FORMAT_SPEC: &str = "ba[acodec=opus]/ba[ext=m4a]/ba/bestaudio/best";
pub const HLS_AUDIO_FORMAT_SPEC: &str = "ba[protocol^=m3u8]/ba[ext=m4a]/ba/bestaudio/best";
pub const DEFAULT_YOUTUBE_COOKIES_PATH: &str = "data/youtube_cookies.txt";

#[derive(Debug, Clone, Copy)]
pub struct StreamStrategy {
    pub label: &'static str,
    pub player_clients: Option<&'static str>,
    pub use_js_runtime: bool,
    pub allow_remote_ejs: bool,
    pub format_spec: &'static str,
}

/// Ordered metadata strategies: try `visionos` first (bypasses the ~6s Deno JS challenge
/// while returning opus format 251), then fall back to yt-dlp's default/EJS/web/android chain.
pub const METADATA_STRATEGIES: &[StreamStrategy] = &[
    StreamStrategy {
        label: "visionos",
        player_clients: Some("visionos"),
        use_js_runtime: false,
        allow_remote_ejs: false,
        format_spec: AUDIO_FORMAT_SPEC,
    },
    StreamStrategy {
        label: "default",
        player_clients: None,
        use_js_runtime: false,
        allow_remote_ejs: false,
        format_spec: AUDIO_FORMAT_SPEC,
    },
    StreamStrategy {
        label: "default+ejs",
        player_clients: None,
        use_js_runtime: true,
        allow_remote_ejs: true,
        format_spec: AUDIO_FORMAT_SPEC,
    },
    StreamStrategy {
        label: "web_safari,mweb,web+ejs",
        player_clients: Some("web_safari,mweb,web"),
        use_js_runtime: true,
        allow_remote_ejs: true,
        format_spec: AUDIO_FORMAT_SPEC,
    },
    StreamStrategy {
        label: "android_vr,android",
        player_clients: Some("android_vr,android"),
        use_js_runtime: false,
        allow_remote_ejs: false,
        format_spec: AUDIO_FORMAT_SPEC,
    },
];

/// Ordered yt-dlp pipe strategies tried sequentially when direct ffmpeg fails (e.g. HTTP 403 / SABR).
pub const PIPE_STREAM_STRATEGIES: &[StreamStrategy] = &[
    StreamStrategy {
        label: "visionos",
        player_clients: Some("visionos"),
        use_js_runtime: false,
        allow_remote_ejs: false,
        format_spec: AUDIO_FORMAT_SPEC,
    },
    StreamStrategy {
        label: "default",
        player_clients: None,
        use_js_runtime: false,
        allow_remote_ejs: false,
        format_spec: AUDIO_FORMAT_SPEC,
    },
    StreamStrategy {
        label: "default+ejs",
        player_clients: None,
        use_js_runtime: true,
        allow_remote_ejs: true,
        format_spec: AUDIO_FORMAT_SPEC,
    },
    StreamStrategy {
        label: "hls+ejs",
        player_clients: None,
        use_js_runtime: true,
        allow_remote_ejs: true,
        format_spec: HLS_AUDIO_FORMAT_SPEC,
    },
    StreamStrategy {
        label: "web_safari,mweb,web+ejs",
        player_clients: Some("web_safari,mweb,web"),
        use_js_runtime: true,
        allow_remote_ejs: true,
        format_spec: AUDIO_FORMAT_SPEC,
    },
    StreamStrategy {
        label: "android_vr,android",
        player_clients: Some("android_vr,android"),
        use_js_runtime: false,
        allow_remote_ejs: false,
        format_spec: AUDIO_FORMAT_SPEC,
    },
];

static DETECTED_JS_RUNTIMES: OnceLock<Vec<&'static str>> = OnceLock::new();

pub(crate) fn probe_cli_version(bin: &str) -> bool {
    std::process::Command::new(bin)
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

pub(super) fn detect_js_runtimes() -> &'static [&'static str] {
    DETECTED_JS_RUNTIMES
        .get_or_init(|| {
            const CANDIDATES: &[(&str, &str)] = &[
                ("deno", "deno"),
                ("node", "node"),
                ("bun", "bun"),
                ("quickjs", "qjs"),
            ];
            let mut found = Vec::new();
            for &(runtime_name, bin) in CANDIDATES {
                if probe_cli_version(bin) {
                    found.push(runtime_name);
                }
            }
            found
        })
        .as_slice()
}

pub fn js_runtime_cli_args(allow_remote_ejs: bool) -> Vec<String> {
    let runtimes = detect_js_runtimes();
    if runtimes.is_empty() {
        return Vec::new();
    }
    let mut args = Vec::with_capacity(runtimes.len() * 2 + if allow_remote_ejs { 2 } else { 0 });
    for runtime in runtimes {
        args.push("--js-runtimes".to_string());
        args.push((*runtime).to_string());
    }
    if allow_remote_ejs {
        args.push("--remote-components".to_string());
        args.push("ejs:github".to_string());
    }
    args
}

/// Resolves an optional Netscape `cookies.txt` path dynamically from `YOUTUBE_COOKIES_PATH`
/// or `data/youtube_cookies.txt`, so cookies can be added/refreshed on disk without restarting.
pub fn resolve_youtube_cookies_path() -> Option<PathBuf> {
    if let Ok(env_path) = std::env::var("YOUTUBE_COOKIES_PATH") {
        let trimmed = env_path.trim();
        if !trimmed.is_empty() && Path::new(trimmed).is_file() {
            return Some(PathBuf::from(trimmed));
        }
    }
    let default_path = Path::new(DEFAULT_YOUTUBE_COOKIES_PATH);
    if default_path.is_file() {
        return Some(default_path.to_path_buf());
    }
    None
}

pub fn build_ytdlp_dump_json_command(
    target: &str,
    strategy: &StreamStrategy,
    cookies_path: Option<&Path>,
) -> Command {
    let mut cmd = Command::new("yt-dlp");
    cmd.args(["--dump-json", "--no-playlist", "--no-warnings", "--force-ipv4"])
        .args(["-f", strategy.format_spec]);
    if let Some(cookies) = cookies_path {
        cmd.arg("--cookies").arg(cookies);
    }
    if let Some(clients) = strategy.player_clients {
        cmd.args(["--extractor-args", &format!("youtube:player_client={}", clients)]);
    }
    if strategy.use_js_runtime {
        cmd.args(js_runtime_cli_args(strategy.allow_remote_ejs));
    }
    cmd.arg("--")
        .arg(target)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    cmd
}

pub fn log_ytdlp_runtime_diagnostics() {
    let runtimes = detect_js_runtimes();
    let cookies_path = resolve_youtube_cookies_path();
    match std::process::Command::new("yt-dlp")
        .arg("--version")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
    {
        Ok(out) if out.status.success() => {
            let ver = String::from_utf8_lossy(&out.stdout).trim().to_string();
            info!(
                target: "musicbot::youtube",
                ytdlp_version = %ver,
                js_runtimes = ?runtimes,
                cookies_configured = cookies_path.is_some(),
                "[YouTube] yt-dlp {} ready (JS runtimes: {:?}, cookies: {})",
                ver,
                runtimes,
                cookies_path
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "none".to_string())
            );
            if runtimes.is_empty() {
                warn!(
                    target: "musicbot::youtube",
                    "[YouTube] No JS runtime (deno/node/bun/qjs) detected on PATH; YouTube EJS challenge fallbacks may fail with HTTP 403"
                );
            }
        }
        _ => {
            warn!(
                target: "musicbot::youtube",
                "[YouTube] yt-dlp executable not found or failed --version check on PATH"
            );
        }
    }
}
