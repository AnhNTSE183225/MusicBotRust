use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use async_trait::async_trait;
use tokio::sync::{watch, Notify, Semaphore};
use tracing::{error, info, warn};

use crate::config::IngestionConfig;
use crate::models::{Song, SongStatus};
use crate::services::youtube::{extract_song_metadata, is_rate_limit_or_bot_check};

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

struct QueuedEntry {
    job: IngestionJob,
    cancel_rx: watch::Receiver<bool>,
}

struct SchedulerState {
    buckets: HashMap<(u64, String), VecDeque<QueuedEntry>>,
    rr_order: VecDeque<(u64, String)>,
    guild_counts: HashMap<u64, usize>,
    user_counts: HashMap<(u64, String), usize>,
    cancels: HashMap<String, (u64, watch::Sender<bool>)>,
    cooldown_until: Option<Instant>,
}

impl SchedulerState {
    fn new() -> Self {
        Self {
            buckets: HashMap::new(),
            rr_order: VecDeque::new(),
            guild_counts: HashMap::new(),
            user_counts: HashMap::new(),
            cancels: HashMap::new(),
            cooldown_until: None,
        }
    }

    fn decrement_counts(&mut self, guild_id: u64, user_id: &str) {
        if let Some(count) = self.guild_counts.get_mut(&guild_id) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                self.guild_counts.remove(&guild_id);
            }
        }
        let user_key = (guild_id, user_id.to_string());
        if let Some(count) = self.user_counts.get_mut(&user_key) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                self.user_counts.remove(&user_key);
            }
        }
    }

    fn pop_next_job(&mut self) -> Option<QueuedEntry> {
        while let Some(key) = self.rr_order.pop_front() {
            let Some(bucket) = self.buckets.get_mut(&key) else {
                continue;
            };
            if let Some(entry) = bucket.pop_front() {
                if bucket.is_empty() {
                    self.buckets.remove(&key);
                } else {
                    self.rr_order.push_back(key);
                }
                return Some(entry);
            }
            self.buckets.remove(&key);
        }
        None
    }

    fn remove_queued_by_id(&mut self, queue_id: &str) -> Option<(u64, String)> {
        let mut emptied_key = None;
        let mut removed_meta = None;
        for (key, bucket) in &mut self.buckets {
            if let Some(pos) = bucket.iter().position(|e| e.job.queue_id == queue_id) {
                if let Some(entry) = bucket.remove(pos) {
                    removed_meta = Some((entry.job.guild_id, entry.job.requester_id));
                }
                if bucket.is_empty() {
                    emptied_key = Some(key.clone());
                }
                break;
            }
        }
        if let Some(key) = emptied_key {
            self.buckets.remove(&key);
            self.rr_order.retain(|k| k != &key);
        }
        removed_meta
    }

    fn cancel_one(&mut self, queue_id: &str) -> bool {
        let Some((_, tx)) = self.cancels.remove(queue_id) else {
            return false;
        };
        let _ = tx.send(true);
        if let Some((gid, uid)) = self.remove_queued_by_id(queue_id) {
            self.decrement_counts(gid, &uid);
        }
        true
    }

    fn has_queued_jobs(&self) -> bool {
        !self.rr_order.is_empty()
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

    pub fn enqueue(&self, job: IngestionJob) -> Result<(), IngestionEnqueueError> {
        let (guild_count, user_count, queue_id) = {
            let mut state = self.state.lock().expect("ingestion scheduler mutex poisoned");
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
        let cancelled = {
            let mut state = self.state.lock().expect("ingestion scheduler mutex poisoned");
            state.cancel_one(queue_id)
        };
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
            let mut state = self.state.lock().expect("ingestion scheduler mutex poisoned");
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
            let state = self.state.lock().expect("ingestion scheduler mutex poisoned");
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
        let mut state = self.state.lock().expect("ingestion scheduler mutex poisoned");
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
        let state = self.state.lock().expect("ingestion scheduler mutex poisoned");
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
                let has_work = {
                    let state = self.state.lock().expect("ingestion scheduler mutex poisoned");
                    state.has_queued_jobs()
                };
                if !has_work {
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

                // Re-check cooldown after waiting for a permit so concurrent 429s pace cleanly.
                if let Some(delay) = self.remaining_cooldown() {
                    drop(permit);
                    tokio::time::sleep(delay).await;
                    continue;
                }

                let next_entry = {
                    let mut state = self.state.lock().expect("ingestion scheduler mutex poisoned");
                    state.pop_next_job()
                };
                let Some(entry) = next_entry else {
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

    fn log_job_outcome(guild_id: u64, queue_id: &str, duration_ms: u64, outcome: &Result<Song, String>) -> bool {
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct MockExtractor {
        in_flight: AtomicUsize,
        max_seen: AtomicUsize,
        started_order: Mutex<Vec<String>>,
        delay: Duration,
        fail_query: Option<String>,
        fail_message: String,
    }

    impl MockExtractor {
        fn new(delay: Duration) -> Self {
            Self {
                in_flight: AtomicUsize::new(0),
                max_seen: AtomicUsize::new(0),
                started_order: Mutex::new(Vec::new()),
                delay,
                fail_query: None,
                fail_message: String::new(),
            }
        }
    }

    #[async_trait]
    impl TrackMetadataExtractor for MockExtractor {
        async fn extract(&self, job: &IngestionJob) -> Result<Song, String> {
            let active = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_seen.fetch_max(active, Ordering::SeqCst);
            self.started_order.lock().unwrap().push(job.queue_id.clone());
            tokio::time::sleep(self.delay).await;
            self.in_flight.fetch_sub(1, Ordering::SeqCst);

            if self.fail_query.as_deref() == Some(job.raw_query.as_str()) {
                return Err(self.fail_message.clone());
            }

            Ok(Song {
                url: format!("https://www.youtube.com/watch?v={}", job.queue_id),
                title: format!("Title {}", job.raw_query),
                artist: Some("Artist".to_string()),
                thumbnail: None,
                duration: 120.0,
                status: SongStatus::Ready,
                requester_id: Some(job.requester_id.clone()),
                requester_name: Some(job.requester_name.clone()),
                requester_avatar: job.requester_avatar.clone(),
                requester_handle: Some(job.requester_name.clone()),
                queue_id: Some(job.queue_id.clone()),
                error: None,
                stream_url: None,
                stream_user_agent: None,
            })
        }
    }

    struct MockSink {
        started: Mutex<Vec<String>>,
        finished: Mutex<Vec<(String, Result<String, String>)>>,
    }

    impl MockSink {
        fn new() -> Self {
            Self {
                started: Mutex::new(Vec::new()),
                finished: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl IngestionSink for MockSink {
        async fn on_job_started(&self, _guild_id: u64, queue_id: &str) {
            self.started.lock().unwrap().push(queue_id.to_string());
        }

        async fn on_job_finished(&self, _guild_id: u64, queue_id: &str, result: Result<Song, String>) {
            let mapped = result.map(|s| s.title);
            self.finished.lock().unwrap().push((queue_id.to_string(), mapped));
        }
    }

    fn make_job(queue_id: &str, guild_id: u64, user_id: &str, query: &str) -> IngestionJob {
        IngestionJob {
            queue_id: queue_id.to_string(),
            guild_id,
            raw_query: query.to_string(),
            requester_id: user_id.to_string(),
            requester_name: user_id.to_string(),
            requester_avatar: None,
            submitted_at: Instant::now(),
        }
    }

    #[tokio::test]
    async fn enforces_max_concurrency_and_fair_round_robin_across_users() {
        let cfg = IngestionConfig {
            max_concurrent_jobs: 2,
            max_pending_per_guild: 50,
            max_pending_per_user: 0,
            rate_limit_cooldown_ms: 0,
        };
        let extractor = Arc::new(MockExtractor::new(Duration::from_millis(40)));
        let sink = Arc::new(MockSink::new());
        let svc = Arc::new(IngestionQueueService::new(cfg, extractor.clone(), sink.clone()));

        // Alice submits 4 songs first, Bob submits 1 song right after.
        svc.enqueue(make_job("a1", 1, "alice", "q_a1")).unwrap();
        svc.enqueue(make_job("a2", 1, "alice", "q_a2")).unwrap();
        svc.enqueue(make_job("a3", 1, "alice", "q_a3")).unwrap();
        svc.enqueue(make_job("a4", 1, "alice", "q_a4")).unwrap();
        svc.enqueue(make_job("b1", 1, "bob", "q_b1")).unwrap();

        svc.clone().start_workers();

        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if sink.finished.lock().unwrap().len() == 5 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("all 5 jobs should finish");

        assert!(extractor.max_seen.load(Ordering::SeqCst) <= 2);
        let order = extractor.started_order.lock().unwrap().clone();
        assert_eq!(order[0], "a1");
        assert_eq!(order[1], "b1", "Bob should be scheduled fairly ahead of Alice's backlog");
    }

    #[tokio::test]
    async fn cancels_queued_and_inflight_jobs_without_emitting_results() {
        let cfg = IngestionConfig {
            max_concurrent_jobs: 1,
            max_pending_per_guild: 50,
            max_pending_per_user: 0,
            rate_limit_cooldown_ms: 0,
        };
        let extractor = Arc::new(MockExtractor::new(Duration::from_millis(120)));
        let sink = Arc::new(MockSink::new());
        let svc = Arc::new(IngestionQueueService::new(cfg, extractor.clone(), sink.clone()));

        svc.enqueue(make_job("j1", 1, "alice", "q1")).unwrap();
        svc.enqueue(make_job("j2", 1, "alice", "q2")).unwrap();
        svc.enqueue(make_job("j3", 1, "alice", "q3")).unwrap();
        svc.clone().start_workers();

        // Wait until j1 starts, then cancel j1 (in-flight) and j2 (queued).
        tokio::time::sleep(Duration::from_millis(25)).await;
        svc.cancel_job("j1");
        svc.cancel_job("j2");

        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if sink.finished.lock().unwrap().len() == 1 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("j3 should finish");

        tokio::time::sleep(Duration::from_millis(150)).await;
        let finished = sink.finished.lock().unwrap().clone();
        assert_eq!(finished.len(), 1);
        assert_eq!(finished[0].0, "j3");
    }

    #[tokio::test]
    async fn enforces_guild_and_user_backpressure_limits() {
        let cfg = IngestionConfig {
            max_concurrent_jobs: 1,
            max_pending_per_guild: 2,
            max_pending_per_user: 1,
            rate_limit_cooldown_ms: 0,
        };
        let extractor = Arc::new(MockExtractor::new(Duration::from_millis(10)));
        let sink = Arc::new(MockSink::new());
        let svc = IngestionQueueService::new(cfg, extractor, sink);

        svc.enqueue(make_job("j1", 1, "alice", "q1")).unwrap();
        assert!(matches!(
            svc.enqueue(make_job("j2", 1, "alice", "q2")),
            Err(IngestionEnqueueError::UserQueueFull { limit: 1 })
        ));
        svc.enqueue(make_job("j3", 1, "bob", "q3")).unwrap();
        assert!(matches!(
            svc.enqueue(make_job("j4", 1, "carol", "q4")),
            Err(IngestionEnqueueError::GuildQueueFull { limit: 2 })
        ));
    }

    #[tokio::test]
    async fn applies_cooldown_after_rate_limit_error() {
        let cfg = IngestionConfig {
            max_concurrent_jobs: 1,
            max_pending_per_guild: 10,
            max_pending_per_user: 0,
            rate_limit_cooldown_ms: 150,
        };
        let mut ext = MockExtractor::new(Duration::from_millis(10));
        ext.fail_query = Some("q1".to_string());
        ext.fail_message = "HTTP Error 429: Too Many Requests".to_string();
        let extractor = Arc::new(ext);
        let sink = Arc::new(MockSink::new());
        let svc = Arc::new(IngestionQueueService::new(cfg, extractor, sink.clone()));

        let start = Instant::now();
        svc.enqueue(make_job("j1", 1, "alice", "q1")).unwrap();
        svc.enqueue(make_job("j2", 1, "alice", "q2")).unwrap();
        svc.clone().start_workers();

        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if sink.finished.lock().unwrap().len() == 2 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("both jobs should complete");

        assert!(
            start.elapsed() >= Duration::from_millis(150),
            "expected cooldown delay before j2, elapsed={:?}",
            start.elapsed()
        );
    }
}
