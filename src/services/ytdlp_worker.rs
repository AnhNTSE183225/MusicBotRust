use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;
use tracing::{info, warn};

use crate::services::youtube::{probe_cli_version, StreamStrategy};

const WORKER_INIT_TIMEOUT: Duration = Duration::from_secs(10);
const WORKER_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Persistent Python worker that imports `yt_dlp` once (including from the standalone zip
/// executable on Linux/ARM64) and caches `YoutubeDL` instances keyed by strategy & cookie mtime.
/// Real fd 1 is duplicated for line-delimited JSON IPC and `sys.stdout` is redirected to stderr
/// so third-party prints can never corrupt the protocol.
const YTDLP_WORKER_PY: &str = r#"
import json
import os
import sys

proto_fd = os.dup(1)
proto_out = os.fdopen(proto_fd, "w", encoding="utf-8", buffering=1)
sys.stdout = sys.stderr

def send(obj):
    proto_out.write(json.dumps(obj, separators=(",", ":")) + "\n")
    proto_out.flush()

ytdlp_hint = sys.argv[1] if len(sys.argv) > 1 else ""
try:
    import yt_dlp
except ImportError:
    if ytdlp_hint and os.path.isfile(ytdlp_hint):
        sys.path.insert(0, ytdlp_hint)
    try:
        import yt_dlp
    except Exception as exc:
        send({"id": 0, "ok": False, "fatal": True, "error": f"Failed to import yt_dlp: {exc}"})
        sys.exit(2)

send({"id": 0, "ready": True, "version": getattr(yt_dlp.version, "__version__", "unknown")})

MAX_CACHE = 4
ydl_cache = {}

def get_cookie_mtime(path):
    if not path:
        return None
    try:
        return os.stat(path).st_mtime_ns
    except OSError:
        return None

def get_ydl(req):
    fmt = req.get("format_spec") or "bestaudio/best"
    clients = (req.get("player_clients") or "").strip()
    runtimes = tuple(req.get("js_runtimes") or [])
    remote_ejs = bool(req.get("allow_remote_ejs"))
    cookies = (req.get("cookies_path") or "").strip() or None
    cookie_mtime = get_cookie_mtime(cookies)

    key = (fmt, clients, runtimes, remote_ejs, cookies, cookie_mtime)
    ydl = ydl_cache.get(key)
    if ydl is not None:
        return ydl

    opts = {
        "quiet": True,
        "no_warnings": True,
        "noplaylist": True,
        "format": fmt,
        "source_address": "0.0.0.0",
    }
    if cookies and cookie_mtime is not None:
        opts["cookiefile"] = cookies
    if clients:
        client_list = [c.strip() for c in clients.split(",") if c.strip()]
        if client_list:
            opts["extractor_args"] = {"youtube": {"player_client": client_list}}
    if runtimes:
        opts["js_runtimes"] = {r: {} for r in runtimes}
        if remote_ejs:
            opts["remote_components"] = ["ejs:github"]
    else:
        opts["js_runtimes"] = {}

    if len(ydl_cache) >= MAX_CACHE:
        old_key = next(iter(ydl_cache))
        old_ydl = ydl_cache.pop(old_key)
        try:
            old_ydl.close()
        except Exception:
            pass

    ydl = yt_dlp.YoutubeDL(opts)
    # Prevent YoutubeDL.close() from ever overwriting freshly uploaded cookies on disk
    # or bumping the file mtime tracked by youtube_cookies.rs.
    ydl.params["cookiefile"] = None
    ydl_cache[key] = ydl
    return ydl

def extract_slim(req):
    target = req["target"]
    ydl = get_ydl(req)
    info = ydl.extract_info(target, download=False)
    if not info:
        raise ValueError("No video metadata returned by yt-dlp")
    if info.get("_type") == "playlist" or "entries" in info:
        entries = info.get("entries") or []
        info = next((e for e in entries if e), None)
        if not info:
            raise ValueError("No search results found")
    sanitized = ydl.sanitize_info(info) or {}
    # Omit null keys so the payload matches `yt-dlp --dump-json` semantics.
    slim = {
        k: sanitized[k]
        for k in ("title", "artist", "uploader", "channel", "thumbnail", "duration", "webpage_url", "url")
        if sanitized.get(k) is not None
    }
    headers = sanitized.get("http_headers") or {}
    ua = headers.get("User-Agent")
    if ua:
        slim["http_headers"] = {"User-Agent": ua}
    return slim

for raw_line in sys.stdin:
    line = raw_line.strip()
    if not line:
        continue
    req_id = 0
    try:
        req = json.loads(line)
        req_id = int(req.get("id", 0))
        action = req.get("action")
        if action == "ping":
            send({"id": req_id, "ok": True, "data": {"pong": True}})
        elif action == "extract":
            send({"id": req_id, "ok": True, "data": extract_slim(req)})
        else:
            send({"id": req_id, "ok": False, "error": f"Unknown action: {action}"})
    except Exception as exc:
        send({"id": req_id, "ok": False, "error": str(exc)})
"#;

pub enum WorkerExtractOutcome {
    Ok(Value),
    ExtractionError(String),
    WorkerUnavailable(String),
}

struct WorkerProcess {
    _child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
    busy: bool,
}

static WARM_WORKER: OnceLock<Mutex<Option<WorkerProcess>>> = OnceLock::new();
static WORKER_FATALLY_DISABLED: AtomicBool = AtomicBool::new(false);
static DETECTED_PYTHON: OnceLock<Option<&'static str>> = OnceLock::new();
static DETECTED_YTDLP_PATH: OnceLock<Option<PathBuf>> = OnceLock::new();

fn worker_slot() -> &'static Mutex<Option<WorkerProcess>> {
    WARM_WORKER.get_or_init(|| Mutex::new(None))
}

