use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex as StdMutex};
use reqwest::Client;
use serenity::all::{Cache, ChannelId, GuildId};
use songbird::Songbird;
use sqlx::SqlitePool;
use tokio::sync::{Mutex, Notify, RwLock};
use tracing::{error, info};
use crate::models::{PlaybackStatus, QueueStateResponse, VoiceListener};
use crate::voice::state::GuildMusicState;

#[derive(Copy, Clone)]
enum VoteKind {
    Skip,
    Pause,
    Resume,
    Stop,
}

impl VoteKind {
    fn label(self) -> &'static str {
        match self {
            VoteKind::Skip => "skip",
            VoteKind::Pause => "pause",
            VoteKind::Resume => "resume",
            VoteKind::Stop => "stop",
        }
    }

    fn bucket(self, state: &mut GuildMusicState) -> &mut HashSet<u64> {
        match self {
            VoteKind::Skip => &mut state.skip_votes,
            VoteKind::Pause => &mut state.pause_votes,
            VoteKind::Resume => &mut state.resume_votes,
            VoteKind::Stop => &mut state.stop_votes,
        }
    }
}

pub struct VoiceManager {
    pub(super) songbird: Arc<Songbird>,
    pub(super) cache: Arc<Cache>,
    states: Arc<RwLock<HashMap<u64, Arc<RwLock<GuildMusicState>>>>>,
    notifiers: StdMutex<HashMap<u64, Arc<Notify>>>,
    join_locks: StdMutex<HashMap<u64, Arc<Mutex<()>>>>,
    pub(super) http_client: Client,
    pub(super) db_pool: SqlitePool,
    default_volume: f32,
}

impl VoiceManager {
    pub fn new(
        songbird: Arc<Songbird>,
        cache: Arc<Cache>,
        db_pool: SqlitePool,
        default_volume: f32,
    ) -> Self {
        Self {
            songbird,
            cache,
            states: Arc::new(RwLock::new(HashMap::new())),
            notifiers: StdMutex::new(HashMap::new()),
            join_locks: StdMutex::new(HashMap::new()),
            http_client: Client::builder()
                .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36")
                .build()
                .unwrap_or_default(),
            db_pool,
            default_volume,
        }
    }

    pub fn subscribe_notify(&self, guild_id: u64) -> Arc<Notify> {
        let mut map = self.notifiers.lock().expect("voice notifiers mutex poisoned");
        map.entry(guild_id)
            .or_insert_with(|| Arc::new(Notify::new()))
            .clone()
    }

    pub fn notify_state_changed(&self, guild_id: u64) {
        let notifier = {
            let map = self.notifiers.lock().expect("voice notifiers mutex poisoned");
            map.get(&guild_id).cloned()
        };
        if let Some(n) = notifier {
            n.notify_waiters();
        }
    }

