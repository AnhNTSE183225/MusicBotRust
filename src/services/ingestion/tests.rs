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