fn detect_python_bin() -> Option<&'static str> {
    *DETECTED_PYTHON.get_or_init(|| {
        ["python3", "python"]
            .into_iter()
            .find(|&candidate| probe_cli_version(candidate))
    })
}

fn find_in_path(name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
        #[cfg(windows)]
        {
            let exe = dir.join(format!("{}.exe", name));
            if exe.is_file() {
                return Some(exe);
            }
        }
    }
    None
}

fn detect_ytdlp_path() -> Option<&'static Path> {
    DETECTED_YTDLP_PATH
        .get_or_init(|| find_in_path("yt-dlp"))
        .as_deref()
}

fn build_request_json(
    id: u64,
    target: &str,
    strategy: &StreamStrategy,
    js_runtimes: &[&str],
    cookies_path: Option<&Path>,
) -> Value {
    json!({
        "id": id,
        "action": "extract",
        "target": target,
        "format_spec": strategy.format_spec,
        "player_clients": strategy.player_clients.unwrap_or(""),
        "js_runtimes": if strategy.use_js_runtime { js_runtimes } else { &[] },
        "allow_remote_ejs": strategy.allow_remote_ejs,
        "cookies_path": cookies_path.map(|p| p.to_string_lossy().to_string()).unwrap_or_default(),
    })
}

fn parse_worker_response(line: &str, expected_id: u64) -> Option<WorkerExtractOutcome> {
    let val: Value = serde_json::from_str(line.trim()).ok()?;
    let id = val.get("id").and_then(|v| v.as_u64()).unwrap_or(0);
    if id != expected_id {
        return None;
    }
    if val.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
        let data = val.get("data").cloned().unwrap_or(Value::Null);
        if data.is_object() {
            Some(WorkerExtractOutcome::Ok(data))
        } else {
            Some(WorkerExtractOutcome::ExtractionError(
                "Malformed metadata returned by warm yt-dlp worker".to_string(),
            ))
        }
    } else {
        let err = val
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("Unknown warm yt-dlp worker error")
            .to_string();
        if val.get("fatal").and_then(|v| v.as_bool()).unwrap_or(false) {
            Some(WorkerExtractOutcome::WorkerUnavailable(err))
        } else {
            Some(WorkerExtractOutcome::ExtractionError(err))
        }
    }
}

