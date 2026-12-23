use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum SongStatus {
    Pending,
    Loading,
    #[default]
    Ready,
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Song {
    pub url: String,
    pub title: String,
    pub artist: Option<String>,
    pub thumbnail: Option<String>,
    pub duration: f64,
    #[serde(default)]
    pub status: SongStatus,
    #[serde(default)]
    pub requester_id: Option<String>,
    #[serde(default)]
    pub requester_name: Option<String>,
    #[serde(default)]
    pub requester_avatar: Option<String>,
    #[serde(default)]
    pub requester_handle: Option<String>,
    #[serde(default)]
    pub queue_id: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(skip)]
    pub stream_url: Option<String>,
    #[serde(skip)]
    pub stream_user_agent: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum PlaybackStatus {
    Disconnected,
    Idle,
    Loading,
    Playing,
    Paused,
}

impl Default for PlaybackStatus {
    fn default() -> Self {
        PlaybackStatus::Disconnected
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PlaybackTransportFlags {
    pub is_playing: bool,
    pub is_paused: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AiAutoQueueState {
    #[serde(default)]
    pub ai_auto_enabled: bool,
    #[serde(default)]
    pub ai_prompt: String,
    #[serde(default)]
    pub ai_set_by_name: Option<String>,
    #[serde(default)]
    pub ai_set_by_avatar: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueueStateResponse {
    pub status: PlaybackStatus,
    pub queue: Vec<Song>,
    pub current: Option<Song>,
    pub queue_index: i32,
    pub volume: i32,
    #[serde(rename = "loop")]
    pub loop_enabled: bool,
    #[serde(flatten)]
    pub transport: PlaybackTransportFlags,
    pub bot_connected: bool,
    pub position: f64,
    pub skip_votes: u32,
    pub skip_votes_required: u32,
    pub pause_votes: u32,
    pub pause_votes_required: u32,
    pub resume_votes: u32,
    pub resume_votes_required: u32,
    pub stop_votes: u32,
    pub stop_votes_required: u32,
    #[serde(flatten)]
    pub ai_auto: AiAutoQueueState,
    #[serde(default)]
    pub playback_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AddSongRequest {
    pub url: String,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub thumbnail: Option<String>,
    pub duration: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AIBatchConfirmRequest {
    pub songs: Vec<AddSongRequest>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VolumeRequest {
    pub volume: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexRequest {
    #[serde(default)]
    pub index: i32,
    #[serde(default)]
    pub queue_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlaylistPreviewRequest {
    pub url: String,
    #[serde(default)]
    pub offset: Option<usize>,
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlaylistTrackItem {
    pub index: i32,
    pub id: String,
    pub title: String,
    pub artist: String,
    pub duration: f64,
    pub url: String,
    pub thumbnail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlaylistPreviewResponse {
    pub title: String,
    pub uploader: String,
    pub thumbnail: String,
    pub total_tracks: usize,
    #[serde(default)]
    pub offset: usize,
    #[serde(default)]
    pub has_more: bool,
    pub tracks: Vec<PlaylistTrackItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AddPlaylistRequest {
    pub url: Option<String>,
    pub title: Option<String>,
    pub start_index: Option<i32>,
    pub end_index: Option<i32>,
    pub tracks: Option<Vec<AddSongRequest>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContributeKeyRequest {
    pub api_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AISearchRequest {
    pub prompt: String,
    #[serde(default = "default_ai_count")]
    pub count: i32,
    #[serde(default = "default_ai_threshold")]
    pub threshold: i32,
}

fn default_ai_count() -> i32 { 5 }
fn default_ai_threshold() -> i32 { 2 }

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AIAutoQueueConfig {
    pub enabled: bool,
    pub prompt: String,
    #[serde(default = "default_ai_count")]
    pub count: i32,
    #[serde(default = "default_ai_threshold")]
    pub threshold: i32,
    pub set_by_name: Option<String>,
    pub set_by_avatar: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GeminiKeyInfo {
    pub id: i64,
    pub masked_key: String,
    pub added_by_user_id: String,
    pub added_by_username: String,
    pub added_by_avatar: Option<String>,
    pub added_at: f64,
    pub is_active: bool,
    pub status: String,
    pub status_message: String,
    pub cooldown_remaining_seconds: f64,
    pub total_uses: i64,
    pub last_used_at: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GuildSession {
    pub id: String,
    pub name: String,
    pub icon: Option<String>,
    pub channel_id: Option<String>,
    pub channel_name: Option<String>,
    pub bot_connected: bool,
    pub is_admin: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerMember {
    pub id: String,
    pub name: String,
    pub avatar: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerChannel {
    pub id: String,
    pub name: String,
    pub r#type: String, // "voice" | "stage"
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduleEventLocation {
    pub kind: String, // 'discord' | 'address' | 'link'
    #[serde(rename = "channelId")]
    pub channel_id: Option<String>,
    #[serde(rename = "channelName")]
    pub channel_name: Option<String>,
    pub address: Option<String>,
    pub url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduleEventLink {
    pub label: String,
    pub url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduleEventRecurrence {
    pub freq: String, // 'daily' | 'weekly' | 'monthly'
    pub interval: i32,
    pub weekdays: Option<Vec<i32>>,
    pub until: Option<String>,
    pub count: Option<i32>,
}

fn default_duration() -> i32 {
    60
}

fn default_true() -> bool {
    true
}

fn default_empty_json() -> serde_json::Value {
    serde_json::json!({})
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduleEvent {
    #[serde(default)]
    pub id: String,
    #[serde(default, rename = "guildId")]
    pub guild_id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub description: String,
    pub category: Option<String>,
    #[serde(default)]
    pub start: String,
    #[serde(default = "default_duration", rename = "durationMinutes")]
    pub duration_minutes: i32,
    pub recurrence: Option<ScheduleEventRecurrence>,
    pub location: Option<ScheduleEventLocation>,
    #[serde(rename = "imageUrl")]
    pub image_url: Option<String>,
    #[serde(default)]
    pub links: Vec<ScheduleEventLink>,
    #[serde(default, rename = "organizerId")]
    pub organizer_id: String,
    #[serde(rename = "organizerName")]
    pub organizer_name: Option<String>,
    #[serde(rename = "organizerAvatar")]
    pub organizer_avatar: Option<String>,
    #[serde(default = "default_true", rename = "inviteEveryone")]
    pub invite_everyone: bool,
    #[serde(default, rename = "inviteeIds")]
    pub invitee_ids: Vec<String>,
    #[serde(default = "default_empty_json", rename = "seriesResponses")]
    pub series_responses: serde_json::Value,
    #[serde(default = "default_empty_json", rename = "occurrenceResponses")]
    pub occurrence_responses: serde_json::Value,
    #[serde(default, rename = "cancelledOccurrences")]
    pub cancelled_occurrences: Vec<String>,
    #[serde(rename = "createdAt")]
    pub created_at: Option<f64>,
    #[serde(rename = "updatedAt")]
    pub updated_at: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscordUser {
    pub id: String,
    pub username: String,
    pub discriminator: Option<String>,
    pub global_name: Option<String>,
    pub avatar: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscordGuild {
    pub id: String,
    pub name: String,
    pub icon: Option<String>,
    pub owner: Option<bool>,
    pub permissions: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserSession {
    pub session_id: String,
    pub user: DiscordUser,
    pub guilds: Vec<DiscordGuild>,
    pub access_token: String,
    pub created_at: f64,
    pub expires_at: f64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn song_skips_internal_stream_fields_in_json() {
        let song = Song {
            url: "https://www.youtube.com/watch?v=XUrmskUYoas".to_string(),
            title: "MADEAWISH".to_string(),
            artist: Some("Artist".to_string()),
            thumbnail: None,
            duration: 95.0,
            status: SongStatus::Ready,
            requester_id: None,
            requester_name: None,
            requester_avatar: None,
            requester_handle: None,
            queue_id: None,
            error: None,
            stream_url: Some("https://rr1---sn.googlevideo.com/secret-token".to_string()),
            stream_user_agent: Some("Mozilla/5.0".to_string()),
        };

        let json_str = serde_json::to_string(&song).expect("serialize Song");
        assert!(!json_str.contains("stream_url"));
        assert!(!json_str.contains("googlevideo.com"));
        assert!(!json_str.contains("stream_user_agent"));

        let decoded: Song = serde_json::from_str(&json_str).expect("deserialize Song");
        assert_eq!(decoded.title, "MADEAWISH");
        assert!(decoded.stream_url.is_none());
        assert!(decoded.stream_user_agent.is_none());
    }

    #[test]
    fn queue_state_response_preserves_flat_json_wire_contract() {
        let resp = QueueStateResponse {
            status: PlaybackStatus::Playing,
            queue: vec![],
            current: None,
            queue_index: -1,
            volume: 80,
            loop_enabled: true,
            transport: PlaybackTransportFlags {
                is_playing: true,
                is_paused: false,
            },
            bot_connected: true,
            position: 12.5,
            skip_votes: 1,
            skip_votes_required: 2,
            pause_votes: 0,
            pause_votes_required: 2,
            resume_votes: 0,
            resume_votes_required: 2,
            stop_votes: 0,
            stop_votes_required: 2,
            ai_auto: AiAutoQueueState {
                ai_auto_enabled: true,
                ai_prompt: "lofi".to_string(),
                ai_set_by_name: Some("Alice".to_string()),
                ai_set_by_avatar: None,
            },
            playback_error: None,
        };
        let val = serde_json::to_value(&resp).expect("serialize QueueStateResponse");
        assert_eq!(val["status"], "playing");
        assert_eq!(val["loop"], true);
        assert_eq!(val["is_playing"], true);
        assert_eq!(val["is_paused"], false);
        assert_eq!(val["bot_connected"], true);
        assert_eq!(val["ai_auto_enabled"], true);
        assert_eq!(val["ai_prompt"], "lofi");
        assert_eq!(val["ai_set_by_name"], "Alice");

        let decoded: QueueStateResponse = serde_json::from_value(val).expect("deserialize");
        assert!(decoded.transport.is_playing);
        assert!(!decoded.transport.is_paused);
        assert!(decoded.ai_auto.ai_auto_enabled);
    }
}
