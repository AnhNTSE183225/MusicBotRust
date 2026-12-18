use std::collections::HashSet;
use std::sync::Arc;
use serenity::all::{
    ChannelId, ChannelType, Colour, CreateAllowedMentions, CreateEmbed, CreateEmbedFooter,
    CreateMessage, GuildId, Http, UserId,
};
use sqlx::SqlitePool;
use tokio::time::{sleep, Duration};
use tracing::{info, warn};

use crate::db;
use crate::models::ScheduleEvent;

pub struct ScheduleService {
    pool: SqlitePool,
    http: Arc<Http>,
    frontend_url: String,
}

impl ScheduleService {
    pub fn new(pool: SqlitePool, http: Arc<Http>, frontend_url: String) -> Self {
        Self {
            pool,
            http,
            frontend_url: frontend_url.trim_end_matches('/').to_string(),
        }
    }

    pub fn start_background_loop(self: Arc<Self>) {
        tokio::spawn(async move {
            loop {
                if let Err(e) = self.check_upcoming_reminders().await {
                    warn!("[Schedule] Error checking reminders: {}", e);
                }
                sleep(Duration::from_secs(30)).await;
            }
        });
    }

    async fn check_upcoming_reminders(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let events = db::get_all_active_schedule_events(&self.pool).await;
        let now = chrono::Utc::now();

        for ev in events {
            let Ok(start_dt) = chrono::DateTime::parse_from_rfc3339(&ev.start) else {
                continue;
            };
            let start_utc = start_dt.with_timezone(&chrono::Utc);
            let minutes = (start_utc - now).num_minutes();

            if minutes > 0 && minutes <= 15 && !db::is_occurrence_reminded(&self.pool, &ev.id, "base", "lead").await {
                self.send_reminder(&ev, &start_utc, "lead", 15).await;
                db::mark_occurrence_reminded(&self.pool, &ev.id, "base", "lead").await;
            }
            if (-2..=0).contains(&minutes) && !db::is_occurrence_reminded(&self.pool, &ev.id, "base", "start").await {
                self.send_reminder(&ev, &start_utc, "start", 0).await;
                db::mark_occurrence_reminded(&self.pool, &ev.id, "base", "start").await;
            }
        }

        Ok(())
    }

    fn event_url(&self, event: &ScheduleEvent) -> String {
        format!("{}/?tab=schedule&guild={}&event={}", self.frontend_url, event.guild_id, event.id)
    }

    async fn send_dm_to_user(&self, uid_str: &str, content: &str, embed: CreateEmbed) -> bool {
        let Ok(uid_u64) = uid_str.parse::<u64>() else {
            return false;
        };
        let msg = CreateMessage::new().content(content).embed(embed);
        match UserId::new(uid_u64).create_dm_channel(&self.http).await {
            Ok(dm) => match dm.send_message(&self.http, msg).await {
                Ok(_) => true,
                Err(e) => {
                    warn!("[Schedule] Could not send event DM to {}: {}", uid_str, e);
                    false
                }
            },
            Err(e) => {
                warn!("[Schedule] Could not create DM channel for {}: {}", uid_str, e);
                false
            }
        }
    }

    async fn send_dm_batch(
        &self,
        recipient_ids: &[String],
        skip_user_id: Option<&str>,
        content: &str,
        embed: &CreateEmbed,
    ) -> usize {
        let mut sent = 0;
        for uid_str in recipient_ids {
            if skip_user_id == Some(uid_str.as_str()) {
                continue;
            }
            if self.send_dm_to_user(uid_str, content, embed.clone()).await {
                sent += 1;
            }
        }
        sent
    }

    async fn post_to_guild_channel(
        &self,
        gid: GuildId,
        preferred_type: &str,
        content: &str,
        embed: CreateEmbed,
    ) -> bool {
        let Some(target_cid) = self.find_schedule_target_channel(gid, preferred_type).await else {
            warn!("[Schedule] No suitable text channel found in guild {}", gid);
            return false;
        };
        let allowed_mentions = CreateAllowedMentions::new().everyone(false).all_users(true);
        let msg = CreateMessage::new()
            .content(content)
            .embed(embed)
            .allowed_mentions(allowed_mentions);
        match target_cid.send_message(&self.http, msg).await {
            Ok(_) => {
                info!("[Schedule] Posted schedule message to channel {}", target_cid);
                true
            }
            Err(e) => {
                warn!("[Schedule] Failed to send schedule message to channel {}: {}", target_cid, e);
                false
            }
        }
    }

