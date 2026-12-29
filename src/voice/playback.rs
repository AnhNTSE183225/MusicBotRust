mod controls;
mod prefetch;

use std::io::Read;
use std::sync::Arc;
use async_trait::async_trait;
use serenity::all::GuildId;
use songbird::events::{Event, EventContext, EventHandler, TrackEvent};
use tracing::{error, info, warn};

use crate::models::{PlaybackStatus, Song, SongStatus};
use crate::services::ingestion::IngestionSink;
use crate::voice::manager::VoiceManager;
use crate::voice::stream::open_audio_stream;

pub(super) type BoxError = Box<dyn std::error::Error + Send + Sync>;

impl VoiceManager {
    async fn start_or_prefetch_after_enqueue(
        self: &Arc<Self>,
        guild_id: u64,
        connected: bool,
        song_to_start: Option<Song>,
        context: &'static str,
    ) {
        if let Some(song) = song_to_start {
            let mgr = self.clone();
            tokio::spawn(async move {
                if let Err(e) = mgr.play_song_internal(guild_id, song).await {
                    warn!(
                        target: "musicbot::voice",
                        guild_id = guild_id,
                        "[Voice] Background playback start after {} failed: {}",
                        context,
                        e
                    );
                }
            });
        } else if connected {
            self.prefetch_next_track(guild_id).await;
        }
    }

    pub async fn enqueue_placeholder(
        self: &Arc<Self>,
        guild_id: u64,
        placeholder: Song,
    ) -> usize {
        let state_arc = self.get_or_create_state(guild_id).await;
        let position = {
            let mut state = state_arc.write().await;
            state.queue.push(placeholder);
            state.queue.len()
        };
        self.notify_state_changed(guild_id);
        position
    }

    pub async fn mark_song_loading(self: &Arc<Self>, guild_id: u64, queue_id: &str) {
        let state_arc = self.get_or_create_state(guild_id).await;
        let changed = {
            let mut state = state_arc.write().await;
            state.transition_song_status(queue_id, SongStatus::Loading, "extracting track metadata")
        };
        if changed {
            self.notify_state_changed(guild_id);
        }
    }

    pub async fn finalize_ingested_song(
        self: &Arc<Self>,
        guild_id: u64,
        queue_id: &str,
        result: Result<Song, String>,
    ) {
        let connected = self.is_connected(guild_id).await;
        let state_arc = self.get_or_create_state(guild_id).await;
        let (applied, song_to_start) = {
            let mut state = state_arc.write().await;
            let applied = state.apply_ingested_song(queue_id, result);
            let next = if applied && connected && state.should_auto_start_on_enqueue() {
                state.advance_next_track()
            } else {
                None
            };
            (applied, next)
        };

        if !applied {
            return;
        }
        self.notify_state_changed(guild_id);
        self.start_or_prefetch_after_enqueue(guild_id, connected, song_to_start, "ingestion")
            .await;
    }

    pub async fn record_playback_error(&self, guild_id: u64, message: impl Into<String>) {
        let state_arc = self.get_or_create_state(guild_id).await;
        {
            let mut state = state_arc.write().await;
            state.playback_error = Some(message.into());
        }
        self.notify_state_changed(guild_id);
    }

    pub async fn enqueue_batch(
        self: &Arc<Self>,
        guild_id: u64,
        songs: Vec<Song>,
    ) -> Result<usize, BoxError> {
        let count = songs.len();
        let connected = self.is_connected(guild_id).await;
        let state_arc = self.get_or_create_state(guild_id).await;
        let song_to_start = {
            let mut state = state_arc.write().await;
            state.queue.extend(songs);
            if connected && state.should_auto_start_on_enqueue() {
                state.advance_next_track()
            } else {
                None
            }
        };
        self.notify_state_changed(guild_id);
        self.start_or_prefetch_after_enqueue(guild_id, connected, song_to_start, "enqueue_batch")
            .await;
        Ok(count)
    }

    pub async fn play_current(self: &Arc<Self>, guild_id: u64) -> Result<(), BoxError> {
        let state_arc = self.get_or_create_state(guild_id).await;
        let song = state_arc.read().await.current_song.clone();

        match song {
            Some(s) => self.play_song_internal(guild_id, s).await,
            None => self.play_next(guild_id).await,
        }
    }

    pub async fn play_next(self: &Arc<Self>, guild_id: u64) -> Result<(), BoxError> {
        if !self.is_connected(guild_id).await {
            self.mark_disconnected(guild_id, "not connected to voice channel")
                .await;
            return Ok(());
        }

        let state_arc = self.get_or_create_state(guild_id).await;
        let next_song = state_arc.write().await.advance_next_track();
        self.notify_state_changed(guild_id);

        let Some(song) = next_song else {
            info!("[Voice] Queue ended or waiting for pending track in guild {}", guild_id);
            return Ok(());
        };

        self.play_song_internal(guild_id, song).await
    }

    async fn mark_disconnected(&self, guild_id: u64, reason: &str) {
        warn!("[Voice] Not connected to voice channel in guild {}", guild_id);
        let state_arc = self.get_or_create_state(guild_id).await;
        let mut state = state_arc.write().await;
        state.transition_to(PlaybackStatus::Disconnected, reason);
        state.track_handle = None;
        drop(state);
        self.notify_state_changed(guild_id);
    }