fn parse_ready_handshake(raw: &str) -> Result<String, (bool, String)> {
    let handshake: Value = serde_json::from_str(raw.trim())
        .map_err(|e| (false, format!("Invalid warm worker handshake JSON: {}", e)))?;
    if handshake.get("ready").and_then(|v| v.as_bool()).unwrap_or(false) {
        return Ok(handshake
            .get("version")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown")
            .to_string());
    }
    let msg = handshake
        .get("error")
        .and_then(|v| v.as_str())
        .unwrap_or("Warm worker failed to initialize")
        .to_string();
    let fatal = handshake.get("fatal").and_then(|v| v.as_bool()).unwrap_or(false);
    Err((fatal, msg))
}

async fn spawn_worker() -> Result<WorkerProcess, String> {
    if WORKER_FATALLY_DISABLED.load(Ordering::Relaxed) {
        return Err("Warm yt-dlp worker disabled after fatal init error".to_string());
    }
    let Some(python_bin) = detect_python_bin() else {
        WORKER_FATALLY_DISABLED.store(true, Ordering::Relaxed);
        return Err("No python3/python executable found on PATH".to_string());
    };

    let started = Instant::now();
    let mut cmd = Command::new(python_bin);
    cmd.args(["-u", "-c", YTDLP_WORKER_PY]);
    if let Some(ytdlp_path) = detect_ytdlp_path() {
        cmd.arg(ytdlp_path);
    }
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("Failed to spawn {} warm worker: {}", python_bin, e))?;

    let stdin = child.stdin.take().ok_or("Failed to capture warm worker stdin")?;
    let stdout = child.stdout.take().ok_or("Failed to capture warm worker stdout")?;
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();

    let bytes = tokio::time::timeout(WORKER_INIT_TIMEOUT, reader.read_line(&mut line))
        .await
        .map_err(|_| "Timed out waiting for warm yt-dlp worker startup".to_string())?
        .map_err(|e| format!("Failed reading warm worker handshake: {}", e))?;
    if bytes == 0 {
        return Err("Warm yt-dlp worker exited before ready handshake".to_string());
    }

    let ver = parse_ready_handshake(&line).map_err(|(fatal, msg)| {
        if fatal {
            WORKER_FATALLY_DISABLED.store(true, Ordering::Relaxed);
        }
        msg
    })?;
    info!(
        target: "musicbot::youtube",
        python = python_bin,
        ytdlp_version = %ver,
        init_ms = started.elapsed().as_millis() as u64,
        "[YouTube] Warm yt-dlp worker ready ({}, yt-dlp {}) in {}ms",
        python_bin,
        ver,
        started.elapsed().as_millis()
    );

    Ok(WorkerProcess {
        _child: child,
        stdin,
        stdout: reader,
        next_id: 1,
        busy: false,
    })
}

/// Pre-spawns the warm Python `yt_dlp` worker in the background on startup so the first song
/// avoids the module import overhead. Failures are non-fatal (CLI fallback remains active).
pub async fn warm_up_worker() {
    let mut guard = worker_slot().lock().await;
    if guard.is_some() {
        return;
    }
    match spawn_worker().await {
        Ok(proc) => *guard = Some(proc),
        Err(err) => {
            warn!(
                target: "musicbot::youtube",
                "[YouTube] Warm yt-dlp worker unavailable (will use CLI fallback): {}",
                err
            );
        }
    }
}

async fn send_and_read_response(
    worker: &mut WorkerProcess,
    req_id: u64,
    line_out: &str,
) -> Result<WorkerExtractOutcome, String> {
    worker.busy = true;
    worker
        .stdin
        .write_all(line_out.as_bytes())
        .await
        .map_err(|e| format!("write error: {}", e))?;
    worker
        .stdin
        .flush()
        .await
        .map_err(|e| format!("flush error: {}", e))?;

    let mut resp_line = String::new();
    loop {
        resp_line.clear();
        let n = worker
            .stdout
            .read_line(&mut resp_line)
            .await
            .map_err(|e| format!("read error: {}", e))?;
        if n == 0 {
            return Err("worker exited (EOF)".to_string());
        }
        if let Some(outcome) = parse_worker_response(&resp_line, req_id) {
            worker.busy = false;
            return Ok(outcome);
        }
    }
}