    pub async fn send_event_invitations(
        &self,
        event: &ScheduleEvent,
        recipient_ids: Option<&[String]>,
    ) -> usize {
        let Ok(gid_u64) = event.guild_id.parse::<u64>() else {
            return 0;
        };

        let event_url = self.event_url(event);
        let embed = self.build_event_invite_embed(event, &event_url);
        let organizer_mention = if !event.organizer_id.is_empty() {
            format!("<@{}>", event.organizer_id)
        } else {
            event.organizer_name.clone().unwrap_or_else(|| "Someone".to_string())
        };
        let event_title = if event.title.is_empty() { "Scheduled Event" } else { &event.title };
        let content = format!(
            "{} invited you to an event: **{}**\nAccept or view details: {}",
            organizer_mention, event_title, event_url
        );

        if let Some(recipients) = recipient_ids {
            return self
                .send_dm_batch(recipients, Some(&event.organizer_id), &content, &embed)
                .await;
        }

        if event.invite_everyone {
            return usize::from(
                self.post_to_guild_channel(GuildId::new(gid_u64), "event", &content, embed)
                    .await,
            );
        }

        let sent = self
            .send_dm_batch(&event.invitee_ids, Some(&event.organizer_id), &content, &embed)
            .await;
        info!("[Schedule] Sent {} event invite DMs for {}", sent, event.id);
        sent
    }

    fn find_added_invitees(old_event: &ScheduleEvent, updated_event: &ScheduleEvent) -> Vec<String> {
        if updated_event.invite_everyone {
            return Vec::new();
        }
        let old_invitees: HashSet<&str> = if old_event.invite_everyone {
            HashSet::new()
        } else {
            old_event.invitee_ids.iter().map(|s| s.as_str()).collect()
        };
        updated_event
            .invitee_ids
            .iter()
            .filter(|uid| !old_invitees.contains(uid.as_str()) && uid.as_str() != updated_event.organizer_id.as_str())
            .cloned()
            .collect()
    }

    fn has_timing_changed(old_event: &ScheduleEvent, updated_event: &ScheduleEvent) -> bool {
        old_event.start != updated_event.start
            || old_event.duration_minutes != updated_event.duration_minutes
            || serde_json::to_string(&old_event.recurrence).unwrap_or_default()
                != serde_json::to_string(&updated_event.recurrence).unwrap_or_default()
    }

    fn collect_reschedule_recipients(
        updated_event: &ScheduleEvent,
        added_invitee_ids: &[String],
        editor_id: Option<&str>,
    ) -> Vec<String> {
        let added_set: HashSet<&str> = added_invitee_ids.iter().map(|s| s.as_str()).collect();
        let mut recipients: Vec<String> = updated_event
            .invitee_ids
            .iter()
            .filter(|uid| !added_set.contains(uid.as_str()) && editor_id != Some(uid.as_str()))
            .cloned()
            .collect();

        if !updated_event.organizer_id.is_empty()
            && editor_id != Some(updated_event.organizer_id.as_str())
            && !recipients.iter().any(|uid| uid == &updated_event.organizer_id)
        {
            recipients.push(updated_event.organizer_id.clone());
        }
        recipients
    }

    pub async fn send_event_update_notifications(
        &self,
        old_event: &ScheduleEvent,
        updated_event: &ScheduleEvent,
        editor_id: Option<&str>,
    ) -> usize {
        let added_invitee_ids = Self::find_added_invitees(old_event, updated_event);
        let mut sent_count = if added_invitee_ids.is_empty() {
            0
        } else {
            self.send_event_invitations(updated_event, Some(&added_invitee_ids)).await
        };

        if !Self::has_timing_changed(old_event, updated_event) {
            return sent_count;
        }

        db::clear_event_reminders(&self.pool, &updated_event.id).await;
        let Ok(gid_u64) = updated_event.guild_id.parse::<u64>() else {
            return sent_count;
        };

        let event_url = self.event_url(updated_event);
        let embed = self.build_event_update_embed(updated_event, &event_url, Some(&old_event.start));
        let event_title = if updated_event.title.is_empty() { "Scheduled Event" } else { &updated_event.title };

        if updated_event.invite_everyone {
            let dt_str = chrono::DateTime::parse_from_rfc3339(&updated_event.start)
                .map(|dt| format!("\nNew time: <t:{}:F> (<t:{}:R>)", dt.timestamp(), dt.timestamp()))
                .unwrap_or_default();
            let content = format!(
                "📢 The event **{}** has been rescheduled!{}\nAccept or view details: {}",
                event_title, dt_str, event_url
            );
            if self.post_to_guild_channel(GuildId::new(gid_u64), "event", &content, embed).await {
                sent_count += 1;
            }
            return sent_count;
        }

        let recipients = Self::collect_reschedule_recipients(updated_event, &added_invitee_ids, editor_id);
        let content = format!(
            "📢 The event **{}** has been rescheduled.\nCheck new time & details: {}",
            event_title, event_url
        );
        sent_count + self.send_dm_batch(&recipients, None, &content, &embed).await
    }

