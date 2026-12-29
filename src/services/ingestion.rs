mod scheduler;
#[cfg(test)]
mod tests;

use std::collections::HashSet;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use async_trait::async_trait;
use tokio::sync::{watch, Notify, Semaphore};
use tracing::{error, info, warn};

use crate::config::IngestionConfig;
use crate::models::{Song, SongStatus};
use crate::services::youtube::{extract_song_metadata, is_rate_limit_or_bot_check};

use scheduler::{QueuedEntry, SchedulerState};

#[derive(Debug, Clone)]
pub struct IngestionJob {
    pub queue_id: String,
    pub guild_id: u64,
    pub raw_query: String,
    pub requester_id: String,
    pub requester_name: String,
    pub requester_avatar: Option<String>,
    pub submitted_at: Instant,
}

#[derive(Debug, thiserror::Error)]
pub enum IngestionEnqueueError {
    #[error("This server already has {limit} songs processing or waiting. Please wait a moment.")]
    GuildQueueFull { limit: usize },
    #[error("You already have {limit} songs processing or waiting. Please wait a moment.")]
    UserQueueFull { limit: usize },
}

#[async_trait]
pub trait TrackMetadataExtractor: Send + Sync + 'static {
    async fn extract(&self, job: &IngestionJob) -> Result<Song, String>;
}

#[async_trait]
pub trait IngestionSink: Send + Sync + 'static {
    async fn on_job_started(&self, guild_id: u64, queue_id: &str);
    async fn on_job_finished(&self, guild_id: u64, queue_id: &str, result: Result<Song, String>);
}

pub struct YtDlpMetadataExtractor;

#[async_trait]
impl TrackMetadataExtractor for YtDlpMetadataExtractor {
    async fn extract(&self, job: &IngestionJob) -> Result<Song, String> {
        extract_song_metadata(
            &job.raw_query,
            Some(job.requester_id.clone()),
            Some(job.requester_name.clone()),
            job.requester_avatar.clone(),
        )
        .await
        .map_err(|e| e.to_string())
    }
}

pub struct IngestionQueueService<E = YtDlpMetadataExtractor, S = crate::voice::playback::VoiceManagerSink> {
    config: IngestionConfig,
    extractor: Arc<E>,
    sink: Arc<S>,
    state: Mutex<SchedulerState>,
    notify: Notify,
    semaphore: Arc<Semaphore>,
}

