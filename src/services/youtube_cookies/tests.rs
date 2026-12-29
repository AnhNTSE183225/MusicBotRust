use super::format::{
    classify_cookie_health, normalize_netscape_cookies, parse_netscape_cookies_summary,
};
use super::CookieHealthState;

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
