use std::sync::Arc;
use tracing::info;

use crate::models::{PlaybackStatus, SongStatus};
use crate::voice::manager::VoiceManager;

use super::BoxError;

impl VoiceManager {
    pub async fn skip(self: &Arc<Self>, guild_id: u64) -> Result<(), BoxError> {
        info!("[Voice] Skip invoked for guild {}", guild_id);
        let state_arc = self.get_or_create_state(guild_id).await;
        let handle = state_arc.read().await.track_handle.clone();

        if let Some(h) = handle {
            let _ = h.stop();
        } else {
            self.play_next(guild_id).await?;
        }
        Ok(())
    }

    pub async fn skipto_target(
        self: &Arc<Self>,
        guild_id: u64,
        queue_id: Option<&str>,
        index: usize,
    ) -> Result<bool, BoxError> {
        info!(
            "[Voice] Skipto queue_id={:?} index={} for guild {}",
            queue_id, index, guild_id
        );
        let state_arc = self.get_or_create_state(guild_id).await;
        let selected = {
            let mut state = state_arc.write().await;
            let zero_idx = if let Some(qid) = queue_id.filter(|s| !s.is_empty()) {
                state.find_index_by_queue_id(qid)
            } else if index > 0 && index <= state.queue.len() {
                Some(index - 1)
            } else {
                None
            };
            let Some(idx) = zero_idx else {
                return Ok(false);
            };
            if state.queue[idx].status != SongStatus::Ready {
                return Ok(false);
            }
            state.queue_index = (idx as i32) - 1;
            true
        };
        if selected {
            self.skip(guild_id).await?;
        }
        Ok(selected)
    }

    pub async fn pause(&self, guild_id: u64) -> Result<(), BoxError> {
        let state_arc = self.get_or_create_state(guild_id).await;
        let mut state = state_arc.write().await;
        if let Some(h) = &state.track_handle {
            let _ = h.pause();
        }
        state.transition_to(PlaybackStatus::Paused, "paused by user");
        state.pause_votes.clear();
        drop(state);
        self.notify_state_changed(guild_id);
        Ok(())
    }

    pub async fn resume(&self, guild_id: u64) -> Result<(), BoxError> {
        let state_arc = self.get_or_create_state(guild_id).await;
        let mut state = state_arc.write().await;
        if let Some(h) = &state.track_handle {
            let _ = h.play();
        }
        state.transition_to(PlaybackStatus::Playing, "resumed by user");
        state.resume_votes.clear();
        drop(state);
        self.notify_state_changed(guild_id);
        Ok(())
    }

    pub async fn stop(&self, guild_id: u64) -> Result<(), BoxError> {
        let state_arc = self.get_or_create_state(guild_id).await;
        let mut state = state_arc.write().await;
        if let Some(h) = &state.track_handle {
            let _ = h.stop();
        }
        state.transition_to(PlaybackStatus::Idle, "stopped by user");
        state.track_handle = None;
        state.queue.clear();
        state.current_song = None;
        state.queue_index = -1;
        state.playback_error = None;
        state.skip_votes.clear();
        state.pause_votes.clear();
        state.resume_votes.clear();
        state.stop_votes.clear();
        drop(state);
        self.notify_state_changed(guild_id);
        Ok(())
    }

    pub async fn clear(&self, guild_id: u64) -> Vec<String> {
        let state_arc = self.get_or_create_state(guild_id).await;
        let removed_ids = state_arc.write().await.clear_queue_preserving_active();
        self.notify_state_changed(guild_id);
        removed_ids
    }

    pub async fn remove_target(
        &self,
        guild_id: u64,
        queue_id: Option<&str>,
        index: usize,
    ) -> Option<String> {
        let state_arc = self.get_or_create_state(guild_id).await;
        let removed = {
            let mut state = state_arc.write().await;
            if let Some(qid) = queue_id.filter(|s| !s.is_empty()) {
                state.remove_queue_item_by_id(qid)
            } else {
                state.remove_queue_item(index)
            }
        };
        self.notify_state_changed(guild_id);
        removed
    }

    pub async fn set_volume(&self, guild_id: u64, volume: i32) -> Result<(), BoxError> {
        let vol_f32 = (volume.clamp(0, 200) as f32) / 100.0;
        let state_arc = self.get_or_create_state(guild_id).await;
        let mut state = state_arc.write().await;
        state.volume = vol_f32;
        if let Some(h) = &state.track_handle {
            let _ = h.set_volume(vol_f32);
        }
        drop(state);
        self.notify_state_changed(guild_id);
        Ok(())
    }

    pub async fn set_loop(&self, guild_id: u64, loop_enabled: bool) -> Result<(), BoxError> {
        let state_arc = self.get_or_create_state(guild_id).await;
        state_arc.write().await.loop_enabled = loop_enabled;
        self.notify_state_changed(guild_id);
        Ok(())
    }
}
