use std::collections::HashSet;
use std::env;
use std::fs;
use std::path::PathBuf;

use serde::Deserialize;

#[derive(Debug, Clone)]
pub struct BridgeConfig {
    pub bbchat_url: String,
    pub bbchat_token: String,
    pub zeroclaw_webhook_url: String,
    pub zeroclaw_webhook_secret: String,
    pub outbound_bind: String,
    pub group_dm_mode: String,
    pub channel_mode: String,
    pub reply_mode: String,
    pub auto_join_threads: bool,
    pub free_response_channels: HashSet<String>,
    pub allowed_channels: HashSet<String>,
    pub thread_backfill_limit: usize,
    pub max_unmentioned_burst: usize,
    pub stagger_min_ms: u64,
    pub stagger_max_ms: u64,
    pub typing_hold_max_ms: u64,
    pub state_dir: PathBuf,
    pub installation_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CliConfig {
    default_profile: Option<String>,
    #[serde(default)]
    profiles: Vec<CliProfile>,
}

#[derive(Debug, Deserialize)]
struct CliProfile {
    alias: String,
    server_url: String,
    token: String,
}

fn csv_set(raw: &str) -> HashSet<String> {
    raw.split(',')
        .map(|s| s.trim().trim_start_matches('#').to_lowercase())
        .filter(|s| !s.is_empty())
        .collect()
}

fn env_truthy(key: &str, default: bool) -> bool {
    match env::var(key) {
        Ok(v) if !v.trim().is_empty() => matches!(
            v.trim().to_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
        _ => default,
    }
}

fn resolve_from_cli_config(profile_alias: Option<&str>) -> Option<(String, String)> {
    let path = env::var("BBCHAT_CONFIG_PATH")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            env::var("XDG_CONFIG_HOME")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .map(|d| PathBuf::from(d).join("bbchat").join("config.json"))
        })
        .unwrap_or_else(|| {
            let home = env::var("HOME").unwrap_or_else(|_| ".".to_string());
            PathBuf::from(home).join(".config").join("bbchat").join("config.json")
        });

    let raw = fs::read_to_string(path).ok()?;
    let cfg: CliConfig = serde_json::from_str(&raw).ok()?;

    let wanted = profile_alias
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or(cfg.default_profile.as_deref());

    let prof = if let Some(alias) = wanted {
        cfg.profiles
            .iter()
            .find(|p| p.alias.eq_ignore_ascii_case(alias))
    } else {
        cfg.profiles.first()
    }?;

    Some((
        prof.server_url.trim().trim_end_matches('/').to_string(),
        prof.token.trim().to_string(),
    ))
}

impl BridgeConfig {
    pub fn from_env() -> Result<Self, String> {
        let explicit_url = env::var("BBCHAT_URL").unwrap_or_default().trim().trim_end_matches('/').to_string();
        let explicit_token = env::var("BBCHAT_TOKEN").unwrap_or_default().trim().to_string();
        let profile = env::var("BBCHAT_PROFILE").ok();

        let (bbchat_url, bbchat_token) = if !explicit_url.is_empty() && !explicit_token.is_empty() {
            (explicit_url, explicit_token)
        } else if let Some((u, t)) = resolve_from_cli_config(profile.as_deref()) {
            (u, t)
        } else {
            return Err("BBCHAT_URL and BBCHAT_TOKEN (or BBCHAT_PROFILE / ~/.config/bbchat/config.json) must be set".to_string());
        };

        let zeroclaw_webhook_url = env::var("ZEROCLAW_WEBHOOK_URL")
            .unwrap_or_else(|_| "http://127.0.0.1:8090/webhook".to_string());
        let zeroclaw_webhook_secret = env::var("ZEROCLAW_WEBHOOK_SECRET")
            .unwrap_or_default()
            .trim()
            .to_string();
        if zeroclaw_webhook_secret.is_empty() {
            return Err("ZEROCLAW_WEBHOOK_SECRET must be set (shared HMAC-SHA256 secret with [channels.webhook.bbchat].secret)".to_string());
        }

        let outbound_bind = env::var("BBCHAT_OUTBOUND_BIND")
            .unwrap_or_else(|_| "127.0.0.1:8091".to_string());

        Ok(Self {
            bbchat_url,
            bbchat_token,
            zeroclaw_webhook_url,
            zeroclaw_webhook_secret,
            outbound_bind,
            group_dm_mode: env::var("BBCHAT_GROUP_DM_MODE")
                .unwrap_or_else(|_| "organic".to_string())
                .trim()
                .to_lowercase(),
            channel_mode: env::var("BBCHAT_CHANNEL_MODE")
                .unwrap_or_else(|_| "mention".to_string())
                .trim()
                .to_lowercase(),
            reply_mode: env::var("BBCHAT_REPLY_MODE")
                .unwrap_or_else(|_| "thread".to_string())
                .trim()
                .to_lowercase(),
            auto_join_threads: env_truthy("BBCHAT_AUTO_JOIN_THREADS", true),
            free_response_channels: csv_set(&env::var("BBCHAT_FREE_RESPONSE_CHANNELS").unwrap_or_default()),
            allowed_channels: csv_set(&env::var("BBCHAT_ALLOWED_CHANNELS").unwrap_or_default()),
            thread_backfill_limit: env::var("BBCHAT_THREAD_BACKFILL_LIMIT")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(20),
            max_unmentioned_burst: env::var("BBCHAT_MAX_UNMENTIONED_BURST")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(6),
            stagger_min_ms: env::var("BBCHAT_STAGGER_MIN_MS")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(2000),
            stagger_max_ms: env::var("BBCHAT_STAGGER_MAX_MS")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(10_000),
            typing_hold_max_ms: env::var("BBCHAT_TYPING_HOLD_MAX_MS")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(20_000),
            state_dir: env::var("BBCHAT_STATE_DIR")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .map(PathBuf::from)
                .or_else(|| {
                    env::var("ZEROCLAW_CONFIG_DIR")
                        .ok()
                        .filter(|s| !s.trim().is_empty())
                        .map(PathBuf::from)
                })
                .or_else(|| {
                    env::var("ZEROCLAW_WORKSPACE_DIR")
                        .ok()
                        .filter(|s| !s.trim().is_empty())
                        .map(PathBuf::from)
                })
                .unwrap_or_else(|| {
                    let home = env::var("HOME").unwrap_or_else(|_| ".".to_string());
                    PathBuf::from(home).join(".zeroclaw")
                }),
            installation_id: env::var("BBCHAT_INSTALLATION_ID")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
        })
    }
}
