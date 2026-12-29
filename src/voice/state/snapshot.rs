use songbird::tracks::{PlayMode, TrackHandle};

use crate::models::{
    AiAutoQueueState, PlaybackStatus, PlaybackTransportFlags, QueueStateResponse, Song,
};

use super::GuildMusicState;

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
            PlaybackStatus::Disconnected => PlaybackStatus::Disconnected,
            PlaybackStatus::Idle => PlaybackStatus::Idle,
            PlaybackStatus::Loading => PlaybackStatus::Loading,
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

    let resolved = if matches!(info.playing, PlayMode::Play) {
        PlaybackStatus::Playing
    } else if matches!(info.playing, PlayMode::Pause) {
        PlaybackStatus::Paused
    } else if matches!(info.playing, PlayMode::Stop | PlayMode::End)
        && status != PlaybackStatus::Loading
    {
        PlaybackStatus::Idle
    } else {
        status
    };
    (resolved, info.position.as_secs_f64())
}

impl GuildMusicState {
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

    pub async fn build_response(
        mut snapshot: QueueResponseSnapshot,
        bot_connected: bool,
        required_votes: u32,
        bot_channel_name: Option<String>,
        listeners: Vec<crate::models::VoiceListener>,
    ) -> QueueStateResponse {
        let (effective_status, position) = resolve_snapshot_live_status(
            snapshot.status,
            snapshot.track_handle.as_ref(),
            bot_connected,
        )
        .await;
        let is_playing = effective_status == PlaybackStatus::Playing;
        let is_paused = effective_status == PlaybackStatus::Paused;

        for song in &mut snapshot.queue {
            normalize_song(song);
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
            normalize_song(song);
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
            theme: None,
        }
    }
}