    async fn record_stream_failure(&self, guild_id: u64, song: &Song) -> BoxError {
        error!(
            target: "musicbot::voice",
            guild_id = guild_id,
            track = %song.title,
            url = %song.url,
            "[Voice] All stream client fallbacks yielded 0 bytes for '{}'",
            song.title
        );
        let reason =
            "All YouTube stream sources failed (video unavailable or blocked with HTTP 403).";
        let state_arc = self.get_or_create_state(guild_id).await;
        state_arc
            .write()
            .await
            .mark_current_track_failed(&song.title, reason);
        self.notify_state_changed(guild_id);
        format!("'{}' is unavailable or having issues: {}", song.title, reason).into()
    }

    async fn is_song_still_selected(&self, guild_id: u64, song: &Song) -> bool {
        let state_arc = self.get_or_create_state(guild_id).await;
        let state = state_arc.read().await;
        match &state.current_song {
            Some(curr) => {
                if let (Some(curr_id), Some(target_id)) = (&curr.queue_id, &song.queue_id) {
                    curr_id == target_id
                } else {
                    curr.url == song.url
                }
            }
            None => true,
        }
    }

    async fn attach_and_start_track(
        self: &Arc<Self>,
        guild_id: u64,
        song: &Song,
        handler_lock: Arc<tokio::sync::Mutex<songbird::Call>>,
        initial_bytes: Vec<u8>,
        container: songbird::input::ChildContainer,
    ) {
        let reader = std::io::Cursor::new(initial_bytes).chain(container);
        let raw_adapter = songbird::input::RawAdapter::new(
            symphonia::core::io::ReadOnlySource::new(reader),
            48000,
            2,
        );
        let input: songbird::input::Input = raw_adapter.into();

        let handle = handler_lock.lock().await.play_only_input(input);
        let state_arc = self.get_or_create_state(guild_id).await;
        let volume = state_arc.read().await.volume;
        let _ = handle.set_volume(volume);

        let notifier = TrackEndNotifier {
            manager: self.clone(),
            guild_id,
            track_uuid: handle.uuid(),
        };
        let _ = handle.add_event(Event::Track(TrackEvent::End), notifier);

        let mut state = state_arc.write().await;
        state.track_handle = Some(handle);
        state.clear_track_error();
        state.transition_to(
            PlaybackStatus::Playing,
            format!("playing track '{}'", song.title),
        );
        state.skip_votes.clear();
        state.pause_votes.clear();
        state.resume_votes.clear();
        drop(state);
        self.notify_state_changed(guild_id);
    }

    pub async fn play_song_internal(
        self: &Arc<Self>,
        guild_id: u64,
        song: Song,
    ) -> Result<(), BoxError> {
        let Some(handler_lock) = self.songbird.get(GuildId::new(guild_id)) else {
            self.mark_disconnected(guild_id, "voice handler missing")
                .await;
            return Ok(());
        };

        info!("[Voice] Playing track: '{}' ({})", song.title, song.url);
        let state_arc = self.get_or_create_state(guild_id).await;
        state_arc.write().await.transition_to(
            PlaybackStatus::Loading,
            format!("buffering stream for '{}'", song.title),
        );
        self.notify_state_changed(guild_id);

        let Some((initial_bytes, container)) = open_audio_stream(guild_id, &song).await? else {
            return Err(self.record_stream_failure(guild_id, &song).await);
        };

        if !self.is_song_still_selected(guild_id, &song).await {
            info!(
                "[Voice] Song changed while pre-buffering '{}', abandoning stream",
                song.title
            );
            return Ok(());
        }

        self.attach_and_start_track(guild_id, &song, handler_lock, initial_bytes, container)
            .await;
        self.prefetch_next_track(guild_id).await;
        self.check_autoqueue(guild_id).await;
        Ok(())
    }

    pub async fn handle_track_end(self: &Arc<Self>, guild_id: u64, track_uuid: uuid::Uuid) {
        let is_current_track = {
            let state_arc = self.get_or_create_state(guild_id).await;
            let state = state_arc.read().await;
            state.track_handle.as_ref().map(|h| h.uuid()) == Some(track_uuid)
        };

        if is_current_track {
            let _ = self.play_next(guild_id).await;
        } else {
            info!(
                "[Voice] Ignoring stale TrackEnd event for guild {} (track_uuid={})",
                guild_id, track_uuid
            );
        }
    }
}

pub struct VoiceManagerSink(pub Arc<VoiceManager>);

#[async_trait]
impl IngestionSink for VoiceManagerSink {
    async fn on_job_started(&self, guild_id: u64, queue_id: &str) {
        self.0.mark_song_loading(guild_id, queue_id).await;
    }

    async fn on_job_finished(&self, guild_id: u64, queue_id: &str, result: Result<Song, String>) {
        self.0.finalize_ingested_song(guild_id, queue_id, result).await;
    }
}

struct TrackEndNotifier {
    manager: Arc<VoiceManager>,
    guild_id: u64,
    track_uuid: uuid::Uuid,
}

#[async_trait]
impl EventHandler for TrackEndNotifier {
    async fn act(&self, ctx: &EventContext<'_>) -> Option<Event> {
        if let EventContext::Track(track_list) = ctx {
            for (state, _) in *track_list {
                info!(
                    "[Voice] Track ended for guild {}: playing={:?}, position={:?}",
                    self.guild_id, state.playing, state.position
                );
            }
            let mgr = self.manager.clone();
            let gid = self.guild_id;
            let tid = self.track_uuid;
            tokio::spawn(async move {
                mgr.handle_track_end(gid, tid).await;
            });
        }
        None
    }
}