    pub fn get_join_lock(&self, guild_id: u64) -> Arc<Mutex<()>> {
        let mut map = self.join_locks.lock().expect("voice join locks mutex poisoned");
        map.entry(guild_id)
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    pub async fn get_or_create_state(&self, guild_id: u64) -> Arc<RwLock<GuildMusicState>> {
        let mut states = self.states.write().await;
        states
            .entry(guild_id)
            .or_insert_with(|| Arc::new(RwLock::new(GuildMusicState::new(guild_id, self.default_volume))))
            .clone()
    }

    async fn connect_songbird_channel(
        &self,
        guild_id: u64,
        channel_id: u64,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        info!("[Voice] Joining guild {} channel {}", guild_id, channel_id);
        match self
            .songbird
            .join(GuildId::new(guild_id), ChannelId::new(channel_id))
            .await
        {
            Ok(_) => {
                info!("[Voice] Successfully joined guild {} channel {}", guild_id, channel_id);
                Ok(())
            }
            Err(e) => {
                error!(
                    "[Voice] Join channel failed for guild {} channel {}: {}",
                    guild_id, channel_id, e
                );
                Err(Box::new(e))
            }
        }
    }

    pub async fn join_channel(
        self: &Arc<Self>,
        guild_id: u64,
        channel_id: u64,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.connect_songbird_channel(guild_id, channel_id).await?;

        let state_arc = self.get_or_create_state(guild_id).await;
        let should_start = {
            let mut state = state_arc.write().await;
            state.channel_id = Some(channel_id);
            state.transition_to(PlaybackStatus::Idle, "joined voice channel");
            !state.is_playing()
                && state.track_handle.is_none()
                && (state.current_song.is_some() || !state.queue.is_empty())
        };

        if should_start {
            info!("[Voice] Pending queue detected, triggering playback upon channel join");
            self.play_current(guild_id).await?;
        }
        self.notify_state_changed(guild_id);

        Ok(())
    }

    pub async fn leave_channel(
        &self,
        guild_id: u64,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        info!("[Voice] Leaving guild {}", guild_id);
        self.stop(guild_id).await?;
        let gid = GuildId::new(guild_id);
        let _ = self.songbird.leave(gid).await;
        let _ = self.songbird.remove(gid).await;
        let state_arc = self.get_or_create_state(guild_id).await;
        let mut state = state_arc.write().await;
        state.transition_to(PlaybackStatus::Disconnected, "left voice channel");
        state.channel_id = None;
        state.track_handle = None;
        state.current_song = None;
        state.queue.clear();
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

    pub async fn is_connected(&self, guild_id: u64) -> bool {
        if let Some(call_lock) = self.songbird.get(GuildId::new(guild_id)) {
            let call = call_lock.lock().await;
            call.current_channel().is_some()
        } else {
            false
        }
    }

    pub fn get_voice_participants(&self, guild_id: u64, channel_id: Option<u64>) -> Vec<u64> {
        let Some(cid) = channel_id else {
            return Vec::new();
        };
        let target_chan = ChannelId::new(cid);
        let Some(guild) = self.cache.guild(GuildId::new(guild_id)) else {
            return Vec::new();
        };

        let bot_id = self.cache.current_user().id;
        let mut participants = Vec::new();
        for (uid, vs) in &guild.voice_states {
            if vs.channel_id != Some(target_chan) || *uid == bot_id {
                continue;
            }
            let is_bot = vs
                .member
                .as_ref()
                .or_else(|| guild.members.get(uid))
                .map(|m| m.user.bot)
                .unwrap_or(false);
            if !is_bot {
                participants.push(uid.get());
            }
        }
        participants
    }

    pub fn get_voice_listener_details(
        &self,
        guild_id: u64,
        channel_id: Option<u64>,
    ) -> (Option<String>, Vec<VoiceListener>) {
        let Some(cid) = channel_id else {
            return (None, Vec::new());
        };
        let target_chan = ChannelId::new(cid);
        let Some(guild) = self.cache.guild(GuildId::new(guild_id)) else {
            return (None, Vec::new());
        };

        let channel_name = guild.channels.get(&target_chan).map(|ch| ch.name.clone());
        let bot_id = self.cache.current_user().id;
        let mut listeners = Vec::new();
        for (uid, vs) in &guild.voice_states {
            if vs.channel_id != Some(target_chan) || *uid == bot_id {
                continue;
            }
            let member = vs.member.as_ref().or_else(|| guild.members.get(uid));
            if member.map(|m| m.user.bot).unwrap_or(false) {
                continue;
            }
            let name = member
                .and_then(|m| m.nick.clone().or_else(|| m.user.global_name.clone()).or_else(|| Some(m.user.name.clone())))
                .unwrap_or_else(|| "Listener".to_string());
            let avatar = member
                .and_then(|m| m.user.avatar.map(|a| format!("https://cdn.discordapp.com/avatars/{}/{}.png?size=64", uid, a)));
            listeners.push(VoiceListener {
                id: uid.to_string(),
                name,
                avatar,
            });
        }
        listeners.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
        (channel_name, listeners)
    }

    pub fn calculate_required_votes(&self, participant_count: usize) -> u32 {
        if participant_count == 0 {
            return 1;
        }
        let base_required = (participant_count as f64 * 0.5).floor() as u32 + 1;
        base_required.max(1).min(participant_count as u32)
    }

    pub async fn get_active_channel_id(&self, guild_id: u64) -> Option<u64> {
        if let Some(guild) = self.cache.guild(GuildId::new(guild_id)) {
            let bot_id = self.cache.current_user().id;
            if let Some(cid) = guild.voice_states.get(&bot_id).and_then(|vs| vs.channel_id) {
                return Some(cid.get());
            }
        }
        let state_arc = self.get_or_create_state(guild_id).await;
        let state = state_arc.read().await;
        state.channel_id
    }

    pub async fn get_queue_state(&self, guild_id: u64) -> QueueStateResponse {
        let channel_id = self.get_active_channel_id(guild_id).await;
        let (bot_channel_name, listeners) = self.get_voice_listener_details(guild_id, channel_id);
        let req_votes = self.calculate_required_votes(listeners.len());
        let connected = self.is_connected(guild_id).await;

        let state_arc = self.get_or_create_state(guild_id).await;
        let snapshot = state_arc.read().await.snapshot_for_response();
        GuildMusicState::build_response(snapshot, connected, req_votes, bot_channel_name, listeners).await
    }

    async fn cast_vote(&self, guild_id: u64, user_id: u64, kind: VoteKind) -> (bool, u32, u32) {
        let channel_id = self.get_active_channel_id(guild_id).await;
        let participants = self.get_voice_participants(guild_id, channel_id);
        let req = self.calculate_required_votes(participants.len());

        let state_arc = self.get_or_create_state(guild_id).await;
        let mut state = state_arc.write().await;
        let votes = kind.bucket(&mut state);

        if !participants.is_empty() {
            votes.retain(|id| participants.contains(id));
        }

        if votes.remove(&user_id) {
            let count = votes.len() as u32;
            info!(
                "[Vote] Guild {}: User {} removed {} vote ({}/{})",
                guild_id,
                user_id,
                kind.label(),
                count,
                req
            );
            return (false, count, req);
        }

        votes.insert(user_id);
        let count = votes.len() as u32;
        info!(
            "[Vote] Guild {}: User {} voted to {} ({}/{})",
            guild_id,
            user_id,
            kind.label(),
            count,
            req
        );
        if count >= req {
            votes.clear();
            drop(state);
            self.notify_state_changed(guild_id);
            (true, count, req)
        } else {
            drop(state);
            self.notify_state_changed(guild_id);
            (false, count, req)
        }
    }

    pub async fn vote_skip(&self, guild_id: u64, user_id: u64) -> (bool, u32, u32) {
        self.cast_vote(guild_id, user_id, VoteKind::Skip).await
    }

    pub async fn vote_pause(&self, guild_id: u64, user_id: u64) -> (bool, u32, u32) {
        self.cast_vote(guild_id, user_id, VoteKind::Pause).await
    }

    pub async fn vote_resume(&self, guild_id: u64, user_id: u64) -> (bool, u32, u32) {
        self.cast_vote(guild_id, user_id, VoteKind::Resume).await
    }

    pub async fn vote_stop(&self, guild_id: u64, user_id: u64) -> (bool, u32, u32) {
        self.cast_vote(guild_id, user_id, VoteKind::Stop).await
    }
}
