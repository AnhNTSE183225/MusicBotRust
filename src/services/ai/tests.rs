use reqwest::{Client, StatusCode};
use serde_json::json;

use crate::db;

use super::gemini::{
    build_model_candidate_chain, extract_model_hint_from_404, is_key_auth_failure,
    is_model_failover_status, select_best_gemini_model,
};
use super::{generate_search_queries, verify_gemini_api_key};

#[test]
fn extracts_replacement_hint_from_404_error() {
    let body = r#"{ "error": { "code": 404, "message": "This model models/gemini-2.5-flash is no longer available to new users. Please update your code to use models/gemini-3.8-flash for the latest features and improvements." } }"#;
    let hint = extract_model_hint_from_404(body, "gemini-2.5-flash");
    assert_eq!(hint.as_deref(), Some("gemini-3.8-flash"));
}

#[test]
fn selects_newest_stable_flash_model_from_list() {
    let payload = json!({
        "models": [
            {
                "name": "models/gemini-2.5-flash",
                "supportedGenerationMethods": ["generateContent"]
            },
            {
                "name": "models/gemini-3.8-flash-lite",
                "supportedGenerationMethods": ["generateContent"]
            },
            {
                "name": "models/gemini-3.8-flash",
                "supportedGenerationMethods": ["generateContent"]
            },
            {
                "name": "models/gemini-4.0-flash-preview",
                "supportedGenerationMethods": ["generateContent"]
            },
            {
                "name": "models/gemini-4.0-flash-tts",
                "supportedGenerationMethods": ["generateContent"]
            },
            {
                "name": "models/embedding-001",
                "supportedGenerationMethods": ["embedContent"]
            }
        ]
    });

    let best = select_best_gemini_model(&payload, Some("gemini-2.5-flash"), None);
    assert_eq!(best.as_deref(), Some("gemini-3.8-flash"));

    let next = select_best_gemini_model(&payload, Some("gemini-3.8-flash"), None);
    assert_eq!(next.as_deref(), Some("gemini-3.8-flash-lite"));
}

#[test]
fn classifies_503_as_failover_not_invalid_key() {
    assert!(is_model_failover_status(StatusCode::SERVICE_UNAVAILABLE));
    assert!(is_model_failover_status(StatusCode::NOT_FOUND));
    assert!(!is_model_failover_status(StatusCode::TOO_MANY_REQUESTS));
    assert!(!is_key_auth_failure(StatusCode::SERVICE_UNAVAILABLE));
    assert!(is_key_auth_failure(StatusCode::BAD_REQUEST));
    assert!(is_key_auth_failure(StatusCode::UNAUTHORIZED));
    assert!(is_key_auth_failure(StatusCode::FORBIDDEN));
}

#[test]
fn builds_deduplicated_model_candidate_chain() {
    let chain = build_model_candidate_chain("gemini-3.8-flash");
    assert_eq!(chain[0], "gemini-3.8-flash");
    assert!(chain.contains(&"gemini-3.5-flash-lite".to_string()));

    let dedup = build_model_candidate_chain("gemini-3.5-flash-lite");
    assert_eq!(dedup[0], "gemini-3.5-flash-lite");
    assert_eq!(
        dedup
            .iter()
            .filter(|m| m.as_str() == "gemini-3.5-flash-lite")
            .count(),
        1
    );
}

#[tokio::test]
#[ignore = "Live network test using data/gemini_keys.txt"]
async fn live_verifies_key_and_generates_song_queries_from_keys_file() {
    let raw = std::fs::read_to_string("data/gemini_keys.txt")
        .expect("data/gemini_keys.txt must exist for live test");
    let key = raw
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with('#'))
        .expect("at least one key in data/gemini_keys.txt");

    let client = Client::new();
    let probe = verify_gemini_api_key(&client, key).await;
    println!(
        "VERIFIED GEMINI KEY: status={} message={}",
        probe.status, probe.message
    );
    assert_eq!(
        probe.status, "healthy",
        "expected healthy key verification, got: {}",
        probe.message
    );

    let pool = db::init_db("sqlite::memory:").await.expect("in-memory db");
    db::add_gemini_key(
        &pool,
        db::NewGeminiKey {
            api_key: key,
            user_id: "test-user",
            username: "tester",
            avatar: None,
            status: &probe.status,
            status_msg: &probe.message,
            cooldown_secs: probe.retry_delay,
            is_active: true,
        },
    )
    .await
    .expect("insert key");

    let queries = generate_search_queries(&client, &pool, "chill late night lofi", 5)
        .await
        .expect("generate_search_queries");
    println!("VERIFIED AI SUGGESTIONS ({}): {:?}", queries.len(), queries);
    assert!(
        queries.len() >= 3,
        "expected multiple AI song suggestions, got {:?}",
        queries
    );
}
