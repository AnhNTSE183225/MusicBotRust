use std::collections::HashSet;
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use regex::Regex;
use reqwest::{Client, StatusCode};
use tokio::sync::RwLock;
use tracing::warn;

pub const DEFAULT_GEMINI_MODEL: &str = "gemini-3.5-flash-lite";
const FALLBACK_GEMINI_MODELS: &[&str] = &[
    "gemini-3.5-flash-lite",
    "gemini-3.1-flash-lite",
    "gemini-flash-lite-latest",
    "gemini-3.5-flash",
];
const MODEL_OVERRIDE_TTL: Duration = Duration::from_secs(6 * 3600);
const GEMINI_GENERATE_TIMEOUT: Duration = Duration::from_secs(15);
pub(super) const GEMINI_LIST_TIMEOUT: Duration = Duration::from_secs(10);

static CONFIGURED_MODEL: OnceLock<String> = OnceLock::new();
static RESOLVED_MODEL_CACHE: OnceLock<RwLock<Option<(String, Instant)>>> = OnceLock::new();

/// Registers the baseline Gemini model from configuration (called at startup).
pub fn configure_default_model(model: &str) {
    let normalized = normalize_model_name(model);
    if !normalized.is_empty() {
        let _ = CONFIGURED_MODEL.set(normalized);
    }
}

pub(super) fn normalize_model_name(raw: &str) -> String {
    raw.trim().trim_start_matches("models/").trim().to_string()
}

fn model_cache() -> &'static RwLock<Option<(String, Instant)>> {
    RESOLVED_MODEL_CACHE.get_or_init(|| RwLock::new(None))
}

async fn get_active_model() -> String {
    {
        let guard = model_cache().read().await;
        if let Some((model, resolved_at)) = &*guard {
            if resolved_at.elapsed() < MODEL_OVERRIDE_TTL {
                return model.clone();
            }
        }
    }
    CONFIGURED_MODEL
        .get()
        .cloned()
        .unwrap_or_else(|| DEFAULT_GEMINI_MODEL.to_string())
}

async fn cache_resolved_model(model: &str) {
    let normalized = normalize_model_name(model);
    if normalized.is_empty() {
        return;
    }
    let mut guard = model_cache().write().await;
    *guard = Some((normalized, Instant::now()));
}

/// Extracts a replacement model name (e.g. `gemini-3.8-flash`) if Google includes one in a 404 message.
pub fn extract_model_hint_from_404(err_body: &str, failed_model: &str) -> Option<String> {
    let re = Regex::new(r"models/(gemini-[a-zA-Z0-9.\-]+)").ok()?;
    let failed_norm = normalize_model_name(failed_model);
    for caps in re.captures_iter(err_body) {
        if let Some(m) = caps.get(1) {
            let candidate = normalize_model_name(m.as_str());
            if !candidate.is_empty() && candidate != failed_norm {
                return Some(candidate);
            }
        }
    }
    None
}

fn parse_gemini_version(model_name: &str) -> (u32, u32) {
    let Ok(re) = Regex::new(r"gemini-(\d+)(?:\.(\d+))?") else {
        return (0, 0);
    };
    let Some(caps) = re.captures(model_name) else {
        return (0, 0);
    };
    let major = caps.get(1).and_then(|m| m.as_str().parse::<u32>().ok()).unwrap_or(0);
    let minor = caps.get(2).and_then(|m| m.as_str().parse::<u32>().ok()).unwrap_or(0);
    (major, minor)
}

fn is_excluded_gemini_model(lower: &str) -> bool {
    const EXCLUDED: &[&str] = &[
        "embedding",
        "imagen",
        "veo",
        "tts",
        "audio",
        "robotics",
        "computer-use",
        "image",
    ];
    EXCLUDED.iter().any(|token| lower.contains(token))
}

fn gemini_model_tier(lower: &str) -> u8 {
    if lower.contains("-flash-lite") {
        2
    } else if lower.contains("-flash") {
        3
    } else if lower.contains("-pro") {
        1
    } else {
        0
    }
}

fn score_gemini_candidate(name: &str) -> Option<(u8, u32, u32, u8, u8)> {
    let lower = name.to_lowercase();
    if !lower.starts_with("gemini-") || is_excluded_gemini_model(&lower) {
        return None;
    }

    let tier = gemini_model_tier(&lower);
    if tier == 0 {
        return None;
    }

    let (major, minor) = parse_gemini_version(&lower);
    let stability = u8::from(!(lower.contains("-exp") || lower.contains("-preview")));
    let clean_alias = u8::from(
        ["-flash", "-flash-lite", "-pro"]
            .iter()
            .any(|suffix| lower.ends_with(suffix)),
    );

    Some((stability, major, minor, tier, clean_alias))
}