    async fn send_reminder(
        &self,
        event: &ScheduleEvent,
        start_dt: &chrono::DateTime<chrono::Utc>,
        r_type: &str,
        lead_mins: i64,
    ) {
        let Ok(gid_u64) = event.guild_id.parse::<u64>() else {
            return;
        };
        let event_url = self.event_url(event);
        let embed = self.build_reminder_embed(event, start_dt, r_type, lead_mins);

        if event.invite_everyone {
            let channel_content = if r_type == "start" {
                "🎉 **Event starting now!**".to_string()
            } else {
                format!("📢 **Upcoming Event in {} minutes!**", lead_mins)
            };
            let _ = self
                .post_to_guild_channel(GuildId::new(gid_u64), "announcement", &channel_content, embed)
                .await;
            return;
        }

        let dm_content = if r_type == "start" {
            format!("🎉 **Starting Now**: Your scheduled event '{}' is starting right now!\nJoin: {}", event.title, event_url)
        } else {
            format!("⏰ **Reminder**: Your scheduled event '{}' starts in {} minutes!\nDetails: {}", event.title, lead_mins, event_url)
        };

        let mut recipients = HashSet::new();
        if !event.organizer_id.is_empty() {
            recipients.insert(event.organizer_id.clone());
        }
        recipients.extend(event.invitee_ids.iter().cloned());

        let active_recipients: Vec<String> = recipients
            .into_iter()
            .filter(|uid| {
                let series_declined = event.series_responses.get(uid).and_then(|v| v.as_str()) == Some("declined");
                let occ_declined = event
                    .occurrence_responses
                    .get("base")
                    .and_then(|o| o.get(uid))
                    .and_then(|v| v.as_str())
                    == Some("declined");
                !series_declined && !occ_declined
            })
            .collect();
        let _ = self.send_dm_batch(&active_recipients, None, &dm_content, &embed).await;
    }

    async fn find_schedule_target_channel(&self, gid: GuildId, preferred_channel_type: &str) -> Option<ChannelId> {
        let channels = match self.http.get_channels(gid).await {
            Ok(c) => c,
            Err(e) => {
                warn!("[Schedule] Failed to fetch channels for guild {}: {}", gid, e);
                return None;
            }
        };

        let candidate_names = if preferred_channel_type == "announcement" {
            ["general", "event"]
        } else {
            ["event", "general"]
        };

        for name in candidate_names {
            for ch in &channels {
                if ch.kind == ChannelType::Text {
                    let n = ch.name.to_lowercase();
                    if n == name || n == format!("{}s", name) {
                        return Some(ch.id);
                    }
                }
            }
        }

        channels.iter().find(|ch| ch.kind == ChannelType::Text).map(|ch| ch.id)
    }

    fn apply_common_event_fields(
        &self,
        mut embed: CreateEmbed,
        event: &ScheduleEvent,
        event_url: &str,
        cta_label: &str,
        include_recurrence: bool,
    ) -> CreateEmbed {
        let emoji = self.get_category_emoji(event.category.as_deref());
        let category_cap = self.capitalize(event.category.as_deref().unwrap_or("other"));

        embed = embed
            .field("Duration", format!("{} mins", event.duration_minutes), true)
            .field("Category", format!("{} {}", emoji, category_cap), true);

        if let Some(loc) = &event.location {
            let loc_value = match loc.kind.as_str() {
                "discord" => loc.channel_id.as_ref().map(|cid| format!("🔊 <#{}>", cid)),
                "address" => loc.address.as_ref().map(|addr| format!("📍 {}", addr)),
                "link" => loc.url.as_ref().map(|u| format!("🔗 [Join Link]({})", u)),
                _ => None,
            };
            if let Some(val) = loc_value {
                embed = embed.field("Location", val, false);
            }
        }

        if include_recurrence {
            if let Some(rec) = &event.recurrence {
                if !rec.freq.is_empty() && rec.freq != "none" {
                    let freq_cap = self.capitalize(&rec.freq);
                    embed = embed.field("Recurrence", format!("🔄 Repeats {}", freq_cap), true);
                }
            }
        }

        embed = embed.field("RSVP & Details", format!("👉 [**{}**]({})", cta_label, event_url), false);

        if let Some(img) = &event.image_url {
            if !img.trim().is_empty() {
                embed = embed.image(img.trim());
            }
        }

        let organizer = event.organizer_name.as_deref().unwrap_or("Server Member");
        embed.footer(CreateEmbedFooter::new(format!("Organized by {}", organizer)))
    }

