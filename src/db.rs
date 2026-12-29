use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};
use sqlx::{sqlite::SqlitePoolOptions, Row, SqlitePool};
use crate::models::{
    AIAutoQueueConfig, DiscordGuild, DiscordUser, GeminiKeyInfo, UserSession,
};

pub fn now_sec() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub fn mask_key(key: &str) -> String {
    let k = key.trim();
    if k.len() <= 12 {
        "****".to_string()
    } else {
        format!("{}...{}", &k[..8], &k[k.len() - 4..])
    }
}

async fn configure_pragmas(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query("PRAGMA journal_mode=WAL;").execute(pool).await?;
    sqlx::query("PRAGMA synchronous=NORMAL;").execute(pool).await?;
    sqlx::query("PRAGMA busy_timeout=10000;").execute(pool).await?;
    Ok(())
}

async fn create_tables(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS sessions (
            session_id TEXT PRIMARY KEY,
            user_id TEXT NOT NULL,
            username TEXT NOT NULL,
            user_data TEXT NOT NULL,
            guilds_data TEXT NOT NULL,
            access_token TEXT NOT NULL,
            created_at REAL NOT NULL,
            expires_at REAL NOT NULL,
            last_active REAL NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_sessions_expires_at ON sessions(expires_at);

        CREATE TABLE IF NOT EXISTS gemini_keys (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            api_key TEXT UNIQUE NOT NULL,
            added_by_user_id TEXT NOT NULL,
            added_by_username TEXT NOT NULL,
            added_by_avatar TEXT,
            added_at REAL NOT NULL,
            is_active INTEGER NOT NULL DEFAULT 1,
            status TEXT NOT NULL DEFAULT 'healthy',
            status_message TEXT DEFAULT '',
            cooldown_until REAL NOT NULL DEFAULT 0,
            total_uses INTEGER NOT NULL DEFAULT 0,
            last_used_at REAL NOT NULL DEFAULT 0
        );
        CREATE INDEX IF NOT EXISTS idx_gemini_keys_status ON gemini_keys(is_active, status, cooldown_until);

        CREATE TABLE IF NOT EXISTS guild_music_state (
            guild_id TEXT PRIMARY KEY,
            state_json TEXT NOT NULL,
            updated_at REAL NOT NULL
        );

        CREATE TABLE IF NOT EXISTS guild_autoqueue_config (
            guild_id TEXT PRIMARY KEY,
            prompt TEXT NOT NULL DEFAULT '',
            count INTEGER NOT NULL DEFAULT 5,
            threshold INTEGER NOT NULL DEFAULT 2,
            set_by_name TEXT,
            set_by_avatar TEXT,
            updated_at REAL NOT NULL
        );

        CREATE TABLE IF NOT EXISTS user_permissions (
            user_id TEXT NOT NULL,
            permission_type TEXT NOT NULL,
            added_at REAL NOT NULL,
            reason TEXT DEFAULT '',
            PRIMARY KEY (user_id, permission_type)
        );

        CREATE TABLE IF NOT EXISTS bot_settings (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL,
            updated_at REAL NOT NULL
        );
        "#,
    )
    .execute(pool)
    .await?;
    Ok(())
}

async fn import_gemini_keys_file(pool: &SqlitePool) {
    if !Path::new("data/gemini_keys.txt").exists() {
        return;
    }
    let Ok(keys_content) = fs::read_to_string("data/gemini_keys.txt") else {
        return;
    };
    let now = now_sec();
    for line in keys_content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let parts: Vec<&str> = trimmed.split('#').collect();
        let key = parts[0].trim();
        let user_id = parts.get(1).map(|s| s.trim()).unwrap_or("system");
        let user_name = parts.get(2).map(|s| s.trim()).unwrap_or("System Contributor");
        let _ = sqlx::query(
            r#"
            INSERT OR IGNORE INTO gemini_keys 
            (api_key, added_by_user_id, added_by_username, added_at, is_active, status)
            VALUES (?, ?, ?, ?, 1, 'healthy')
            "#,
        )
        .bind(key)
        .bind(user_id)
        .bind(user_name)
        .bind(now)
        .execute(pool)
        .await;
    }
}

pub async fn init_db(database_url: &str) -> Result<SqlitePool, sqlx::Error> {
    if let Ok(parent) = Path::new("data").canonicalize() {
        let _ = fs::create_dir_all(parent);
    } else {
        let _ = fs::create_dir_all("data");
    }

    let pool = SqlitePoolOptions::new()
        .max_connections(10)
        .connect(database_url)
        .await?;

    configure_pragmas(&pool).await?;
    create_tables(&pool).await?;
    import_gemini_keys_file(&pool).await;

    Ok(pool)
}

