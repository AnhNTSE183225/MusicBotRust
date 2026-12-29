mod snapshot;
#[cfg(test)]
mod tests;

use std::collections::HashSet;
use songbird::tracks::TrackHandle;
use tracing::info;

use crate::models::{PlaybackStatus, Song, SongStatus};

#[derive(Clone)]
pub struct GuildMusicState {
    pub guild_id: u64,
    pub status: PlaybackStatus,
    pub channel_id: Option<u64>,
    pub queue: Vec<Song>,
    pub current_song: Option<Song>,
    pub queue_index: i32,
    pub volume: f32,
    pub loop_enabled: bool,
    pub skip_votes: HashSet<u64>,
    pub pause_votes: HashSet<u64>,
    pub resume_votes: HashSet<u64>,
    pub stop_votes: HashSet<u64>,
    pub track_handle: Option<TrackHandle>,
    pub ai_auto_enabled: bool,
    pub ai_prompt: String,
    pub ai_set_by_name: Option<String>,
    pub ai_set_by_avatar: Option<String>,
    pub playback_error: Option<String>,
}

impl GuildMusicState {
    pub fn new(guild_id: u64, default_volume: f32) -> Self {
        Self {
            guild_id,
            status: PlaybackStatus::Disconnected,
            channel_id: None,
            queue: Vec::new(),
            current_song: None,
            queue_index: -1,
            volume: default_volume,
            loop_enabled: false,
            skip_votes: HashSet::new(),
            pause_votes: HashSet::new(),
            resume_votes: HashSet::new(),
            stop_votes: HashSet::new(),
            track_handle: None,
            ai_auto_enabled: false,
            ai_prompt: String::new(),
            ai_set_by_name: None,
            ai_set_by_avatar: None,
            playback_error: None,
        }
    }

    pub fn is_playing(&self) -> bool {
        self.status == PlaybackStatus::Playing
    }

    pub fn transition_to(&mut self, next: PlaybackStatus, reason: impl std::fmt::Display) {
        if self.status != next {
            info!(
                "[Voice State Machine] Guild {}: {:?} -> {:?} ({})",
                self.guild_id, self.status, next, reason
            );
            self.status = next;
        }
    }

    pub fn should_auto_start_on_enqueue(&self) -> bool {
        matches!(self.status, PlaybackStatus::Idle | PlaybackStatus::Disconnected)
    }

    pub fn transition_song_status(&mut self, queue_id: &str, next: SongStatus, reason: &str) -> bool {
        let Some(song) = self
            .queue
            .iter_mut()
            .find(|s| s.queue_id.as_deref() == Some(queue_id))
        else {
            return false;
        };
        if song.status != next {
            info!(
                "[Queue Item FSM] Guild {} item {}: {:?} -> {:?} ({})",
                self.guild_id, queue_id, song.status, next, reason
            );
            song.status = next;
        }
        true
    }

    pub fn apply_ingested_song(&mut self, queue_id: &str, result: Result<Song, String>) -> bool {
        let Some(entry) = self
            .queue
            .iter_mut()
            .find(|s| s.queue_id.as_deref() == Some(queue_id))
        else {
            return false;
        };
        let old_status = entry.status;
        match result {
            Ok(resolved) => {
                entry.url = resolved.url;
                entry.title = resolved.title;
                entry.artist = resolved.artist;
                entry.thumbnail = resolved.thumbnail;
                entry.duration = resolved.duration;
                entry.stream_url = resolved.stream_url;
                entry.stream_user_agent = resolved.stream_user_agent;
                entry.error = None;
                entry.status = SongStatus::Ready;
                info!(
                    "[Queue Item FSM] Guild {} item {}: {:?} -> Ready ('{}')",
                    self.guild_id, queue_id, old_status, entry.title
                );
            }
            Err(reason) => {
                entry.error = Some(reason.clone());
                entry.status = SongStatus::Error;
                info!(
                    "[Queue Item FSM] Guild {} item {}: {:?} -> Error ({})",
                    self.guild_id, queue_id, old_status, reason
                );
            }
        }
        true
    }

    pub fn find_index_by_queue_id(&self, queue_id: &str) -> Option<usize> {
        self.queue
            .iter()
            .position(|s| s.queue_id.as_deref() == Some(queue_id))
    }

