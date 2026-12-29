use std::collections::{HashMap, VecDeque};
use std::time::Instant;
use tokio::sync::watch;

use super::IngestionJob;

pub(super) struct QueuedEntry {
    pub(super) job: IngestionJob,
    pub(super) cancel_rx: watch::Receiver<bool>,
}

pub(super) struct SchedulerState {
    pub(super) buckets: HashMap<(u64, String), VecDeque<QueuedEntry>>,
    pub(super) rr_order: VecDeque<(u64, String)>,
    pub(super) guild_counts: HashMap<u64, usize>,
    pub(super) user_counts: HashMap<(u64, String), usize>,
    pub(super) cancels: HashMap<String, (u64, watch::Sender<bool>)>,
    pub(super) cooldown_until: Option<Instant>,
}

impl SchedulerState {
    pub(super) fn new() -> Self {
        Self {
            buckets: HashMap::new(),
            rr_order: VecDeque::new(),
            guild_counts: HashMap::new(),
            user_counts: HashMap::new(),
            cancels: HashMap::new(),
            cooldown_until: None,
        }
    }

    pub(super) fn decrement_counts(&mut self, guild_id: u64, user_id: &str) {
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

    pub(super) fn pop_next_job(&mut self) -> Option<QueuedEntry> {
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

    pub(super) fn remove_queued_by_id(&mut self, queue_id: &str) -> Option<(u64, String)> {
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

    pub(super) fn cancel_one(&mut self, queue_id: &str) -> bool {
        let Some((_, tx)) = self.cancels.remove(queue_id) else {
            return false;
        };
        let _ = tx.send(true);
        if let Some((gid, uid)) = self.remove_queued_by_id(queue_id) {
            self.decrement_counts(gid, &uid);
        }
        true
    }

    pub(super) fn has_queued_jobs(&self) -> bool {
        !self.rr_order.is_empty()
    }
}