// ---------------------------------------------------------------------------
// Sessions
// ---------------------------------------------------------------------------

pub async fn save_session(
    pool: &SqlitePool,
    session_id: &str,
    user: &DiscordUser,
    guilds: &[DiscordGuild],
    access_token: &str,
) -> Result<(), sqlx::Error> {
    let now = now_sec();
    let expires = now + (30.0 * 86400.0);
    let user_json = serde_json::to_string(user).unwrap_or_default();
    let guilds_json = serde_json::to_string(guilds).unwrap_or_default();

    sqlx::query(
        r#"
        INSERT INTO sessions (session_id, user_id, username, user_data, guilds_data, access_token, created_at, expires_at, last_active)
        VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
        ON CONFLICT(session_id) DO UPDATE SET
            user_data = excluded.user_data,
            guilds_data = excluded.guilds_data,
            access_token = excluded.access_token,
            expires_at = excluded.expires_at,
            last_active = excluded.last_active
        "#,
    )
    .bind(session_id)
    .bind(&user.id)
    .bind(&user.username)
    .bind(user_json)
    .bind(guilds_json)
    .bind(access_token)
    .bind(now)
    .bind(expires)
    .bind(now)
    .execute(pool)
    .await?;

    Ok(())
}

pub async fn get_session(pool: &SqlitePool, session_id: &str) -> Option<UserSession> {
    let now = now_sec();
    let row = sqlx::query(
        "SELECT session_id, user_data, guilds_data, access_token, created_at, expires_at FROM sessions WHERE session_id = ? AND expires_at > ?",
    )
    .bind(session_id)
    .bind(now)
    .fetch_optional(pool)
    .await
    .ok()??;

    let user_data: String = row.get("user_data");
    let guilds_data: String = row.get("guilds_data");
    let user: DiscordUser = serde_json::from_str(&user_data).ok()?;
    let guilds: Vec<DiscordGuild> = serde_json::from_str(&guilds_data).unwrap_or_default();

    Some(UserSession {
        session_id: row.get("session_id"),
        user,
        guilds,
        access_token: row.get("access_token"),
        created_at: row.get("created_at"),
        expires_at: row.get("expires_at"),
    })
}

pub async fn delete_session(pool: &SqlitePool, session_id: &str) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM sessions WHERE session_id = ?")
        .bind(session_id)
        .execute(pool)
        .await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Gemini Keys
// ---------------------------------------------------------------------------

pub async fn get_all_gemini_keys_for_display(pool: &SqlitePool) -> Vec<GeminiKeyInfo> {
    let now = now_sec();
    let rows = sqlx::query(
        "SELECT id, api_key, added_by_user_id, added_by_username, added_by_avatar, added_at, is_active, status, status_message, cooldown_until, total_uses, last_used_at FROM gemini_keys ORDER BY id ASC",
    )
    .fetch_all(pool)
    .await
    .unwrap_or_default();

    rows.into_iter()
        .map(|r| {
            let raw_key: String = r.get("api_key");
            let cooldown_until: f64 = r.get("cooldown_until");
            let cooldown_rem = (cooldown_until - now).max(0.0);
            let is_active_int: i64 = r.get("is_active");

            GeminiKeyInfo {
                id: r.get("id"),
                masked_key: mask_key(&raw_key),
                added_by_user_id: r.get("added_by_user_id"),
                added_by_username: r.get("added_by_username"),
                added_by_avatar: r.get("added_by_avatar"),
                added_at: r.get("added_at"),
                is_active: is_active_int == 1,
                status: r.get("status"),
                status_message: r.get("status_message"),
                cooldown_remaining_seconds: cooldown_rem,
                total_uses: r.get("total_uses"),
                last_used_at: r.get("last_used_at"),
            }
        })
        .collect()
}

pub struct NewGeminiKey<'a> {
    pub api_key: &'a str,
    pub user_id: &'a str,
    pub username: &'a str,
    pub avatar: Option<&'a str>,
    pub status: &'a str,
    pub status_msg: &'a str,
    pub cooldown_secs: f64,
    pub is_active: bool,
}

