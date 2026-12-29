use super::metadata::song_from_metadata_json;
use super::strategies::METADATA_STRATEGIES;
use super::*;

#[test]
fn unavailable_reason_formats_known_errors_cleanly() {
    assert_eq!(
        format_unavailable_reason("ERROR: [youtube] xyz: Video unavailable"),
        "Video is unavailable or has been removed from YouTube."
    );
    assert_eq!(
        format_unavailable_reason("ERROR: Private video. Sign in if you've been granted access"),
        "Video is private and unavailable."
    );
    assert_eq!(
        format_unavailable_reason("ERROR: unable to download video data: HTTP Error 403: Forbidden"),
        "Video stream is blocked or rate-limited by YouTube (HTTP 403/429)."
    );
    assert_eq!(
        format_unavailable_reason("ERROR: [youtube] IrpAOQT-JqA: Sign in to confirm you\u{2019}re not a bot."),
        "YouTube rate-limited or bot-checked this server (HTTP 429). Configure data/youtube_cookies.txt or retry shortly."
    );
}

#[test]
fn resolve_metadata_target_uses_single_pass_ytsearch1_for_text() {
    assert_eq!(
        resolve_metadata_target("love me like you little mix"),
        "ytsearch1:love me like you little mix"
    );
    assert_eq!(
        resolve_metadata_target("https://www.youtube.com/watch?v=1WpoKRnoPRU"),
        "https://www.youtube.com/watch?v=1WpoKRnoPRU"
    );
}

#[test]
fn strategies_try_visionos_first_without_js_runtime() {
    assert_eq!(METADATA_STRATEGIES[0].label, "visionos");
    assert!(!METADATA_STRATEGIES[0].use_js_runtime);
    assert_eq!(METADATA_STRATEGIES[0].player_clients, Some("visionos"));
    assert!(METADATA_STRATEGIES.iter().any(|s| s.label == "default+ejs" && s.use_js_runtime));

    assert_eq!(PIPE_STREAM_STRATEGIES[0].label, "visionos");
    assert!(!PIPE_STREAM_STRATEGIES[0].use_js_runtime);
    assert!(PIPE_STREAM_STRATEGIES.iter().any(|s| s.label == "default+ejs" && s.use_js_runtime));
}

#[test]
fn song_from_metadata_json_falls_back_past_null_or_blank_artist() {
    let null_artist = serde_json::json!({
        "title": "Love Me Like You",
        "artist": null,
        "uploader": "Little Mix",
        "channel": "Little Mix Channel"
    });
    let song1 = song_from_metadata_json(&null_artist, "https://youtu.be/1", None, None, None);
    assert_eq!(song1.artist.as_deref(), Some("Little Mix"));

    let blank_artist = serde_json::json!({
        "title": "Love Me Like You",
        "artist": "   ",
        "uploader": null,
        "channel": "Little Mix Channel"
    });
    let song2 = song_from_metadata_json(&blank_artist, "https://youtu.be/1", None, None, None);
    assert_eq!(song2.artist.as_deref(), Some("Little Mix Channel"));
}
