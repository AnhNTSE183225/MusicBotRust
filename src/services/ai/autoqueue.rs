use std::collections::HashSet;
use std::sync::Arc;
use std::time::Instant;
use reqwest::{Client, StatusCode};
use serde_json::json;
use sqlx::SqlitePool;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tracing::{info, warn};

use crate::db;
use crate::models::Song;
use crate::services::youtube::search_song_preview;

use super::gemini::post_generate_content_with_fallback;

const MAX_PARALLEL_SEARCHES: usize = 5;

fn build_dj_prompt_body(prompt: &str, count: usize) -> serde_json::Value {
    let system_instruction = "You are a music DJ assistant. Generate a diverse list of distinct, real, high-quality songs matching the user's prompt or vibe. Return ONLY a raw JSON array of strings, where each string is in format 'Artist - Song Title'. Do not include markdown codeblocks or explanation.";
    json!({
        "contents": [
            {
                "parts": [
                    { "text": format!("{}\nUser prompt: {}\nNumber of songs needed: {}", system_instruction, prompt, count) }
                ]
            }
        ],
        "generationConfig": {
            "responseMimeType": "application/json"
        }
    })
}

fn parse_queries_from_gemini_response(
    resp_text: &str,
) -> Result<Option<Vec<String>>, serde_json::Error> {
    let val: serde_json::Value = serde_json::from_str(resp_text)?;
    let Some(text) = val
        .get("candidates")
        .and_then(|c| c.get(0))
        .and_then(|c| c.get("content"))
        .and_then(|c| c.get("parts"))
        .and_then(|p| p.get(0))
        .and_then(|p| p.get("text"))
        .and_then(|t| t.as_str())
    else {
        return Ok(None);
    };

    let clean = text
        .trim()
        .trim_start_matches("```json")
        .trim_start_matches("```")
        .trim_end_matches("```")
        .trim();

    let queries = serde_json::from_str::<Vec<String>>(clean)
        .ok()
        .filter(|q| !q.is_empty());
    Ok(queries)
}

async fn handle_gemini_error_status(
    pool: &SqlitePool,
    api_key: &str,
    status: StatusCode,
    model_used: &str,
    resp_text: &str,
) {
    if status.as_u16() == 429 {
        warn!("[AI] Key {} hit quota 429, marking on cooldown", db::mask_key(api_key));
        db::mark_gemini_key_cooldown(pool, api_key, 3600.0 * 2.0, "Quota exceeded 429").await;
        return;
    }

    warn!(
        target: "musicbot::ai",
        model = %model_used,
        "[AI] Key {} error {}: {}",
        db::mask_key(api_key),
        status,
        resp_text
    );
    if status.as_u16() == 400 || status.as_u16() == 403 {
        db::mark_gemini_key_cooldown(pool, api_key, 3600.0 * 24.0, "Auth error 400/403").await;
    }
}

async fn try_generate_queries_once(
    client: &Client,
    pool: &SqlitePool,
    api_key: &str,
    contents: &serde_json::Value,
    attempt: usize,
) -> Result<Option<Vec<String>>, Box<dyn std::error::Error + Send + Sync>> {
    let started = Instant::now();
    let (status, resp_text, model_used) =
        match post_generate_content_with_fallback(client, api_key, contents).await {
            Ok(r) => r,
            Err(e) => {
                warn!(
                    target: "musicbot::ai",
                    duration_ms = started.elapsed().as_millis() as u64,
                    attempt = attempt,
                    "[AI] Request failed with key {}: {}",
                    db::mask_key(api_key),
                    e
                );
                return Ok(None);
            }
        };

    let duration_ms = started.elapsed().as_millis() as u64;
    if !status.is_success() {
        handle_gemini_error_status(pool, api_key, status, &model_used, &resp_text).await;
        return Ok(None);
    }

    info!(
        target: "musicbot::ai",
        duration_ms = duration_ms,
        attempt = attempt,
        model = %model_used,
        "[AI] Gemini query generation succeeded in {}ms ({})",
        duration_ms,
        model_used
    );
    db::mark_gemini_key_used(pool, api_key).await;
    Ok(parse_queries_from_gemini_response(&resp_text)?)
}

pub async fn generate_search_queries(
    client: &Client,
    pool: &SqlitePool,
    prompt: &str,
    count: usize,
) -> Result<Vec<String>, Box<dyn std::error::Error + Send + Sync>> {
    let contents = build_dj_prompt_body(prompt, count);

    for attempt in 1..=3 {
        let Some(api_key) = db::pick_healthy_gemini_key(pool).await else {
            warn!("[AI] No healthy Gemini API keys in pool, using fallback search queries");
            return Ok(vec![prompt.to_string()]);
        };

        if let Some(queries) =
            try_generate_queries_once(client, pool, &api_key, &contents, attempt).await?
        {
            return Ok(queries);
        }
    }

    Ok(vec![prompt.to_string()])
}

fn collect_unique_songs(
    results: Vec<(usize, Option<Song>)>,
    max_count: usize,
    recent_titles: &HashSet<String>,
) -> Vec<Song> {
    let mut ordered = results;
    ordered.sort_by_key(|(idx, _)| *idx);

    let mut songs = Vec::with_capacity(max_count);
    let mut seen_titles = recent_titles.clone();
    for (_, maybe_song) in ordered {
        if songs.len() >= max_count {
            break;
        }
        if let Some(song) = maybe_song {
            let norm = song.title.to_lowercase().trim().to_string();
            if seen_titles.insert(norm) {
                songs.push(song);
            }
        }
    }
    songs
}

pub async fn search_songs(
    queries: &[String],
    max_count: usize,
    recent_titles: &HashSet<String>,
) -> Vec<Song> {
    let started = Instant::now();
    if queries.is_empty() || max_count == 0 {
        return Vec::new();
    }

    let candidate_limit = (max_count + 2).min(queries.len());
    let semaphore = Arc::new(Semaphore::new(MAX_PARALLEL_SEARCHES));
    let mut join_set = JoinSet::new();

    for (idx, query) in queries.iter().take(candidate_limit).enumerate() {
        let q = query.clone();
        let sem = semaphore.clone();
        join_set.spawn(async move {
            let _permit = sem.acquire_owned().await.ok()?;
            let song = search_song_preview(&q, Some("AI Assistant".to_string()))
                .await
                .ok();
            Some((idx, song))
        });
    }

    let mut results = Vec::with_capacity(candidate_limit);
    while let Some(joined) = join_set.join_next().await {
        if let Ok(Some(item)) = joined {
            results.push(item);
        }
    }

    let songs = collect_unique_songs(results, max_count, recent_titles);
    let duration_ms = started.elapsed().as_millis() as u64;
    info!(
        target: "musicbot::ai",
        duration_ms = duration_ms,
        candidates_queried = candidate_limit,
        resolved = songs.len(),
        "[AI] Searched and resolved {} candidate songs in {}ms (parallel preview)",
        songs.len(),
        duration_ms
    );
    songs
}