pub async fn extract_metadata_warm(
    target: &str,
    strategy: &StreamStrategy,
    js_runtimes: &[&str],
    cookies_path: Option<&Path>,
) -> WorkerExtractOutcome {
    let mut guard = worker_slot().lock().await;

    // If a previous caller was cancelled mid-await, drop the dirty worker so stdin/stdout
    // can never get out of sync with the next request.
    if guard.as_ref().is_some_and(|w| w.busy) {
        *guard = None;
    }

    let worker = match guard.as_mut() {
        Some(w) => w,
        None => match spawn_worker().await {
            Ok(proc) => guard.insert(proc),
            Err(err) => return WorkerExtractOutcome::WorkerUnavailable(err),
        },
    };

    let req_id = worker.next_id;
    worker.next_id += 1;
    let payload = build_request_json(req_id, target, strategy, js_runtimes, cookies_path);
    let mut line_out = match serde_json::to_string(&payload) {
        Ok(s) => s,
        Err(e) => return WorkerExtractOutcome::WorkerUnavailable(e.to_string()),
    };
    line_out.push('\n');

    match tokio::time::timeout(
        WORKER_REQUEST_TIMEOUT,
        send_and_read_response(worker, req_id, &line_out),
    )
    .await
    {
        Ok(Ok(outcome)) => outcome,
        Ok(Err(err)) => {
            *guard = None;
            WorkerExtractOutcome::WorkerUnavailable(err)
        }
        Err(_) => {
            *guard = None;
            WorkerExtractOutcome::WorkerUnavailable(format!(
                "warm worker timed out after {}s",
                WORKER_REQUEST_TIMEOUT.as_secs()
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::youtube::AUDIO_FORMAT_SPEC;

    #[test]
    fn build_request_omits_js_runtimes_when_strategy_disables_it() {
        let fast = StreamStrategy {
            label: "visionos",
            player_clients: Some("visionos"),
            use_js_runtime: false,
            allow_remote_ejs: false,
            format_spec: AUDIO_FORMAT_SPEC,
        };
        let req = build_request_json(7, "ytsearch1:hello", &fast, &["deno"], None);
        assert_eq!(req["id"], 7);
        assert_eq!(req["player_clients"], "visionos");
        assert_eq!(req["js_runtimes"], json!([]));
        assert_eq!(req["allow_remote_ejs"], false);

        let ejs = StreamStrategy {
            label: "default+ejs",
            player_clients: None,
            use_js_runtime: true,
            allow_remote_ejs: true,
            format_spec: AUDIO_FORMAT_SPEC,
        };
        let req_ejs = build_request_json(8, "https://youtu.be/abc", &ejs, &["deno"], Some(Path::new("data/youtube_cookies.txt")));
        assert_eq!(req_ejs["player_clients"], "");
        assert_eq!(req_ejs["js_runtimes"], json!(["deno"]));
        assert_eq!(req_ejs["allow_remote_ejs"], true);
        assert_eq!(req_ejs["cookies_path"], "data/youtube_cookies.txt");
    }

    #[test]
    fn parses_ok_error_and_ignores_stale_ids() {
        assert!(parse_worker_response(r#"{"id":1,"ok":true,"data":{"title":"old"}}"#, 2).is_none());
        assert!(matches!(
            parse_worker_response(r#"{"id":2,"ok":true,"data":{"title":"song"}}"#, 2),
            Some(WorkerExtractOutcome::Ok(v)) if v["title"] == "song"
        ));
        assert!(matches!(
            parse_worker_response(r#"{"id":3,"ok":false,"error":"Video unavailable"}"#, 3),
            Some(WorkerExtractOutcome::ExtractionError(e)) if e == "Video unavailable"
        ));
        assert!(matches!(
            parse_worker_response(r#"{"id":4,"ok":false,"fatal":true,"error":"no module"}"#, 4),
            Some(WorkerExtractOutcome::WorkerUnavailable(e)) if e == "no module"
        ));
        assert_eq!(
            parse_ready_handshake(r#"{"id":0,"ready":true,"version":"2026.12.12"}"#),
            Ok("2026.12.12".to_string())
        );
        assert_eq!(
            parse_ready_handshake(r#"{"id":0,"ok":false,"fatal":true,"error":"missing"}"#),
            Err((true, "missing".to_string()))
        );
    }
}