    fn format_start_field(raw: &str) -> String {
        if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(raw) {
            let unix_ts = dt.timestamp();
            format!("<t:{}:F> (<t:{}:R>)", unix_ts, unix_ts)
        } else {
            raw.to_string()
        }
    }

    fn build_event_invite_embed(&self, event: &ScheduleEvent, event_url: &str) -> CreateEmbed {
        let title = if event.title.is_empty() { "Scheduled Event" } else { &event.title };
        let emoji = self.get_category_emoji(event.category.as_deref());
        let desc = if event.description.is_empty() {
            "You have been invited to join this event!".to_string()
        } else {
            event.description.clone()
        };

        let embed = CreateEmbed::new()
            .title(format!("✉️ {} New Event Invitation: {}", emoji, title))
            .description(desc)
            .colour(Colour::from_rgb(114, 137, 218))
            .field("Start Time", Self::format_start_field(&event.start), true);

        self.apply_common_event_fields(embed, event, event_url, "Accept / View on MusicBỏTúi", true)
    }

    fn build_event_update_embed(
        &self,
        event: &ScheduleEvent,
        event_url: &str,
        old_start_str: Option<&str>,
    ) -> CreateEmbed {
        let title = if event.title.is_empty() { "Scheduled Event" } else { &event.title };
        let emoji = self.get_category_emoji(event.category.as_deref());
        let desc = if event.description.is_empty() {
            "The scheduled time for this event has been updated.".to_string()
        } else {
            event.description.clone()
        };

        let mut embed = CreateEmbed::new()
            .title(format!("🔄 {} Event Rescheduled: {}", emoji, title))
            .description(desc)
            .colour(Colour::from_rgb(255, 170, 0));

        if let Some(old_s) = old_start_str {
            let prev = chrono::DateTime::parse_from_rfc3339(old_s)
                .map(|dt| format!("<t:{}:F>", dt.timestamp()))
                .unwrap_or_else(|_| old_s.to_string());
            embed = embed.field("Previous Time", prev, true);
        }

        embed = embed.field("New Start Time", Self::format_start_field(&event.start), true);
        self.apply_common_event_fields(embed, event, event_url, "Accept / View on MusicBỏTúi", false)
    }

    fn build_reminder_embed(
        &self,
        event: &ScheduleEvent,
        start_dt: &chrono::DateTime<chrono::Utc>,
        r_type: &str,
        lead_mins: i64,
    ) -> CreateEmbed {
        let title = if event.title.is_empty() { "Scheduled Event" } else { &event.title };
        let emoji = self.get_category_emoji(event.category.as_deref());

        let (title_text, desc, colour) = if r_type == "start" {
            (
                format!("🎉 {} Starting Now: {}", emoji, title),
                if event.description.is_empty() {
                    "This event is starting right now!".to_string()
                } else {
                    event.description.clone()
                },
                Colour::from_rgb(46, 204, 113),
            )
        } else {
            (
                format!("⏰ {} Starting in {}m: {}", emoji, lead_mins, title),
                if event.description.is_empty() {
                    format!("This event will start in {} minutes!", lead_mins)
                } else {
                    event.description.clone()
                },
                Colour::from_rgb(52, 152, 219),
            )
        };

        let unix_ts = start_dt.timestamp();
        let embed = CreateEmbed::new()
            .title(title_text)
            .description(desc)
            .colour(colour)
            .field("Start Time", format!("<t:{}:F> (<t:{}:R>)", unix_ts, unix_ts), true);

        let event_url = self.event_url(event);
        self.apply_common_event_fields(embed, event, &event_url, "View on MusicBỏTúi", false)
    }

    fn get_category_emoji(&self, category: Option<&str>) -> &'static str {
        match category.unwrap_or("other") {
            "gaming" => "🎮",
            "food" => "🍴",
            "outdoor" => "📍",
            _ => "📅",
        }
    }

    fn capitalize(&self, s: &str) -> String {
        let mut chars = s.chars();
        match chars.next() {
            None => String::new(),
            Some(f) => f.to_uppercase().collect::<String>() + chars.as_str(),
        }
    }
}