impl<E, S> IngestionQueueService<E, S>
where
    E: TrackMetadataExtractor,
    S: IngestionSink,
{
    pub fn new(config: IngestionConfig, extractor: Arc<E>, sink: Arc<S>) -> Self {
        let permits = config.max_concurrent_jobs.max(1);
        Self {
            config,
            extractor,
            sink,
            state: Mutex::new(SchedulerState::new()),
            notify: Notify::new(),
            semaphore: Arc::new(Semaphore::new(permits)),
        }
    }

    fn lock_state(&self) -> MutexGuard<'_, SchedulerState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn enqueue(&self, job: IngestionJob) -> Result<(), IngestionEnqueueError> {
        let (guild_count, user_count, queue_id) = {
            let mut state = self.lock_state();
            let g_count = state.guild_counts.get(&job.guild_id).copied().unwrap_or(0);
            if self.config.max_pending_per_guild > 0 && g_count >= self.config.max_pending_per_guild {
                return Err(IngestionEnqueueError::GuildQueueFull {
                    limit: self.config.max_pending_per_guild,
                });
            }

            let user_key = (job.guild_id, job.requester_id.clone());
            let u_count = state.user_counts.get(&user_key).copied().unwrap_or(0);
            if self.config.max_pending_per_user > 0 && u_count >= self.config.max_pending_per_user {
                return Err(IngestionEnqueueError::UserQueueFull {
                    limit: self.config.max_pending_per_user,
                });
            }

            let qid = job.queue_id.clone();
            let gid = job.guild_id;
            let (tx, rx) = watch::channel(false);
            state.cancels.insert(qid.clone(), (gid, tx));
            *state.guild_counts.entry(gid).or_insert(0) += 1;
            *state.user_counts.entry(user_key.clone()).or_insert(0) += 1;

            let is_new_bucket = !state.buckets.contains_key(&user_key);
            state
                .buckets
                .entry(user_key.clone())
                .or_default()
                .push_back(QueuedEntry {
                    job,
                    cancel_rx: rx,
                });
            if is_new_bucket {
                state.rr_order.push_back(user_key);
            }

            (g_count + 1, u_count + 1, qid)
        };

        info!(
            target: "musicbot::ingestion",
            queue_id = %queue_id,
            guild_pending = guild_count,
            user_pending = user_count,
            "[Ingestion] Job {} queued (guild_active={}, user_active={})",
            queue_id,
            guild_count,
            user_count
        );
        self.notify.notify_one();
        Ok(())
    }

    pub fn cancel_job(&self, queue_id: &str) {
        let cancelled = self.lock_state().cancel_one(queue_id);
        if cancelled {
            info!(
                target: "musicbot::ingestion",
                queue_id = %queue_id,
                "[Ingestion] Cancelled job {}",
                queue_id
            );
        }
    }

    pub fn cancel_jobs(&self, queue_ids: &[String]) {
        if queue_ids.is_empty() {
            return;
        }
        let mut count = 0usize;
        {
            let mut state = self.lock_state();
            for qid in queue_ids {
                if state.cancel_one(qid) {
                    count += 1;
                }
            }
        }
        if count > 0 {
            info!(
                target: "musicbot::ingestion",
                cancelled_count = count,
                "[Ingestion] Cancelled {} queued/active job(s)",
                count
            );
        }
    }

    pub fn cancel_guild_jobs(&self, guild_id: u64, keep_ids: &HashSet<String>) {
        let to_cancel: Vec<String> = {
            let state = self.lock_state();
            state
                .cancels
                .iter()
                .filter(|(qid, (gid, _))| *gid == guild_id && !keep_ids.contains(*qid))
                .map(|(qid, _)| qid.clone())
                .collect()
        };
        self.cancel_jobs(&to_cancel);
    }

    fn finish_job_tracking(&self, guild_id: u64, user_id: &str, queue_id: &str, hit_rate_limit: bool) {
        let mut state = self.lock_state();
        state.cancels.remove(queue_id);
        state.decrement_counts(guild_id, user_id);
        if hit_rate_limit && self.config.rate_limit_cooldown_ms > 0 {
            let until = Instant::now() + Duration::from_millis(self.config.rate_limit_cooldown_ms);
            state.cooldown_until = Some(match state.cooldown_until {
                Some(prev) if prev > until => prev,
                _ => until,
            });
            warn!(
                target: "musicbot::ingestion",
                cooldown_ms = self.config.rate_limit_cooldown_ms,
                "[Ingestion] YouTube 429 detected; pausing new extractions for {}ms",
                self.config.rate_limit_cooldown_ms
            );
        }
    }

    fn remaining_cooldown(&self) -> Option<Duration> {
        let state = self.lock_state();
        let until = state.cooldown_until?;
        let now = Instant::now();
        if until > now {
            Some(until - now)
        } else {
            None
        }
    }

    pub fn start_workers(self: Arc<Self>) {
        info!(
            target: "musicbot::ingestion",
            max_concurrent_jobs = self.config.max_concurrent_jobs,
            max_pending_per_guild = self.config.max_pending_per_guild,
            max_pending_per_user = self.config.max_pending_per_user,
            rate_limit_cooldown_ms = self.config.rate_limit_cooldown_ms,
            "[Ingestion] Starting background worker pool (max_concurrent_jobs={})",
            self.config.max_concurrent_jobs
        );

        tokio::spawn(async move {
            loop {
                if !self.lock_state().has_queued_jobs() {
                    self.notify.notified().await;
                    continue;
                }

                if let Some(delay) = self.remaining_cooldown() {
                    tokio::time::sleep(delay).await;
                    continue;
                }

                let Ok(permit) = self.semaphore.clone().acquire_owned().await else {
                    break;
                };

                if let Some(delay) = self.remaining_cooldown() {
                    drop(permit);
                    tokio::time::sleep(delay).await;
                    continue;
                }

                let Some(entry) = self.lock_state().pop_next_job() else {
                    drop(permit);
                    continue;
                };

                let svc = self.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    svc.run_job(entry).await;
                });
            }
        });
    }

    async fn extract_with_cancel(
        &self,
        entry: &mut QueuedEntry,
        started: Instant,
    ) -> Option<Result<Song, String>> {
        let queue_id = &entry.job.queue_id;
        let guild_id = entry.job.guild_id;
        tokio::select! {
            biased;
            _ = entry.cancel_rx.changed() => {
                info!(
                    target: "musicbot::ingestion",
                    guild_id = guild_id,
                    queue_id = %queue_id,
                    duration_ms = started.elapsed().as_millis() as u64,
                    "[Ingestion] Job {} aborted mid-extraction (cancelled)",
                    queue_id
                );
                None
            }
            res = self.extractor.extract(&entry.job) => Some(res),
        }
    }

    fn log_job_outcome(
        guild_id: u64,
        queue_id: &str,
        duration_ms: u64,
        outcome: &Result<Song, String>,
    ) -> bool {
        match outcome {
            Ok(song) => {
                info!(
                    target: "musicbot::ingestion",
                    guild_id = guild_id,
                    queue_id = %queue_id,
                    duration_ms = duration_ms,
                    title = %song.title,
                    "[Ingestion] Job {} (guild {}): loading -> ready in {}ms ('{}')",
                    queue_id,
                    guild_id,
                    duration_ms,
                    song.title
                );
                false
            }
            Err(err) => {
                error!(
                    target: "musicbot::ingestion",
                    guild_id = guild_id,
                    queue_id = %queue_id,
                    duration_ms = duration_ms,
                    error = %err,
                    "[Ingestion] Job {} (guild {}): loading -> error in {}ms: {}",
                    queue_id,
                    guild_id,
                    duration_ms,
                    err
                );
                is_rate_limit_or_bot_check(err)
            }
        }
    }

    async fn run_job(&self, mut entry: QueuedEntry) {
        let queue_id = entry.job.queue_id.clone();
        let guild_id = entry.job.guild_id;
        let user_id = entry.job.requester_id.clone();

        if *entry.cancel_rx.borrow() {
            self.finish_job_tracking(guild_id, &user_id, &queue_id, false);
            return;
        }

        let wait_ms = entry.job.submitted_at.elapsed().as_millis() as u64;
        info!(
            target: "musicbot::ingestion",
            guild_id = guild_id,
            queue_id = %queue_id,
            wait_ms = wait_ms,
            "[Ingestion] Job {} (guild {}): pending -> loading (waited {}ms)",
            queue_id,
            guild_id,
            wait_ms
        );
        self.sink.on_job_started(guild_id, &queue_id).await;

        let started = Instant::now();
        let Some(outcome) = self.extract_with_cancel(&mut entry, started).await else {
            self.finish_job_tracking(guild_id, &user_id, &queue_id, false);
            return;
        };

        let duration_ms = started.elapsed().as_millis() as u64;
        if *entry.cancel_rx.borrow() {
            info!(
                target: "musicbot::ingestion",
                guild_id = guild_id,
                queue_id = %queue_id,
                duration_ms = duration_ms,
                "[Ingestion] Job {} discarded after completion (cancelled)",
                queue_id
            );
            self.finish_job_tracking(guild_id, &user_id, &queue_id, false);
            return;
        }

        let hit_rate_limit = Self::log_job_outcome(guild_id, &queue_id, duration_ms, &outcome);
        let finalized = outcome.map(|mut song| {
            song.queue_id = Some(queue_id.clone());
            song.status = SongStatus::Ready;
            song
        });
        self.finish_job_tracking(guild_id, &user_id, &queue_id, hit_rate_limit);
        self.sink.on_job_finished(guild_id, &queue_id, finalized).await;
    }
}