pub async fn add_gemini_key(
    pool: &SqlitePool,
    entry: NewGeminiKey<'_>,
) -> Result<i64, sqlx::Error> {
    let now = now_sec();
    let cooldown_until = if entry.cooldown_secs > 0.0 {
        now + entry.cooldown_secs
    } else {
        0.0
    };

    let res = sqlx::query(
        r#"
        INSERT INTO gemini_keys (api_key, added_by_user_id, added_by_username, added_by_avatar, added_at, is_active, status, status_message, cooldown_until)
        VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
        ON CONFLICT(api_key) DO UPDATE SET
            status = excluded.status,
            status_message = excluded.status_message,
            cooldown_until = excluded.cooldown_until,
            is_active = excluded.is_active
        "#,
    )
    .bind(entry.api_key)
    .bind(entry.user_id)
    .bind(entry.username)
    .bind(entry.avatar)
    .bind(now)
    .bind(if entry.is_active { 1 } else { 0 })
    .bind(entry.status)
    .bind(entry.status_msg)
    .bind(cooldown_until)
    .execute(pool)
    .await?;

    Ok(res.last_insert_rowid())
}

pub async fn delete_gemini_key(pool: &SqlitePool, key_id: i64) -> Result<bool, sqlx::Error> {
    let res = sqlx::query("DELETE FROM gemini_keys WHERE id = ?")
        .bind(key_id)
        .execute(pool)
        .await?;
    Ok(res.rows_affected() > 0)
}

pub async fn pick_healthy_gemini_key(pool: &SqlitePool) -> Option<String> {
    let now = now_sec();
    let row = sqlx::query(
        r#"
        SELECT api_key FROM gemini_keys
        WHERE is_active = 1 AND (status = 'healthy' OR (status = 'quota_exceeded' AND cooldown_until <= ?))
        ORDER BY last_used_at ASC, total_uses ASC
        LIMIT 1
        "#,
    )
    .bind(now)
    .fetch_optional(pool)
    .await
    .ok()??;

    Some(row.get("api_key"))
}

pub async fn mark_gemini_key_used(pool: &SqlitePool, key: &str) {
    let now = now_sec();
    let _ = sqlx::query(
        "UPDATE gemini_keys SET total_uses = total_uses + 1, last_used_at = ?, status = 'healthy', status_message = '' WHERE api_key = ?",
    )
    .bind(now)
    .bind(key)
    .execute(pool)
    .await;
}

pub async fn mark_gemini_key_cooldown(pool: &SqlitePool, key: &str, cooldown_secs: f64, message: &str) {
    let now = now_sec();
    let cooldown_until = now + cooldown_secs;
    let _ = sqlx::query(
        "UPDATE gemini_keys SET status = 'quota_exceeded', status_message = ?, cooldown_until = ? WHERE api_key = ?",
    )
    .bind(message)
    .bind(cooldown_until)
    .bind(key)
    .execute(pool)
    .await;
}

// ---------------------------------------------------------------------------
// Auto-Queue configs
// ---------------------------------------------------------------------------

pub async fn save_autoqueue_config(pool: &SqlitePool, guild_id: &str, cfg: &AIAutoQueueConfig) -> Result<(), sqlx::Error> {
    let now = now_sec();
    sqlx::query(
        r#"
        INSERT INTO guild_autoqueue_config (guild_id, prompt, count, threshold, set_by_name, set_by_avatar, updated_at)
        VALUES (?, ?, ?, ?, ?, ?, ?)
        ON CONFLICT(guild_id) DO UPDATE SET
            prompt = excluded.prompt,
            count = excluded.count,
            threshold = excluded.threshold,
            set_by_name = excluded.set_by_name,
            set_by_avatar = excluded.set_by_avatar,
            updated_at = excluded.updated_at
        "#,
    )
    .bind(guild_id)
    .bind(&cfg.prompt)
    .bind(cfg.count)
    .bind(cfg.threshold)
    .bind(&cfg.set_by_name)
    .bind(&cfg.set_by_avatar)
    .bind(now)
    .execute(pool)
    .await?;

    Ok(())
}

// ---------------------------------------------------------------------------
// Global bot settings
// ---------------------------------------------------------------------------

pub async fn get_bot_setting(pool: &SqlitePool, key: &str) -> Option<String> {
    let row = sqlx::query("SELECT value FROM bot_settings WHERE key = ?")
        .bind(key)
        .fetch_optional(pool)
        .await
        .ok()??;
    Some(row.get("value"))
}

pub async fn set_bot_setting(pool: &SqlitePool, key: &str, value: &str) -> Result<(), sqlx::Error> {
    let now = now_sec();
    sqlx::query(
        r#"
        INSERT INTO bot_settings (key, value, updated_at)
        VALUES (?, ?, ?)
        ON CONFLICT(key) DO UPDATE SET
            value = excluded.value,
            updated_at = excluded.updated_at
        "#,
    )
    .bind(key)
    .bind(value)
    .bind(now)
    .execute(pool)
    .await?;
    Ok(())
}

