use std::env;
use std::fs;
use std::path::Path;
use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
pub struct YamlConfig {
    #[serde(default)]
    pub playback: Option<PlaybackConfig>,
    #[serde(default)]
    pub api: Option<ApiConfigYaml>,
    #[serde(default)]
    pub storage: Option<StorageConfig>,
    #[serde(default)]
    pub ai: Option<AiConfigYaml>,
    #[serde(default)]
    pub ingestion: Option<IngestionConfigYaml>,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct IngestionConfigYaml {
    #[serde(default)]
    pub max_concurrent_jobs: Option<usize>,
    #[serde(default)]
    pub max_pending_per_guild: Option<usize>,
    #[serde(default)]
    pub max_pending_per_user: Option<usize>,
    #[serde(default)]
    pub rate_limit_cooldown_ms: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct IngestionConfig {
    pub max_concurrent_jobs: usize,
    pub max_pending_per_guild: usize,
    pub max_pending_per_user: usize,
    pub rate_limit_cooldown_ms: u64,
}

impl Default for IngestionConfig {
    fn default() -> Self {
        Self {
            max_concurrent_jobs: 2,
            max_pending_per_guild: 50,
            max_pending_per_user: 0,
            rate_limit_cooldown_ms: 5000,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct AiConfigYaml {
    #[serde(default)]
    pub model: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct StorageConfig {
    #[serde(default)]
    pub log_level: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct PlaybackConfig {
    #[serde(default)]
    pub default_volume: Option<f32>,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct ApiConfigYaml {
    #[serde(default)]
    pub host: Option<String>,
    #[serde(default)]
    pub port: Option<u16>,
    #[serde(default)]
    pub frontend_url: Option<String>,
    #[serde(default)]
    pub discord_redirect_uri: Option<String>,
}

#[derive(Debug, Clone)]
pub struct AppConfig {
    pub discord_token: String,
    pub discord_client_id: String,
    pub discord_client_secret: String,
    pub discord_profile: String,
    pub admin_user_id: String,
    pub host: String,
    pub port: u16,
    pub frontend_url: String,
    pub discord_redirect_uri: String,
    pub database_url: String,
    pub default_volume: f32,
    pub log_level: String,
    pub ai_model: String,
    pub ingestion: IngestionConfig,
}

fn resolve_discord_profile() -> String {
    env::var("DISCORD_PROFILE")
        .or_else(|_| env::var("PROFILE"))
        .unwrap_or_else(|_| "DEV".to_string())
        .split('#')
        .next()
        .unwrap_or("DEV")
        .trim()
        .to_uppercase()
}

fn load_yaml_config(discord_profile: &str) -> Result<Option<YamlConfig>, Box<dyn std::error::Error + Send + Sync>> {
    let config_file = if let Ok(custom) = env::var("CONFIG_PATH") {
        custom
    } else if discord_profile == "PROD" && Path::new("config.prod.yaml").exists() {
        "config.prod.yaml".to_string()
    } else if discord_profile != "PROD" && Path::new("config.dev.yaml").exists() {
        "config.dev.yaml".to_string()
    } else {
        "config.yaml".to_string()
    };

    if Path::new(&config_file).exists() {
        let content = fs::read_to_string(&config_file)?;
        Ok(serde_yaml::from_str(&content).ok())
    } else {
        Ok(None)
    }
}

fn require_env_var(name: &str) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    let value =
        env::var(name).map_err(|_| format!("Required environment variable '{name}' is not set"))?;
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(format!("Required environment variable '{name}' must not be empty").into());
    }
    Ok(trimmed.to_string())
}

fn load_discord_credentials(discord_profile: &str) -> (String, String, String) {
    let (primary_prefix, fallback_prefix) = if discord_profile == "DEV" {
        ("DEV_", "")
    } else {
        ("", "DEV_")
    };
    let read_pair = |suffix: &str| {
        env::var(format!("{}{}", primary_prefix, suffix))
            .or_else(|_| env::var(format!("{}{}", fallback_prefix, suffix)))
            .unwrap_or_default()
    };
    (
        read_pair("DISCORD_TOKEN"),
        read_pair("DISCORD_CLIENT_ID"),
        read_pair("DISCORD_CLIENT_SECRET"),
    )
}

fn resolve_network_urls(
    discord_profile: &str,
    api_yaml: Option<&ApiConfigYaml>,
) -> (String, u16, String, String) {
    let host = env::var("HOST")
        .ok()
        .or_else(|| api_yaml.and_then(|a| a.host.clone()))
        .unwrap_or_else(|| "0.0.0.0".to_string());

    let port: u16 = env::var("PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .or_else(|| api_yaml.and_then(|a| a.port))
        .unwrap_or(8000);

    let default_frontend = if discord_profile == "PROD" {
        "https://musicbotui.pages.dev"
    } else {
        "http://localhost:3000"
    };
    let frontend_url = env::var("FRONTEND_URL")
        .ok()
        .or_else(|| api_yaml.and_then(|a| a.frontend_url.clone()))
        .unwrap_or_else(|| default_frontend.to_string());

    let default_redirect = if discord_profile == "PROD" {
        "https://theanh.tail38dac5.ts.net/callback"
    } else {
        "http://localhost:8000/callback"
    };
    let discord_redirect_uri = env::var("DISCORD_REDIRECT_URI")
        .ok()
        .or_else(|| api_yaml.and_then(|a| a.discord_redirect_uri.clone()))
        .unwrap_or_else(|| default_redirect.to_string());

    (host, port, frontend_url, discord_redirect_uri)
}

fn resolve_ai_model(yaml_config: Option<&YamlConfig>) -> String {
    env::var("GEMINI_MODEL")
        .ok()
        .filter(|m| !m.trim().is_empty())
        .or_else(|| yaml_config.and_then(|y| y.ai.as_ref()).and_then(|a| a.model.clone()))
        .map(|m| m.trim().trim_start_matches("models/").to_string())
        .filter(|m| !m.is_empty())
        .unwrap_or_else(|| crate::services::ai::DEFAULT_GEMINI_MODEL.to_string())
}

fn resolve_ingestion_config(yaml_config: Option<&YamlConfig>) -> IngestionConfig {
    let defaults = IngestionConfig::default();
    let Some(y) = yaml_config.and_then(|c| c.ingestion.as_ref()) else {
        return defaults;
    };
    IngestionConfig {
        max_concurrent_jobs: y.max_concurrent_jobs.unwrap_or(defaults.max_concurrent_jobs).max(1),
        max_pending_per_guild: y.max_pending_per_guild.unwrap_or(defaults.max_pending_per_guild),
        max_pending_per_user: y.max_pending_per_user.unwrap_or(defaults.max_pending_per_user),
        rate_limit_cooldown_ms: y.rate_limit_cooldown_ms.unwrap_or(defaults.rate_limit_cooldown_ms),
    }
}

impl AppConfig {
    pub fn load() -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let _ = dotenvy::dotenv();

        let discord_profile = resolve_discord_profile();
        let yaml_config = load_yaml_config(&discord_profile)?;
        let (discord_token, discord_client_id, discord_client_secret) =
            load_discord_credentials(&discord_profile);
        let admin_user_id = require_env_var("USER_ID")?;

        let api_yaml = yaml_config.as_ref().and_then(|y| y.api.as_ref());
        let (host, port, frontend_url, discord_redirect_uri) =
            resolve_network_urls(&discord_profile, api_yaml);

        let database_url = env::var("DATABASE_URL")
            .unwrap_or_else(|_| "sqlite://data/musicbot.db?mode=rwc".to_string());
        let default_volume = yaml_config
            .as_ref()
            .and_then(|y| y.playback.as_ref())
            .and_then(|p| p.default_volume)
            .unwrap_or(1.0);
        let log_level = env::var("LOG_LEVEL")
            .ok()
            .or_else(|| yaml_config.as_ref().and_then(|y| y.storage.as_ref()).and_then(|s| s.log_level.clone()))
            .unwrap_or_else(|| if discord_profile == "DEV" { "DEBUG" } else { "INFO" }.to_string());
        let ai_model = resolve_ai_model(yaml_config.as_ref());
        let ingestion = resolve_ingestion_config(yaml_config.as_ref());

        Ok(Self {
            discord_token,
            discord_client_id,
            discord_client_secret,
            discord_profile,
            admin_user_id,
            host,
            port,
            frontend_url,
            discord_redirect_uri,
            database_url,
            default_volume,
            log_level,
            ai_model,
            ingestion,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_config_dev_and_prod_split() {
        // Test DEV config loading
        let dev_content = fs::read_to_string("config.dev.yaml").expect("config.dev.yaml must exist");
        let dev_yaml: YamlConfig = serde_yaml::from_str(&dev_content).expect("Invalid config.dev.yaml");
        let dev_api = dev_yaml.api.expect("api section missing in config.dev.yaml");
        assert_eq!(dev_api.frontend_url.as_deref(), Some("http://localhost:3000"));
        assert_eq!(dev_api.discord_redirect_uri.as_deref(), Some("http://localhost:8000/callback"));

        // Test PROD config loading
        let prod_content = fs::read_to_string("config.prod.yaml").expect("config.prod.yaml must exist");
        let prod_yaml: YamlConfig = serde_yaml::from_str(&prod_content).expect("Invalid config.prod.yaml");
        let prod_api = prod_yaml.api.expect("api section missing in config.prod.yaml");
        assert_eq!(prod_api.frontend_url.as_deref(), Some("https://musicbotui.pages.dev"));
        assert_eq!(prod_api.discord_redirect_uri.as_deref(), Some("https://theanh.tail38dac5.ts.net/callback"));

        // Test AppConfig::load() with current env (DEV profile)
        let config = AppConfig::load().expect("Failed to load config");
        if config.discord_profile == "DEV" {
            assert_eq!(config.discord_redirect_uri, "http://localhost:8000/callback");
            assert_eq!(config.frontend_url, "http://localhost:3000");
        } else {
            assert_eq!(config.discord_redirect_uri, "https://theanh.tail38dac5.ts.net/callback");
            assert_eq!(config.frontend_url, "https://musicbotui.pages.dev");
        }
    }

    #[test]
    fn require_env_var_errors_when_missing() {
        let err = require_env_var("MUSICBOT_DEFINITELY_MISSING_ENV_VAR_TEST")
            .expect_err("missing env var must fail fast");
        assert!(err.to_string().contains("MUSICBOT_DEFINITELY_MISSING_ENV_VAR_TEST"));
    }
}