/// Picks the best live text generation Gemini model from Google's `/v1beta/models` list payload.
pub fn select_best_gemini_model(
    models_json: &serde_json::Value,
    failed_model: Option<&str>,
    preferred_hint: Option<&str>,
) -> Option<String> {
    let failed_norm = failed_model.map(normalize_model_name).unwrap_or_default();
    let hint_norm = preferred_hint.map(normalize_model_name).filter(|s| !s.is_empty());

    let mut available_names = Vec::new();
    if let Some(models) = models_json.get("models").and_then(|m| m.as_array()) {
        for entry in models {
            let supports_generate = entry
                .get("supportedGenerationMethods")
                .and_then(|m| m.as_array())
                .map(|arr| arr.iter().any(|v| v.as_str() == Some("generateContent")))
                .unwrap_or(false);
            if !supports_generate {
                continue;
            }
            if let Some(raw_name) = entry.get("name").and_then(|n| n.as_str()) {
                let name = normalize_model_name(raw_name);
                if !name.is_empty() && name != failed_norm {
                    available_names.push(name);
                }
            }
        }
    }

    if let Some(hint) = &hint_norm {
        if available_names.iter().any(|n| n == hint) {
            return Some(hint.clone());
        }
    }

    let best_ranked = available_names
        .iter()
        .filter_map(|n| score_gemini_candidate(n).map(|score| (score, n)))
        .max_by(|a, b| a.0.cmp(&b.0))
        .map(|(_, n)| n.clone());

    best_ranked.or_else(|| hint_norm.filter(|h| h != &failed_norm))
}

async fn discover_replacement_model(
    client: &Client,
    api_key: &str,
    failed_model: &str,
    err_body: &str,
) -> Option<String> {
    let hint = extract_model_hint_from_404(err_body, failed_model);
    let list_url = format!(
        "https://generativelanguage.googleapis.com/v1beta/models?key={}",
        api_key
    );

    if let Ok(resp) = client.get(&list_url).timeout(GEMINI_LIST_TIMEOUT).send().await {
        if resp.status().is_success() {
            if let Ok(json_val) = resp.json::<serde_json::Value>().await {
                if let Some(selected) =
                    select_best_gemini_model(&json_val, Some(failed_model), hint.as_deref())
                {
                    return Some(selected);
                }
            }
        }
    }

    hint
}

pub(super) fn is_model_failover_status(status: StatusCode) -> bool {
    matches!(status.as_u16(), 404 | 500 | 502 | 503 | 504)
}

pub(super) fn is_key_auth_failure(status: StatusCode) -> bool {
    matches!(status.as_u16(), 400 | 401 | 403)
}

pub(super) fn build_model_candidate_chain(primary: &str) -> Vec<String> {
    let mut chain = Vec::with_capacity(FALLBACK_GEMINI_MODELS.len() + 1);
    let primary_norm = normalize_model_name(primary);
    if !primary_norm.is_empty() {
        chain.push(primary_norm);
    }
    for &fallback in FALLBACK_GEMINI_MODELS {
        if !chain.iter().any(|m| m == fallback) {
            chain.push(fallback.to_string());
        }
    }
    chain
}

async fn post_generate_content(
    client: &Client,
    api_key: &str,
    model: &str,
    body: &serde_json::Value,
) -> Result<(StatusCode, String), reqwest::Error> {
    let url = format!(
        "https://generativelanguage.googleapis.com/v1beta/models/{}:generateContent?key={}",
        model, api_key
    );
    let res = client
        .post(&url)
        .timeout(GEMINI_GENERATE_TIMEOUT)
        .json(body)
        .send()
        .await?;
    let status = res.status();
    let text = res.text().await.unwrap_or_default();
    Ok((status, text))
}

async fn maybe_append_404_replacement(
    client: &Client,
    api_key: &str,
    model: &str,
    status: StatusCode,
    err_body: &str,
    candidates: &mut Vec<String>,
) {
    if status != StatusCode::NOT_FOUND {
        return;
    }
    if let Some(discovered) = discover_replacement_model(client, api_key, model, err_body).await {
        if !candidates.iter().any(|c| c == &discovered) {
            candidates.push(discovered);
        }
    }
}

/// Calls Gemini `generateContent` using the active model, failing over across stable
/// fallback models (and `/v1beta/models` discovery on 404) whenever a model returns
/// 404, 5xx high-demand overload, or times out.
pub(super) async fn post_generate_content_with_fallback(
    client: &Client,
    api_key: &str,
    body: &serde_json::Value,
) -> Result<(StatusCode, String, String), reqwest::Error> {
    let primary = get_active_model().await;
    let mut candidates = build_model_candidate_chain(&primary);
    let mut tried = HashSet::new();
    let mut last_result: Option<(StatusCode, String, String)> = None;
    let mut last_err: Option<reqwest::Error> = None;

    let mut idx = 0;
    while idx < candidates.len() {
        let model = candidates[idx].clone();
        idx += 1;
        if !tried.insert(model.clone()) {
            continue;
        }

        match post_generate_content(client, api_key, &model, body).await {
            Ok((status, text)) if status.is_success() => {
                if model != primary {
                    cache_resolved_model(&model).await;
                }
                return Ok((status, text, model));
            }
            Ok((status, text)) if !is_model_failover_status(status) => {
                return Ok((status, text, model));
            }
            Ok((status, text)) => {
                warn!(
                    target: "musicbot::ai",
                    model = %model,
                    status = %status,
                    "[AI] Gemini model '{}' returned {}; trying next fallback model",
                    model,
                    status
                );
                maybe_append_404_replacement(client, api_key, &model, status, &text, &mut candidates)
                    .await;
                last_result = Some((status, text, model));
            }
            Err(err) => {
                warn!(
                    target: "musicbot::ai",
                    model = %model,
                    "[AI] Gemini model '{}' request failed/timed out ({}); trying next fallback model",
                    model,
                    err
                );
                last_err = Some(err);
            }
        }
    }

    if let Some(res) = last_result {
        return Ok(res);
    }
    if let Some(err) = last_err {
        return Err(err);
    }
    Ok((StatusCode::SERVICE_UNAVAILABLE, String::new(), primary))
}
