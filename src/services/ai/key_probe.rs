use reqwest::Client;
use serde_json::json;

use super::gemini::{
    is_key_auth_failure, post_generate_content_with_fallback, GEMINI_LIST_TIMEOUT,
};

pub struct KeyVerificationResult {
    pub status: String, // "healthy" | "quota_exceeded" | "invalid" | "error"
    pub message: String,
    pub retry_delay: f64,
}

async fn verify_key_via_model_registry(client: &Client, api_key: &str) -> KeyVerificationResult {
    let list_url = format!(
        "https://generativelanguage.googleapis.com/v1beta/models?key={}",
        api_key
    );
    match client.get(&list_url).timeout(GEMINI_LIST_TIMEOUT).send().await {
        Ok(resp) if resp.status().is_success() => KeyVerificationResult {
            status: "healthy".to_string(),
            message: "Key authenticated (models temporarily busy; verified via Gemini registry)"
                .to_string(),
            retry_delay: 0.0,
        },
        Ok(resp) if is_key_auth_failure(resp.status()) => {
            let status = resp.status();
            let err_text = resp.text().await.unwrap_or_default();
            KeyVerificationResult {
                status: "invalid".to_string(),
                message: format!("Invalid key (HTTP {}): {}", status, err_text),
                retry_delay: 0.0,
            }
        }
        Ok(resp) => KeyVerificationResult {
            status: "error".to_string(),
            message: format!("Gemini API temporarily unavailable (HTTP {})", resp.status()),
            retry_delay: 0.0,
        },
        Err(e) => KeyVerificationResult {
            status: "error".to_string(),
            message: format!("Connection error: {}", e),
            retry_delay: 0.0,
        },
    }
}

pub async fn verify_gemini_api_key(client: &Client, api_key: &str) -> KeyVerificationResult {
    let body = json!({
        "contents": [{
            "parts": [{ "text": "Reply with OK" }]
        }],
        "generationConfig": {
            "maxOutputTokens": 16
        }
    });

    let (status, err_text, model_used) =
        match post_generate_content_with_fallback(client, api_key, &body).await {
            Ok(r) => r,
            Err(_) => return verify_key_via_model_registry(client, api_key).await,
        };

    if status.is_success() {
        KeyVerificationResult {
            status: "healthy".to_string(),
            message: format!("Key is valid and active (model: {})", model_used),
            retry_delay: 0.0,
        }
    } else if status.as_u16() == 429 {
        KeyVerificationResult {
            status: "quota_exceeded".to_string(),
            message: "Quota exceeded for this key".to_string(),
            retry_delay: 3600.0,
        }
    } else if is_key_auth_failure(status) {
        KeyVerificationResult {
            status: "invalid".to_string(),
            message: format!("Invalid key (HTTP {}): {}", status, err_text),
            retry_delay: 0.0,
        }
    } else {
        verify_key_via_model_registry(client, api_key).await
    }
}
