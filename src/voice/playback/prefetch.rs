use std::collections::HashSet;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;
use tracing::{info, warn};

use crate::models::{Song, SongStatus};
use crate::voice::manager::VoiceManager;
use crate::voice::state::GuildMusicState;

static IN_FLIGHT_PREFETCHES: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

fn in_flight_prefetches() -> &'static Mutex<HashSet<String>> {
    IN_FLIGHT_PREFETCHES.get_or_init(|| Mutex::new(HashSet::new()))
}

struct PrefetchGuard(String);

impl PrefetchGuard {
    fn try_acquire(key: String) -> Option<Self> {
        let mut set = in_flight_prefetches().lock().ok()?;
        if set.insert(key.clone()) {
            Some(Self(key))
        } else {
            None
        }
    }
}

impl Drop for PrefetchGuard {
    fn drop(&mut self) {
        if let Ok(mut set) = in_flight_prefetches().lock() {
            set.remove(&self.0);
        }
    }
}

struct PrefetchCandidate {
    queue_id: Option<String>,
    url: String,
    title: String,
}

fn select_prefetch_candidate(state: &GuildMusicState) -> Option<PrefetchCandidate> {
    let next_idx = state.queue_index + 1;
    let target = if next_idx >= 0 && (next_idx as usize) < state.queue.len() {
        state.queue.get(next_idx as usize)
    } else if state.loop_enabled {
        state.queue.first()
    } else {
        None
    };

    target
        .filter(|s| {
            s.status == SongStatus::Ready
                && s.stream_url.is_none()
                && s.error.is_none()
                && !s.url.is_empty()
        })
        .map(|s| PrefetchCandidate {
            queue_id: s.queue_id.clone(),
            url: s.url.clone(),
            title: s.title.clone(),
        })
}

fn matches_prefetch_target(song: &Song, queue_id: &Option<String>, url: &str) -> bool {
    match queue_id {
        Some(qid) => song.queue_id.as_ref() == Some(qid),
        None => song.url == url,
    }
}

impl VoiceManager {
    /// Prefetches the upcoming queued track's direct stream URL in the background while the
    /// current song plays, so skips and auto-advance hit direct ffmpeg (~350ms).
    pub async fn prefetch_next_track(self: &Arc<Self>, guild_id: u64) {
        let candidate = {
            let state_arc = self.get_or_create_state(guild_id).await;
            let state = state_arc.read().await;
            select_prefetch_candidate(&state)
        };

        let Some(candidate) = candidate else {
            return;
        };
        let key = format!(
            "{}:{}",
            guild_id,
            candidate.queue_id.as_deref().unwrap_or(&candidate.url)
        );
        let Some(guard) = PrefetchGuard::try_acquire(key) else {
            return;
        };

        let mgr = self.clone();
        tokio::spawn(async move {
            let _guard = guard;
            let started = Instant::now();
            match crate::services::youtube::fetch_stream_url_for_url(&candidate.url).await {
                Ok((stream_url, user_agent)) => {
                    let state_arc = mgr.get_or_create_state(guild_id).await;
                    let mut state = state_arc.write().await;
                    if let Some(entry) = state
                        .queue
                        .iter_mut()
                        .find(|s| matches_prefetch_target(s, &candidate.queue_id, &candidate.url))
                    {
                        entry.stream_url = Some(stream_url);
                        entry.stream_user_agent = user_agent;
                    }
                    info!(
                        target: "musicbot::voice",
                        guild_id = guild_id,
                        duration_ms = started.elapsed().as_millis() as u64,
                        track = %candidate.title,
                        "[Voice] Prefetched stream URL for '{}' in {}ms",
                        candidate.title,
                        started.elapsed().as_millis()
                    );
                }
                Err(e) => {
                    warn!(
                        target: "musicbot::voice",
                        guild_id = guild_id,
                        duration_ms = started.elapsed().as_millis() as u64,
                        track = %candidate.title,
                        "[Voice] Prefetch failed for '{}' (will fall back on play): {}",
                        candidate.title,
                        e
                    );
                }
            }
        });
    }

    pub async fn check_autoqueue(self: &Arc<Self>, guild_id: u64) {
        let (auto_enabled, prompt, threshold, count, songs_left) = {
            let state_arc = self.get_or_create_state(guild_id).await;
            let state = state_arc.read().await;
            let left = if state.queue_index >= 0 && (state.queue_index as usize) < state.queue.len()
            {
                state.queue.len() - 1 - (state.queue_index as usize)
            } else {
                state.queue.len()
            };
            (state.ai_auto_enabled, state.ai_prompt.clone(), 2usize, 5usize, left)
        };

        if !auto_enabled || prompt.is_empty() || songs_left >= threshold {
            return;
        }

        info!(
            "[AI AutoQueue] Songs left ({}) < threshold ({}). Auto-filling for guild {}",
            songs_left, threshold, guild_id
        );

        let mgr = self.clone();
        tokio::spawn(async move {
            let pool = mgr.db_pool.clone();
            let client = mgr.http_client.clone();
            if let Ok(queries) =
                crate::services::ai::generate_search_queries(&client, &pool, &prompt, count * 2)
                    .await
            {
                let songs =
                    crate::services::ai::search_songs(&queries, count, &HashSet::new()).await;
                if !songs.is_empty() {
                    let state_arc = mgr.get_or_create_state(guild_id).await;
                    let mut state = state_arc.write().await;
                    for mut song in songs {
                        song.requester_name = Some("AI Auto-Queue".to_string());
                        song.requester_handle = Some("AI Auto-Queue".to_string());
                        song.requester_avatar = Some("/logo_icon.svg".to_string());
                        state.queue.push(song);
                    }
                    drop(state);
                    mgr.notify_state_changed(guild_id);
                }
            }
        });
    }
}