    pub fn advance_next_track(&mut self) -> Option<Song> {
        let len = self.queue.len();
        if len == 0 {
            self.transition_to(PlaybackStatus::Idle, "queue completed (empty queue)");
            self.track_handle = None;
            self.current_song = None;
            self.queue_index = -1;
            return None;
        }

        let mut cursor = self.queue_index + 1;
        let mut wrapped = false;
        let mut inspected = 0usize;

        while inspected < len {
            if cursor < 0 {
                cursor = 0;
            }
            if (cursor as usize) >= len {
                if self.loop_enabled && !wrapped {
                    cursor = 0;
                    wrapped = true;
                } else {
                    break;
                }
            }

            let idx = cursor as usize;
            match self.queue[idx].status {
                SongStatus::Ready => {
                    self.queue_index = cursor;
                    let s = self.queue[idx].clone();
                    self.current_song = Some(s.clone());
                    let reason = if wrapped {
                        format!("looping playlist, preparing track '{}'", s.title)
                    } else {
                        format!("preparing track '{}'", s.title)
                    };
                    self.transition_to(PlaybackStatus::Loading, reason);
                    return Some(s);
                }
                SongStatus::Pending | SongStatus::Loading => {
                    self.queue_index = cursor - 1;
                    self.track_handle = None;
                    self.current_song = None;
                    self.transition_to(
                        PlaybackStatus::Idle,
                        format!("waiting for track '{}' to finish resolving", self.queue[idx].title),
                    );
                    return None;
                }
                SongStatus::Error => {
                    info!(
                        "[Voice State Machine] Guild {}: skipping failed track '{}' at index {}",
                        self.guild_id, self.queue[idx].title, idx
                    );
                    cursor += 1;
                    inspected += 1;
                }
            }
        }

        self.transition_to(PlaybackStatus::Idle, "queue completed (no more playable tracks)");
        self.track_handle = None;
        self.current_song = None;
        self.queue_index = (len as i32) - 1;
        None
    }

    pub fn clear_queue_preserving_active(&mut self) -> Vec<String> {
        if matches!(self.status, PlaybackStatus::Idle | PlaybackStatus::Disconnected) {
            let removed_ids = self.queue.drain(..).filter_map(|s| s.queue_id).collect();
            self.queue_index = -1;
            self.playback_error = None;
            removed_ids
        } else if self.queue_index >= 0 && (self.queue_index as usize) < self.queue.len() {
            let cur_idx = self.queue_index as usize;
            self.queue
                .drain((cur_idx + 1)..)
                .filter_map(|s| s.queue_id)
                .collect()
        } else {
            let removed_ids = self.queue.drain(..).filter_map(|s| s.queue_id).collect();
            self.queue_index = -1;
            removed_ids
        }
    }

    pub fn mark_current_track_failed(&mut self, song_title: &str, reason: &str) {
        let friendly = format!("'{}' is unavailable or having issues: {}", song_title, reason);
        if self.queue_index >= 0 {
            if let Some(track) = self.queue.get_mut(self.queue_index as usize) {
                track.error = Some(reason.to_string());
                track.status = SongStatus::Error;
            }
        }
        self.playback_error = Some(friendly);
        self.track_handle = None;
        self.current_song = None;
        self.transition_to(
            PlaybackStatus::Idle,
            format!("audio stream failed for '{}'", song_title),
        );
    }

    pub fn clear_track_error(&mut self) {
        self.playback_error = None;
        if self.queue_index >= 0 {
            if let Some(track) = self.queue.get_mut(self.queue_index as usize) {
                track.error = None;
                if track.status == SongStatus::Error {
                    track.status = SongStatus::Ready;
                }
            }
        }
    }

    pub fn remove_queue_item(&mut self, one_based_index: usize) -> Option<String> {
        if one_based_index > 0 && one_based_index <= self.queue.len() {
            let zero_idx = one_based_index - 1;
            let removed = self.queue.remove(zero_idx);
            let is_idle = matches!(self.status, PlaybackStatus::Idle | PlaybackStatus::Disconnected);
            if (zero_idx as i32) < self.queue_index
                || (is_idle && (zero_idx as i32) == self.queue_index)
            {
                self.queue_index -= 1;
            }
            if self.queue.is_empty() {
                self.queue_index = -1;
            }
            return removed.queue_id;
        }
        None
    }

    pub fn remove_queue_item_by_id(&mut self, queue_id: &str) -> Option<String> {
        let idx = self.find_index_by_queue_id(queue_id)?;
        self.remove_queue_item(idx + 1)
    }
}
