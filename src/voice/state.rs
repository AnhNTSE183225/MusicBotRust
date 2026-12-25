use std::collections::HashSet;
use songbird::tracks::TrackHandle;
use tracing::info;
use crate::models::{
    AiAutoQueueState, PlaybackStatus, PlaybackTransportFlags, QueueStateResponse, Song,
    SongStatus,
};

pub struct QueueResponseSnapshot {
    pub status: PlaybackStatus,
    pub queue: Vec<Song>,
    pub current_song: Option<Song>,
    pub queue_index: i32,
    pub volume: f32,
    pub loop_enabled: bool,
    pub skip_votes: u32,
    pub pause_votes: u32,
    pub resume_votes: u32,
    pub stop_votes: u32,
    pub track_handle: Option<TrackHandle>,
    pub ai_auto_enabled: bool,
    pub ai_prompt: String,
    pub ai_set_by_name: Option<String>,
    pub ai_set_by_avatar: Option<String>,
    pub playback_error: Option<String>,
}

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
        let Some(song) = self.queue.iter_mut().find(|s| s.queue_id.as_deref() == Some(queue_id)) else {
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
        let Some(entry) = self.queue.iter_mut().find(|s| s.queue_id.as_deref() == Some(queue_id)) else {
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
                    // Strict FIFO: wait right before the unresolved track until ingestion finishes.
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
        // Preserve cursor at last track (len - 1) so appending a track continues at queue[len].
        self.queue_index = (len as i32) - 1;
        None
    }

    pub fn clear_queue_preserving_active(&mut self) -> Vec<String> {
        if matches!(self.status, PlaybackStatus::Idle | PlaybackStatus::Disconnected) {
            let removed_ids = self
                .queue
                .drain(..)
                .filter_map(|s| s.queue_id)
                .collect();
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
            let removed_ids = self
                .queue
                .drain(..)
                .filter_map(|s| s.queue_id)
                .collect();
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

    pub fn snapshot_for_response(&self) -> QueueResponseSnapshot {
        QueueResponseSnapshot {
            status: self.status,
            queue: self.queue.clone(),
            current_song: self.current_song.clone(),
            queue_index: self.queue_index,
            volume: self.volume,
            loop_enabled: self.loop_enabled,
            skip_votes: self.skip_votes.len() as u32,
            pause_votes: self.pause_votes.len() as u32,
            resume_votes: self.resume_votes.len() as u32,
            stop_votes: self.stop_votes.len() as u32,
            track_handle: self.track_handle.clone(),
            ai_auto_enabled: self.ai_auto_enabled,
            ai_prompt: self.ai_prompt.clone(),
            ai_set_by_name: self.ai_set_by_name.clone(),
            ai_set_by_avatar: self.ai_set_by_avatar.clone(),
            playback_error: self.playback_error.clone(),
        }
    }

    fn normalize_song(song: &mut Song) {
        if song.requester_handle.is_none() {
            song.requester_handle = song.requester_name.clone();
        }
        if let (Some(av), Some(uid)) = (&song.requester_avatar, &song.requester_id) {
            if !av.starts_with("http") && !av.starts_with('/') {
                song.requester_avatar = Some(format!(
                    "https://cdn.discordapp.com/avatars/{}/{}.png?size=64",
                    uid, av
                ));
            }
        }
    }

    async fn resolve_snapshot_live_status(
        status: PlaybackStatus,
        track_handle: Option<&TrackHandle>,
        bot_connected: bool,
    ) -> (PlaybackStatus, f64) {
        if !bot_connected {
            return (PlaybackStatus::Disconnected, 0.0);
        }

        let Some(handle) = track_handle else {
            let resolved = match status {
                PlaybackStatus::Playing | PlaybackStatus::Paused => PlaybackStatus::Idle,
                other => other,
            };
            return (resolved, 0.0);
        };

        let Ok(info) = handle.get_info().await else {
            let resolved = if status == PlaybackStatus::Loading {
                PlaybackStatus::Loading
            } else {
                PlaybackStatus::Idle
            };
            return (resolved, 0.0);
        };

        let resolved = match info.playing {
            songbird::tracks::PlayMode::Play => PlaybackStatus::Playing,
            songbird::tracks::PlayMode::Pause => PlaybackStatus::Paused,
            songbird::tracks::PlayMode::Stop | songbird::tracks::PlayMode::End
                if status != PlaybackStatus::Loading =>
            {
                PlaybackStatus::Idle
            }
            _ => status,
        };
        (resolved, info.position.as_secs_f64())
    }

    pub async fn build_response(
        mut snapshot: QueueResponseSnapshot,
        bot_connected: bool,
        required_votes: u32,
        bot_channel_name: Option<String>,
        listeners: Vec<crate::models::VoiceListener>,
    ) -> QueueStateResponse {
        let (effective_status, position) = Self::resolve_snapshot_live_status(
            snapshot.status,
            snapshot.track_handle.as_ref(),
            bot_connected,
        )
        .await;
        let is_playing = effective_status == PlaybackStatus::Playing;
        let is_paused = effective_status == PlaybackStatus::Paused;

        for song in &mut snapshot.queue {
            Self::normalize_song(song);
        }

        let show_current = matches!(
            effective_status,
            PlaybackStatus::Playing | PlaybackStatus::Paused | PlaybackStatus::Loading
        );
        let mut current = if show_current {
            snapshot.current_song
        } else {
            None
        };
        if let Some(song) = &mut current {
            Self::normalize_song(song);
        }

        let has_current = current.is_some();
        QueueStateResponse {
            status: effective_status,
            queue: snapshot.queue,
            current,
            queue_index: if has_current { snapshot.queue_index } else { -1 },
            volume: (snapshot.volume * 100.0).round() as i32,
            loop_enabled: snapshot.loop_enabled,
            transport: PlaybackTransportFlags {
                is_playing,
                is_paused,
            },
            bot_connected,
            bot_channel_name: if bot_connected { bot_channel_name } else { None },
            listener_count: if bot_connected { listeners.len() as u32 } else { 0 },
            listeners: if bot_connected { listeners } else { Vec::new() },
            position: if is_playing || is_paused { position } else { 0.0 },
            skip_votes: snapshot.skip_votes,
            skip_votes_required: required_votes,
            pause_votes: snapshot.pause_votes,
            pause_votes_required: required_votes,
            resume_votes: snapshot.resume_votes,
            resume_votes_required: required_votes,
            stop_votes: snapshot.stop_votes,
            stop_votes_required: required_votes,
            ai_auto: AiAutoQueueState {
                ai_auto_enabled: snapshot.ai_auto_enabled,
                ai_prompt: snapshot.ai_prompt,
                ai_set_by_name: snapshot.ai_set_by_name,
                ai_set_by_avatar: snapshot.ai_set_by_avatar,
            },
            playback_error: snapshot.playback_error,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_song(title: &str) -> Song {
        Song {
            url: format!("https://www.youtube.com/watch?v={}", title),
            title: title.to_string(),
            artist: None,
            thumbnail: None,
            duration: 100.0,
            status: SongStatus::Ready,
            requester_id: None,
            requester_name: None,
            requester_avatar: None,
            requester_handle: None,
            queue_id: Some(format!("qid-{}", title)),
            error: None,
            stream_url: None,
            stream_user_agent: None,
        }
    }

    #[test]
    fn strict_fifo_waits_for_pending_track_and_skips_failed_tracks() {
        let mut state = GuildMusicState::new(1, 0.75);
        state.transition_to(PlaybackStatus::Idle, "joined");

        let mut slow = sample_song("slow1");
        slow.status = SongStatus::Loading;
        let fast = sample_song("fast2");
        state.queue.push(slow);
        state.queue.push(fast);

        // Must wait on slow1 rather than jumping ahead to fast2
        assert!(state.advance_next_track().is_none());
        assert_eq!(state.status, PlaybackStatus::Idle);
        assert_eq!(state.queue_index, -1);

        // If slow1 fails ingestion, playback skips cleanly to fast2
        assert!(state.apply_ingested_song("qid-slow1", Err("unavailable".to_string())));
        let next = state.advance_next_track().expect("should advance to fast2");
        assert_eq!(next.title, "fast2");
        assert_eq!(state.queue_index, 1);
    }

    #[test]
    fn all_error_queue_with_loop_enabled_terminates_without_infinite_loop() {
        let mut state = GuildMusicState::new(1, 0.75);
        state.loop_enabled = true;
        let mut broken1 = sample_song("b1");
        broken1.status = SongStatus::Error;
        let mut broken2 = sample_song("b2");
        broken2.status = SongStatus::Error;
        state.queue.push(broken1);
        state.queue.push(broken2);

        assert!(state.advance_next_track().is_none());
        assert_eq!(state.status, PlaybackStatus::Idle);
        assert!(state.current_song.is_none());
    }

    #[test]
    fn remove_queue_item_by_id_keeps_queue_index_consistent() {
        let mut state = GuildMusicState::new(1, 0.75);
        state.transition_to(PlaybackStatus::Playing, "playing");
        state.queue.push(sample_song("s1"));
        state.queue.push(sample_song("s2"));
        state.queue.push(sample_song("s3"));
        state.queue_index = 2;

        let removed = state.remove_queue_item_by_id("qid-s1");
        assert_eq!(removed.as_deref(), Some("qid-s1"));
        assert_eq!(state.queue_index, 1);
        assert_eq!(state.queue[1].title, "s3");
    }

    #[test]
    fn clear_preserving_active_returns_removed_queue_ids() {
        let mut state = GuildMusicState::new(1, 0.75);
        state.transition_to(PlaybackStatus::Playing, "playing");
        state.queue.push(sample_song("s1"));
        state.queue.push(sample_song("s2"));
        state.queue.push(sample_song("s3"));
        state.queue_index = 0;

        let removed = state.clear_queue_preserving_active();
        assert_eq!(removed, vec!["qid-s2".to_string(), "qid-s3".to_string()]);
        assert_eq!(state.queue.len(), 1);
        assert_eq!(state.queue[0].title, "s1");
    }

    #[test]
    fn adding_second_song_after_first_finishes_plays_second_song_not_first() {
        let mut state = GuildMusicState::new(1, 0.75);
        state.transition_to(PlaybackStatus::Idle, "joined");

        // Enqueue song 1 and advance
        state.queue.push(sample_song("XUrmskUYoas"));
        assert!(state.should_auto_start_on_enqueue());
        let first = state.advance_next_track().expect("should select song 1");
        assert_eq!(first.title, "XUrmskUYoas");
        assert_eq!(state.queue_index, 0);
        assert_eq!(state.status, PlaybackStatus::Loading);

        // Simulate song 1 playing, then finishing
        state.transition_to(PlaybackStatus::Playing, "started");
        let after_first = state.advance_next_track();
        assert!(after_first.is_none());
        assert_eq!(state.status, PlaybackStatus::Idle);
        assert!(state.current_song.is_none());
        assert_eq!(state.queue_index, 0);

        // User adds song 2 while Idle -> must continue to song 2 (index 1), not replay song 1 (index 0)
        state.queue.push(sample_song("WWEs82u37Mw"));
        assert!(state.should_auto_start_on_enqueue());
        let second = state.advance_next_track().expect("should select song 2");
        assert_eq!(second.title, "WWEs82u37Mw");
        assert_eq!(state.queue_index, 1);
        assert_eq!(state.status, PlaybackStatus::Loading);
    }

    #[test]
    fn enqueue_while_loading_or_paused_does_not_interrupt_current_track() {
        let mut state = GuildMusicState::new(1, 0.75);
        state.transition_to(PlaybackStatus::Loading, "buffering song 1");
        assert!(!state.should_auto_start_on_enqueue());

        state.transition_to(PlaybackStatus::Paused, "paused song 1");
        assert!(!state.should_auto_start_on_enqueue());
    }

    #[test]
    fn clear_and_remove_keep_queue_index_consistent_when_idle() {
        let mut state = GuildMusicState::new(1, 0.75);
        state.queue.push(sample_song("song1"));
        state.advance_next_track();
        state.transition_to(PlaybackStatus::Playing, "playing");
        state.advance_next_track(); // finishes -> Idle, queue_index = 0

        state.remove_queue_item(1);
        assert!(state.queue.is_empty());
        assert_eq!(state.queue_index, -1);

        state.queue.push(sample_song("song1"));
        state.advance_next_track();
        state.transition_to(PlaybackStatus::Playing, "playing");
        state.advance_next_track(); // Idle, queue_index = 0
        state.clear_queue_preserving_active();
        assert!(state.queue.is_empty());
        assert_eq!(state.queue_index, -1);
    }

    #[test]
    fn mark_current_track_failed_records_error_and_marks_queue_entry() {
        let mut state = GuildMusicState::new(1, 0.75);
        state.queue.push(sample_song("broken_vid"));
        state.advance_next_track();
        state.mark_current_track_failed("broken_vid", "Unavailable (HTTP 403)");

        assert_eq!(state.status, PlaybackStatus::Idle);
        assert!(state.current_song.is_none());
        assert_eq!(
            state.queue[0].error.as_deref(),
            Some("Unavailable (HTTP 403)")
        );
        assert!(state
            .playback_error
            .as_deref()
            .unwrap()
            .contains("broken_vid"));

        state.clear_track_error();
        assert!(state.playback_error.is_none());
        assert!(state.queue[0].error.is_none());
    }
}
