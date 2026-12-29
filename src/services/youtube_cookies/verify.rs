use tracing::{info, warn};

use crate::services::youtube::{
    build_ytdlp_dump_json_command, resolve_youtube_cookies_path, StreamStrategy, AUDIO_FORMAT_SPEC,
};

use super::{
    inspect_cookies_status, record_cookie_auth_failure, record_cookie_auth_success,
    CookieVerifyResult,
};

const LIVE_VERIFY_PROBE_URL: &str = "https://www.youtube.com/watch?v=jNQXAC9IVRw";

const VERIFY_STRATEGY: StreamStrategy = StreamStrategy {
    label: "verify+ejs",
    player_clients: None,
    use_js_runtime: true,
    allow_remote_ejs: true,
    format_spec: AUDIO_FORMAT_SPEC,
};

pub async fn verify_cookies_live() -> CookieVerifyResult {
    let Some(path) = resolve_youtube_cookies_path() else {
        return CookieVerifyResult {
            verified: false,
            message: "No YouTube cookies file is currently configured.".to_string(),
            status: inspect_cookies_status(),
        };
    };

    let mut cmd =
        build_ytdlp_dump_json_command(LIVE_VERIFY_PROBE_URL, &VERIFY_STRATEGY, Some(&path));

    let output = match tokio::time::timeout(std::time::Duration::from_secs(20), cmd.output()).await
    {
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
