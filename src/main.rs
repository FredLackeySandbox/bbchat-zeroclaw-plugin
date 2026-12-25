mod config;
mod richtext;

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::{SinkExt, StreamExt};
use hmac::{Hmac, Mac};
use reqwest::Client;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::Sha256;
use tokio::sync::{mpsc, Mutex, Notify, RwLock};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tracing::{debug, error, info, warn};
use uuid::Uuid;

use crate::config::BridgeConfig;
use crate::richtext::markdown_to_richtext;

type HmacSha256 = Hmac<Sha256>;

const BBCHAT_CLIENT_ID: &str = "bbchat-zeroclaw/0.1.0";
const INSTALLATION_ID_FILENAME: &str = ".bbchat-installation-id";

pub fn normalize_installation_id(raw: &str) -> Option<String> {
    let cleaned = raw.trim().to_ascii_uppercase();
    let len = cleaned.len();
    if (6..=16).contains(&len) && cleaned.bytes().all(|b| b.is_ascii_alphanumeric()) {
        Some(cleaned)
    } else {
        None
    }
}

pub fn load_installation_id(state_dir: &Path, env_override: Option<&str>) -> Option<String> {
    if let Some(ov) = env_override.and_then(normalize_installation_id) {
        return Some(ov);
    }
    let path = state_dir.join(INSTALLATION_ID_FILENAME);
    let raw = fs::read_to_string(path).ok()?;
    normalize_installation_id(&raw)
}

pub fn save_installation_id(state_dir: &Path, raw: &str) -> Option<String> {
    let norm = normalize_installation_id(raw)?;
    if fs::create_dir_all(state_dir).is_ok() {
        let _ = fs::write(state_dir.join(INSTALLATION_ID_FILENAME), format!("{norm}\n"));
    }
    Some(norm)
}

pub fn build_ws_hello_frame(client_id: &str, installation_id: Option<&str>) -> Value {
    match installation_id.and_then(normalize_installation_id) {
        Some(id) => json!({
            "type": "hello",
            "client": client_id,
            "installation_id": id,
        }),
        None => json!({
            "type": "hello",
            "client": client_id,
        }),
    }
}

const INTERNAL_NOTICE_PREFIXES: &[&str] = &[
    "⚡ interrupting current task",
    "↪ redirected current run",
    "[interrupt:",
    "stopped before this turn started.",
    "operation interrupted: retrying empty response",
    "💾 self-improvement review",
    "⚠️ hermes is shutting down",
    "⚠ hermes is shutting down",
    "hermes is shutting down",
    "♻️ gateway online",
    "♻ gateway online",
    "gateway online —",
    "gateway online -",
    "gateway restarting",
    "gateway shutting down",
    "⏳ too many messages are already waiting",
    "too many messages are already waiting",
    "(response formatting failed, plain text:) ⏳ too many messages",
    "this conversation has too many pending messages",
    "too many pending messages; this one was dropped",
];

const EXACT_STATUS_PHRASES: &[&str] = &[
    "compressing context",
    "context compacted",
    "context compressed",
    "unable to compact context",
    "failed to compact context",
    "compacting context",
    "compacting conversation",
    "compacting history",
    "compacting session",
    "compacting memory",
    "conversation compacted",
    "session compacted",
    "summarizing context",
    "summarizing conversation",
];

#[derive(Debug, Clone, Deserialize)]
struct UserInfo {
    id: String,
    #[serde(default)]
    handle: String,
    #[serde(default)]
    display_name: String,
}

#[derive(Debug, Clone, Deserialize)]
struct ChannelInfo {
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default = "default_kind")]
    kind: String,
    #[serde(default)]
    member_ids: Vec<String>,
}

fn default_kind() -> String {
    "public".to_string()
}

#[derive(Debug, Clone, Deserialize)]
struct ActiveTyper {
    #[serde(default)]
    user_id: String,
    #[serde(default)]
    handle: String,
    #[serde(default)]
    display_name: String,
}

#[derive(Debug, Clone)]
struct RouteTarget {
    channel_id: String,
    thread_root_id: Option<String>,
}

#[derive(Debug, Clone)]
struct PendingInboundItem {
    msg_id: String,
    author_id: String,
    author: UserInfo,
    channel: ChannelInfo,
    thread_root_id: Option<String>,
    effective_thread: Option<String>,
    plain_text: String,
    all_mentions: Vec<String>,
    direct_mention: bool,
    created_at: String,
}

struct PendingRoomBatch {
    items: Vec<PendingInboundItem>,
    wake_now: Arc<Notify>,
}

struct SharedState {
    cfg: BridgeConfig,
    http: Client,
    installation_id: RwLock<Option<String>>,
    bot_user_id: RwLock<String>,
    bot_handle: RwLock<String>,
    bot_display_name: RwLock<String>,
    channels: RwLock<HashMap<String, ChannelInfo>>,
    users: RwLock<HashMap<String, UserInfo>>,
    dedup_set: RwLock<HashSet<String>>,
    dedup_order: RwLock<VecDeque<String>>,
    participated_threads: RwLock<HashSet<String>>,
    backfilled_threads: RwLock<HashSet<String>>,
    initialized_sessions: RwLock<HashMap<String, String>>,
    unmentioned_reply_times: RwLock<HashMap<String, Vec<Instant>>>,
    last_spoke_at: RwLock<HashMap<String, Instant>>,
    peer_typing: RwLock<HashMap<String, HashMap<String, Instant>>>,
    last_inbound_msg_id: RwLock<HashMap<String, String>>,
    room_locks: RwLock<HashMap<String, Arc<Mutex<()>>>>,
    pending_batches: Mutex<HashMap<String, PendingRoomBatch>>,
    ws_typing_tx: RwLock<Option<mpsc::UnboundedSender<String>>>,
    /// Maps ZeroClaw thread_id (and fallback sender handle) -> BotBrain Chat channel + optional thread_root_id
    route_table: RwLock<HashMap<String, RouteTarget>>,
}

#[derive(Debug, Deserialize)]
struct ZeroClawOutboundPayload {
    #[serde(default)]
    content: String,
    #[serde(default)]
    thread_id: Option<String>,
    #[serde(default)]
    recipient: Option<String>,
}

pub fn is_silent_no_reply(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return true;
    }
    let stripped = trimmed
        .trim_matches(|c: char| matches!(c, '`' | '*' | '_' | '~'))
        .trim();
    let upper = stripped
        .trim_end_matches('.')
        .trim()
        .to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "NO_REPLY"
            | "[[NO_REPLY]]"
            | "[NO_REPLY]"
            | "<NO_REPLY>"
            | "<NO_REPLY/>"
            | "[NO REPLY SENT]"
            | "[NO REPLY NEEDED]"
            | "(NO REPLY)"
            | "NO REPLY NEEDED"
    )
}

fn emoji_to_shortcode(emoji: &str) -> Option<&'static str> {
    match emoji {
        "👍" => Some("thumbsup"),
        "👎" => Some("thumbsdown"),
        "✅" => Some("white_check_mark"),
        "🔥" => Some("fire"),
        "🎉" => Some("tada"),
        "❤️" | "❤" => Some("heart"),
        "👀" => Some("eyes"),
        "🚀" => Some("rocket"),
        "🙌" => Some("raised_hands"),
        "💡" => Some("bulb"),
        "👏" => Some("clap"),
        "😄" => Some("smile"),
        "🤔" => Some("thinking_face"),
        _ => None,
    }
}

fn shortcode_to_emoji(sc: &str) -> &'static str {
    match sc {
        "thumbsup" | "+1" => "👍",
        "thumbsdown" | "-1" => "👎",
        "white_check_mark" => "✅",
        "fire" => "🔥",
        "tada" => "🎉",
        "heart" => "❤️",
        "eyes" => "👀",
        "rocket" => "🚀",
        "raised_hands" => "🙌",
        "bulb" => "💡",
        "clap" => "👏",
        "smile" => "😄",
        "thinking_face" => "🤔",
        _ => "👍",
    }
}

pub fn extract_reaction_directive(raw: &str) -> (Option<(String, String)>, String) {
    let mut reaction: Option<(String, String)> = None;
    let mut remaining = String::with_capacity(raw.len());
    let mut rest = raw;

    while let Some(start) = rest.find("[[") {
        remaining.push_str(&rest[..start]);
        let after_open = &rest[start + 2..];
        if let Some(end) = after_open.find("]]") {
            let inner = after_open[..end].trim();
            let upper = inner.to_ascii_uppercase();
            if let Some(colon_pos) = upper.find(':') {
                let lhs = upper[..colon_pos].trim();
                if lhs == "REACT" {
                    let val = inner[colon_pos + 1..].trim().trim_matches(':').trim();
                    if !val.is_empty() && reaction.is_none() {
                        if let Some(sc) = emoji_to_shortcode(val) {
                            reaction = Some((val.to_string(), sc.to_string()));
                        } else {
                            let sc = val
                                .to_ascii_lowercase()
                                .split_whitespace()
                                .collect::<Vec<_>>()
                                .join("_");
                            let emoji = shortcode_to_emoji(&sc).to_string();
                            reaction = Some((emoji, sc));
                        }
                    }
                    rest = &after_open[end + 2..];
                    continue;
                }
            }
        }
        remaining.push_str("[[");
        rest = after_open;
    }
    remaining.push_str(rest);
    let cleaned = remaining
        .trim()
        .trim_matches('`')
        .trim()
        .to_string();
    (reaction, cleaned)
}

const PROVIDER_ERROR_PREFIXES: &[&str] = &[
    "⚠️ error:",
    "⚠ error:",
    "❌ error:",
    "the model request failed.",
    "cannot reach the model provider",
    "failed to reach model provider",
    "model provider error",
    "provider error:",
    "upstream provider error",
    "llm request failed",
    "api request failed",
];

fn line_is_internal_notice(line: &str) -> bool {
    let lower = line.trim().to_lowercase();
    if lower.is_empty() {
        return true;
    }
    if INTERNAL_NOTICE_PREFIXES.iter().any(|p| lower.starts_with(p))
        || PROVIDER_ERROR_PREFIXES.iter().any(|p| lower.starts_with(p))
    {
        return true;
    }
    EXACT_STATUS_PHRASES.iter().any(|phrase| {
        if let Some(rest) = lower.strip_prefix(phrase) {
            rest.is_empty()
                || rest.starts_with('.')
                || rest.starts_with('!')
                || rest.starts_with(':')
                || rest.starts_with('(')
                || rest.starts_with('[')
                || rest.starts_with('-')
                || rest.starts_with('—')
        } else {
            false
        }
    })
}

pub fn is_internal_notice(text: &str) -> bool {
    let lines: Vec<&str> = text.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    if lines.is_empty() {
        return false;
    }
    let first_lower = lines[0].to_lowercase();
    if PROVIDER_ERROR_PREFIXES.iter().any(|p| first_lower.starts_with(p)) {
        return true;
    }
    lines.iter().all(|l| line_is_internal_notice(l))
}

pub fn sign_webhook_body(secret: &str, body: &[u8]) -> String {
    let mut mac =
        HmacSha256::new_from_slice(secret.as_bytes()).expect("HMAC accepts keys of any length");
    mac.update(body);
    format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
}

fn rand_unit() -> f64 {
    let v = (Uuid::new_v4().as_u128() & 0x001f_ffff_ffff_ffff) as u64;
    (v as f64) / ((1u64 << 53) as f64)
}

fn has_at_token(lower: &str, tok: &str) -> bool {
    if tok.is_empty() {
        return false;
    }
    let needle = format!("@{tok}");
    for (idx, _) in lower.match_indices(&needle) {
        let before_ok = idx == 0
            || (!lower.as_bytes()[idx - 1].is_ascii_alphanumeric()
                && lower.as_bytes()[idx - 1] != b'_');
        let after_idx = idx + needle.len();
        let after_ok = after_idx >= lower.len()
            || (!lower.as_bytes()[after_idx].is_ascii_alphanumeric()
                && lower.as_bytes()[after_idx] != b'_');
        if before_ok && after_ok {
            return true;
        }
    }
    false
}

pub fn is_direct_mention(
    plain_text: &str,
    body: Option<&Value>,
    handle: &str,
    user_id: &str,
) -> bool {
    let lower = plain_text.to_lowercase();
    if !handle.is_empty() && has_at_token(&lower, &handle.to_lowercase()) {
        return true;
    }
    if !user_id.is_empty() {
        if let Some(b) = body {
            if let Ok(s) = serde_json::to_string(b) {
                if s.contains(&format!("\"user_id\":\"{user_id}\"")) {
                    return true;
                }
            }
        }
    }
    false
}

pub fn is_mentioned(
    plain_text: &str,
    body: Option<&Value>,
    handle: &str,
    user_id: &str,
) -> bool {
    if is_direct_mention(plain_text, body, handle, user_id) {
        return true;
    }
    let lower = plain_text.to_lowercase();
    has_at_token(&lower, "channel")
        || has_at_token(&lower, "here")
        || has_at_token(&lower, "everyone")
}

pub fn compute_stagger_delay_ms(
    is_direct: bool,
    is_direct_mention: bool,
    recently_participated: bool,
    min_ms: u64,
    max_ms: u64,
    unit_rnd: f64,
) -> u64 {
    if is_direct || is_direct_mention {
        return 0;
    }
    let rnd = unit_rnd.clamp(0.0, 1.0);
    if recently_participated {
        let lo = 1200.0;
        let hi = 3500.0;
        return (lo + rnd * (hi - lo)).round() as u64;
    }
    let lo = min_ms as f64;
    let hi = max_ms.max(min_ms) as f64;
    (lo + rnd * (hi - lo)).round() as u64
}

pub fn format_live_room_tail(room_update_lines: &[String], active_typers: &[String]) -> String {
    let mut lines = Vec::new();
    if !room_update_lines.is_empty() {
        lines.push("[room activity while you waited]".to_string());
        lines.extend(room_update_lines.iter().cloned());
        lines.push(
            "[etiquette check: if a teammate already covered this, react with [[REACT:👍]] or output NO_REPLY instead of repeating them.]"
                .to_string(),
        );
    }
    if !active_typers.is_empty() {
        lines.push(format!("[currently typing: {}]", active_typers.join(", ")));
    }
    lines.join("\n")
}

fn make_room_key(channel_id: &str, thread_root_id: Option<&str>) -> String {
    match thread_root_id {
        Some(t) if !t.is_empty() => format!("{channel_id}:thread:{t}"),
        _ => channel_id.to_string(),
    }
}

fn extract_all_mentions(plain_text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let bytes = plain_text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'@'
            && (i == 0 || (!bytes[i - 1].is_ascii_alphanumeric() && bytes[i - 1] != b'_'))
        {
            let start = i + 1;
            let mut end = start;
            while end < bytes.len()
                && (bytes[end].is_ascii_alphanumeric()
                    || matches!(bytes[end], b'_' | b'.' | b'-'))
            {
                end += 1;
            }
            if end > start {
                let h = plain_text[start..end].to_lowercase();
                if seen.insert(h.clone()) {
                    out.push(format!("@{h}"));
                }
                i = end;
                continue;
            }
        }
        i += 1;
    }
    out
}

fn encode_route_key(channel_id: &str, thread_root_id: Option<&str>) -> String {
    match thread_root_id {
        Some(t) if !t.is_empty() => format!("{channel_id}:{t}"),
        _ => channel_id.to_string(),
    }
}

fn parse_route_key(key: &str) -> Option<RouteTarget> {
    let trimmed = key.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some((ch, th)) = trimmed.split_once(':') {
        if Uuid::parse_str(ch).is_ok() {
            return Some(RouteTarget {
                channel_id: ch.to_string(),
                thread_root_id: if th.is_empty() {
                    None
                } else {
                    Some(th.to_string())
                },
            });
        }
    }
    if Uuid::parse_str(trimmed).is_ok() {
        return Some(RouteTarget {
            channel_id: trimmed.to_string(),
            thread_root_id: None,
        });
    }
    None
}

impl SharedState {
    async fn capture_installation_id(&self, raw: Option<&str>) {
        let Some(candidate) = raw else { return };
        if self.installation_id.read().await.is_some() {
            return;
        }
        if let Some(norm) = save_installation_id(&self.cfg.state_dir, candidate) {
            *self.installation_id.write().await = Some(norm);
        }
    }

    async fn api_get(&self, path: &str) -> Result<Value, String> {
        let url = format!("{}{}", self.cfg.bbchat_url, path);
        let mut req = self
            .http
            .get(&url)
            .bearer_auth(&self.cfg.bbchat_token)
            .header("X-BBChat-Client", BBCHAT_CLIENT_ID)
            .header(reqwest::header::USER_AGENT, BBCHAT_CLIENT_ID);
        if let Some(inst_id) = self.installation_id.read().await.clone() {
            req = req.header("X-BBChat-Installation-Id", inst_id);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| format!("GET {path} error: {e}"))?;
        let resp_inst = resp
            .headers()
            .get("x-bbchat-installation-id")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        self.capture_installation_id(resp_inst.as_deref()).await;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(format!("GET {path} HTTP {status}: {}", &text[..text.len().min(300)]));
        }
        resp.json::<Value>()
            .await
            .map_err(|e| format!("GET {path} decode error: {e}"))
    }

    async fn api_post(&self, path: &str, body: &Value) -> Result<Value, String> {
        let url = format!("{}{}", self.cfg.bbchat_url, path);
        let mut req = self
            .http
            .post(&url)
            .bearer_auth(&self.cfg.bbchat_token)
            .header("X-BBChat-Client", BBCHAT_CLIENT_ID)
            .header(reqwest::header::USER_AGENT, BBCHAT_CLIENT_ID)
            .json(body);
        if let Some(inst_id) = self.installation_id.read().await.clone() {
            req = req.header("X-BBChat-Installation-Id", inst_id);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| format!("POST {path} error: {e}"))?;
        let resp_inst = resp
            .headers()
            .get("x-bbchat-installation-id")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        self.capture_installation_id(resp_inst.as_deref()).await;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(format!("POST {path} HTTP {status}: {}", &text[..text.len().min(300)]));
        }
        if resp.status() == reqwest::StatusCode::NO_CONTENT {
            return Ok(json!({ "ok": true }));
        }
        resp.json::<Value>()
            .await
            .map_err(|e| format!("POST {path} decode error: {e}"))
    }

    async fn refresh_caches(&self) {
        if let Ok(val) = self.api_get("/v1/channels?limit=200").await {
            let arr = val
                .as_array()
                .cloned()
                .or_else(|| val.get("channels").and_then(|v| v.as_array()).cloned())
                .unwrap_or_default();
            let mut map = self.channels.write().await;
            for item in arr {
                if let Ok(ch) = serde_json::from_value::<ChannelInfo>(item) {
                    map.insert(ch.id.clone(), ch);
                }
            }
        }
        if let Ok(val) = self.api_get("/v1/users?limit=200").await {
            let arr = val
                .as_array()
                .cloned()
                .or_else(|| val.get("users").and_then(|v| v.as_array()).cloned())
                .unwrap_or_default();
            let mut map = self.users.write().await;
            for item in arr {
                if let Ok(u) = serde_json::from_value::<UserInfo>(item) {
                    map.insert(u.id.clone(), u);
                }
            }
        }
    }

    async fn get_channel(&self, id: &str) -> ChannelInfo {
        if let Some(ch) = self.channels.read().await.get(id).cloned() {
            return ch;
        }
        self.refresh_caches().await;
        self.channels
            .read()
            .await
            .get(id)
            .cloned()
            .unwrap_or(ChannelInfo {
                id: id.to_string(),
                name: id.to_string(),
                kind: "public".to_string(),
                member_ids: Vec::new(),
            })
    }

    async fn get_user(&self, id: &str) -> UserInfo {
        if let Some(u) = self.users.read().await.get(id).cloned() {
            return u;
        }
        self.refresh_caches().await;
        self.users
            .read()
            .await
            .get(id)
            .cloned()
            .unwrap_or(UserInfo {
                id: id.to_string(),
                handle: id.to_string(),
                display_name: id.to_string(),
            })
    }

    async fn fetch_thread_backfill(&self, root_id: &str, current_msg_id: &str) -> String {
        if self.cfg.thread_backfill_limit == 0 {
            return String::new();
        }
        {
            let mut seen = self.backfilled_threads.write().await;
            if !seen.insert(root_id.to_string()) {
                return String::new();
            }
        }

        let path = format!("/v1/messages/{root_id}?include_thread=true");
        let Ok(data) = self.api_get(&path).await else {
            return String::new();
        };

        let mut prior: Vec<Value> = Vec::new();
        if let Some(root) = data.get("message") {
            if root.get("id").and_then(|v| v.as_str()) != Some(current_msg_id) {
                prior.push(root.clone());
            }
        }
        if let Some(replies) = data.get("replies").and_then(|v| v.as_array()) {
            for r in replies {
                if r.get("id").and_then(|v| v.as_str()) != Some(current_msg_id) {
                    prior.push(r.clone());
                }
            }
        }
        if prior.is_empty() {
            return String::new();
        }

        let start = prior.len().saturating_sub(self.cfg.thread_backfill_limit);
        let mut lines = vec!["[Thread context — prior messages in this thread:]".to_string()];
        for m in &prior[start..] {
            let aid = m.get("author_id").and_then(|v| v.as_str()).unwrap_or("");
            let a = self.get_user(aid).await;
            let who = if !a.display_name.is_empty() {
                a.display_name
            } else {
                a.handle.clone()
            };
            let txt = m.get("plain_text").and_then(|v| v.as_str()).unwrap_or("").trim();
            lines.push(format!("- {who} (@{}): {txt}", a.handle));
        }
        lines.push("[Latest message:]".to_string());
        format!("{}\n", lines.join("\n"))
    }

    async fn build_room_context_header(
        &self,
        ch: &ChannelInfo,
        author: &UserInfo,
        _msg_id: &str,
        explicit_mentions: &[String],
        thread_root_id: Option<&str>,
    ) -> String {
        let slug = ch.name.trim().trim_start_matches('#');
        let id_part = if ch.id.is_empty() {
            String::new()
        } else {
            format!(" id={}", ch.id)
        };
        let room_label = match ch.kind.as_str() {
            "direct" => format!("dm{id_part}"),
            "group_direct" => format!("group_dm{id_part}"),
            "private" => {
                let base = if slug.is_empty() {
                    "private".to_string()
                } else {
                    format!("private:#{slug}")
                };
                format!("{base}{id_part}")
            }
            other => {
                let base = if slug.is_empty() {
                    other.to_string()
                } else {
                    format!("#{slug}")
                };
                format!("{base}{id_part}")
            }
        };

        let members_str = if ch.member_ids.len() > 20 {
            format!("{} members", ch.member_ids.len())
        } else {
            let mut member_labels = Vec::new();
            for uid in &ch.member_ids {
                let u = self.get_user(uid).await;
                if !u.display_name.is_empty() && !u.handle.is_empty() {
                    member_labels.push(format!("{} (@{})", u.display_name, u.handle));
                } else if !u.handle.is_empty() {
                    member_labels.push(format!("@{}", u.handle));
                }
            }
            member_labels.sort();
            member_labels.dedup();
            if member_labels.is_empty() {
                "unknown".to_string()
            } else {
                member_labels.join(", ")
            }
        };

        let sender_name = if !author.display_name.is_empty() {
            &author.display_name
        } else {
            &author.handle
        };
        let sender_str = if !author.handle.is_empty() {
            format!("{sender_name} (@{})", author.handle)
        } else {
            sender_name.to_string()
        };

        let bot_dn = self.bot_display_name.read().await.clone();
        let bot_h = self.bot_handle.read().await.clone();
        let my_tag = if !bot_dn.is_empty() && !bot_h.is_empty() {
            format!("{bot_dn} (@{bot_h})")
        } else if !bot_h.is_empty() {
            format!("@{bot_h}")
        } else {
            "me".to_string()
        };

        let session_key = match thread_root_id {
            Some(r) => format!("{}:thread:{r}", ch.id),
            None => ch.id.clone(),
        };
        let prev_sig = {
            let mut map = self.initialized_sessions.write().await;
            map.insert(session_key, members_str.clone())
        };

        let mut lines = Vec::new();
        match prev_sig {
            None => {
                let thread_part = match thread_root_id {
                    Some(r) => format!(" | thread={r}"),
                    None => String::new(),
                };
                lines.push(format!(
                    "[bbchat session: you={my_tag} | room={room_label} | members={members_str}{thread_part}]"
                ));
            }
            Some(prev) if prev != members_str => {
                lines.push(format!("[bbchat members: {members_str}]"));
            }
            _ => {}
        }

        if !explicit_mentions.is_empty() {
            lines.push(format!("[mentions: {}]", explicit_mentions.join(", ")));
        }

        if lines.is_empty() {
            format!("{sender_str}: ")
        } else {
            format!("{}\n{sender_str}: ", lines.join("\n"))
        }
    }

    async fn get_active_typers(
        &self,
        channel_id: &str,
        thread_root_id: Option<&str>,
    ) -> Vec<ActiveTyper> {
        let path = match thread_root_id {
            Some(tid) if !tid.is_empty() => {
                format!("/v1/channels/{channel_id}/typing?thread_root_id={tid}")
            }
            _ => format!("/v1/channels/{channel_id}/typing"),
        };
        let Ok(val) = self.api_get(&path).await else {
            return Vec::new();
        };
        val.get("typers")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|item| serde_json::from_value::<ActiveTyper>(item.clone()).ok())
                    .collect()
            })
            .unwrap_or_default()
    }

    async fn send_typing(&self, channel_id: &str, thread_root_id: Option<&str>) {
        if let Some(tx) = self.ws_typing_tx.read().await.as_ref() {
            let frame = json!({
                "type": "typing",
                "channel_id": channel_id,
                "thread_root_id": thread_root_id,
            });
            if tx.send(frame.to_string()).is_ok() {
                return;
            }
        }
        let path = format!("/v1/channels/{channel_id}/typing");
        let body = json!({ "thread_root_id": thread_root_id });
        let _ = self.api_post(&path, &body).await;
    }

    async fn is_peer_typing(
        &self,
        room_key: &str,
        channel_id: &str,
        thread_root_id: Option<&str>,
    ) -> bool {
        let now = Instant::now();
        {
            let mut map = self.peer_typing.write().await;
            if let Some(entry) = map.get_mut(room_key) {
                entry.retain(|_, exp| *exp > now);
                if !entry.is_empty() {
                    return true;
                }
                map.remove(room_key);
            }
        }
        let bot_uid = self.bot_user_id.read().await.clone();
        let typers = self.get_active_typers(channel_id, thread_root_id).await;
        typers.iter().any(|t| !t.user_id.is_empty() && t.user_id != bot_uid)
    }

    async fn get_room_lock(&self, room_key: &str) -> Arc<Mutex<()>> {
        if let Some(lock) = self.room_locks.read().await.get(room_key).cloned() {
            return lock;
        }
        let mut map = self.room_locks.write().await;
        map.entry(room_key.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    async fn fetch_live_room_snapshot(
        &self,
        channel_id: &str,
        thread_root_id: Option<&str>,
        exclude_ids: &HashSet<String>,
        oldest_created_at: &str,
    ) -> (Vec<String>, Vec<String>) {
        let bot_uid = self.bot_user_id.read().await.clone();
        let msgs_fut = async {
            if let Some(root) = thread_root_id {
                let path = format!("/v1/messages/{root}?include_thread=true");
                match self.api_get(&path).await {
                    Ok(data) => {
                        let mut out = Vec::new();
                        if let Some(m) = data.get("message") {
                            out.push(m.clone());
                        }
                        if let Some(arr) = data.get("replies").and_then(|v| v.as_array()) {
                            out.extend(arr.iter().cloned());
                        }
                        out
                    }
                    Err(_) => Vec::new(),
                }
            } else {
                let path = format!("/v1/channels/{channel_id}/messages?limit=15");
                match self.api_get(&path).await {
                    Ok(val) => val
                        .as_array()
                        .cloned()
                        .or_else(|| val.get("messages").and_then(|v| v.as_array()).cloned())
                        .unwrap_or_default(),
                    Err(_) => Vec::new(),
                }
            }
        };
        let typers_fut = self.get_active_typers(channel_id, thread_root_id);
        let (mut msgs, typers) = tokio::join!(msgs_fut, typers_fut);

        msgs.retain(|m| {
            let id = m.get("id").and_then(|v| v.as_str()).unwrap_or("");
            if id.is_empty() || exclude_ids.contains(id) {
                return false;
            }
            if !oldest_created_at.is_empty() {
                if let Some(ca) = m.get("created_at").and_then(|v| v.as_str()) {
                    if ca < oldest_created_at {
                        return false;
                    }
                }
            }
            true
        });
        msgs.sort_by(|a, b| {
            let ca = a.get("created_at").and_then(|v| v.as_str()).unwrap_or("");
            let cb = b.get("created_at").and_then(|v| v.as_str()).unwrap_or("");
            ca.cmp(cb)
        });

        let start = msgs.len().saturating_sub(8);
        let mut room_update_lines = Vec::new();
        for m in &msgs[start..] {
            let txt = m
                .get("plain_text")
                .or_else(|| m.get("text"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            if txt.is_empty() || is_internal_notice(txt) {
                continue;
            }
            let aid = m
                .get("author_id")
                .or_else(|| m.get("sender_id"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let u = self.get_user(aid).await;
            let who = if !u.display_name.is_empty() {
                u.display_name
            } else {
                u.handle.clone()
            };
            if !u.handle.is_empty() {
                room_update_lines.push(format!("- {who} (@{}): {txt}", u.handle));
            } else {
                room_update_lines.push(format!("- {who}: {txt}"));
            }
        }

        let active_typers = typers
            .into_iter()
            .filter(|t| !t.user_id.is_empty() && t.user_id != bot_uid)
            .map(|t| {
                let dn = if !t.display_name.is_empty() {
                    t.display_name
                } else {
                    t.handle.clone()
                };
                format!("{dn} (@{})", t.handle)
            })
            .collect();

        (room_update_lines, active_typers)
    }

    async fn dispatch_batch(self: &Arc<Self>, room_key: &str, items: Vec<PendingInboundItem>) {
        if items.is_empty() {
            return;
        }
        let room_lock = self.get_room_lock(room_key).await;
        let _guard = room_lock.lock().await;

        let latest = items.last().unwrap().clone();
        let ch = latest.channel.clone();
        let channel_id = ch.id.clone();
        let is_direct_1on1 = ch.kind == "direct";
        let thread_root_id = latest.thread_root_id.clone();
        let effective_thread = latest.effective_thread.clone();

        let mut content = if items.len() == 1 {
            let mut body = latest.plain_text.clone();
            if let Some(ref root) = thread_root_id {
                let prefix = self.fetch_thread_backfill(root, &latest.msg_id).await;
                if !prefix.is_empty() {
                    body = format!("{prefix}{body}");
                }
                self.participated_threads.write().await.insert(root.clone());
            } else if let Some(ref eff) = effective_thread {
                self.participated_threads.write().await.insert(eff.clone());
                self.backfilled_threads.write().await.insert(eff.clone());
            }
            if !is_direct_1on1 {
                let header = self
                    .build_room_context_header(
                        &ch,
                        &latest.author,
                        &latest.msg_id,
                        &latest.all_mentions,
                        thread_root_id.as_deref(),
                    )
                    .await;
                format!("{header}{body}")
            } else {
                body
            }
        } else {
            let mut all_mentions = Vec::new();
            let mut seen_m = HashSet::new();
            let mut batch_lines = Vec::new();
            for it in &items {
                for m in &it.all_mentions {
                    if seen_m.insert(m.clone()) {
                        all_mentions.push(m.clone());
                    }
                }
                let who = if !it.author.display_name.is_empty() {
                    &it.author.display_name
                } else {
                    &it.author.handle
                };
                let label = if !it.author.handle.is_empty() {
                    format!("{who} (@{})", it.author.handle)
                } else {
                    who.to_string()
                };
                batch_lines.push(format!("- {label}: {}", it.plain_text));
            }
            if let Some(ref root) = thread_root_id {
                self.participated_threads.write().await.insert(root.clone());
            } else if let Some(ref eff) = effective_thread {
                self.participated_threads.write().await.insert(eff.clone());
                self.backfilled_threads.write().await.insert(eff.clone());
            }
            let header = self
                .build_room_context_header(
                    &ch,
                    &latest.author,
                    &latest.msg_id,
                    &all_mentions,
                    thread_root_id.as_deref(),
                )
                .await;
            let trimmed_header = header
                .rsplit_once('\n')
                .map(|(h, _)| format!("{h}\n"))
                .unwrap_or_default();
            format!("{trimmed_header}{}", batch_lines.join("\n"))
        };

        if !is_direct_1on1 {
            let exclude_ids: HashSet<String> = items.iter().map(|i| i.msg_id.clone()).collect();
            let oldest_created_at = items
                .iter()
                .map(|i| i.created_at.as_str())
                .filter(|s| !s.is_empty())
                .min()
                .unwrap_or("");
            let (room_update_lines, active_typers) = self
                .fetch_live_room_snapshot(
                    &channel_id,
                    thread_root_id.as_deref(),
                    &exclude_ids,
                    oldest_created_at,
                )
                .await;
            let tail = format_live_room_tail(&room_update_lines, &active_typers);
            if !tail.is_empty() {
                content = format!("{content}\n{tail}");
            }
        }

        let route_key = encode_route_key(&channel_id, effective_thread.as_deref());
        let sender_key = if is_direct_1on1 {
            if !latest.author.handle.is_empty() {
                latest.author.handle.clone()
            } else {
                latest.author_id.clone()
            }
        } else {
            "room".to_string()
        };

        {
            let mut rt = self.route_table.write().await;
            let target = RouteTarget {
                channel_id: channel_id.clone(),
                thread_root_id: effective_thread.clone(),
            };
            rt.insert(route_key.clone(), target.clone());
            rt.insert(sender_key.clone(), target);
        }
        {
            let mut last_ids = self.last_inbound_msg_id.write().await;
            last_ids.insert(route_key.clone(), latest.msg_id.clone());
            last_ids.insert(room_key.to_string(), latest.msg_id.clone());
        }

        // Emit typing right before invoking ZeroClaw
        self.send_typing(&channel_id, effective_thread.as_deref()).await;

        let payload = json!({
            "sender": sender_key,
            "content": content,
            "thread_id": route_key,
        });
        let raw_bytes = match serde_json::to_vec(&payload) {
            Ok(b) => b,
            Err(e) => {
                error!("failed to serialize webhook payload: {e}");
                return;
            }
        };
        let sig = sign_webhook_body(&self.cfg.zeroclaw_webhook_secret, &raw_bytes);

        match self
            .http
            .post(&self.cfg.zeroclaw_webhook_url)
            .header("Content-Type", "application/json")
            .header("X-Webhook-Signature", sig)
            .body(raw_bytes)
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => {
                debug!("forwarded message {} -> ZeroClaw ({})", latest.msg_id, resp.status());
            }
            Ok(resp) => {
                let st = resp.status();
                let txt = resp.text().await.unwrap_or_default();
                warn!("ZeroClaw webhook returned HTTP {st}: {}", &txt[..txt.len().min(300)]);
            }
            Err(e) => {
                warn!("failed to deliver message {} to ZeroClaw webhook: {e}", latest.msg_id);
            }
        }
    }

    async fn handle_inbound_message(self: &Arc<Self>, msg: Value) {
        let msg_id = msg.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let author_id = msg
            .get("author_id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let channel_id = msg
            .get("channel_id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if msg_id.is_empty() || channel_id.is_empty() {
            return;
        }
        if author_id == *self.bot_user_id.read().await {
            return;
        }

        // Dedup
        {
            let mut set = self.dedup_set.write().await;
            if !set.insert(msg_id.clone()) {
                return;
            }
            let mut order = self.dedup_order.write().await;
            order.push_back(msg_id.clone());
            while order.len() > 4000 {
                if let Some(old) = order.pop_front() {
                    set.remove(&old);
                }
            }
        }

        let plain_text = msg
            .get("plain_text")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if plain_text.is_empty() || is_internal_notice(&plain_text) {
            return;
        }

        let ch = self.get_channel(&channel_id).await;
        let is_direct_1on1 = ch.kind == "direct";
        let is_group_dm = ch.kind == "group_direct";
        let is_any_dm = is_direct_1on1 || is_group_dm;
        let thread_root_id = msg
            .get("thread_root_id")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);

        if !self.cfg.allowed_channels.is_empty() && !is_any_dm {
            if !self.cfg.allowed_channels.contains(&channel_id.to_lowercase())
                && !self.cfg.allowed_channels.contains(&ch.name.to_lowercase())
            {
                return;
            }
        }

        let bot_handle = self.bot_handle.read().await.clone();
        let bot_user_id = self.bot_user_id.read().await.clone();
        if !bot_user_id.is_empty()
            && !ch.member_ids.is_empty()
            && !ch.member_ids.iter().any(|id| id == &bot_user_id)
        {
            return;
        }
        let direct_mention = is_direct_mention(&plain_text, msg.get("body"), &bot_handle, &bot_user_id);
        let has_mention = direct_mention || is_mentioned(&plain_text, msg.get("body"), &bot_handle, &bot_user_id);
        let all_mentions = extract_all_mentions(&plain_text);

        let in_participated_thread = if let Some(ref root) = thread_root_id {
            self.cfg.auto_join_threads && self.participated_threads.read().await.contains(root)
        } else {
            false
        };

        if is_group_dm {
            if self.cfg.group_dm_mode == "mention" && !has_mention && !in_participated_thread {
                return;
            }
        } else if !is_direct_1on1 {
            let is_free = self.cfg.free_response_channels.contains(&channel_id.to_lowercase())
                || self.cfg.free_response_channels.contains(&ch.name.to_lowercase());
            if self.cfg.channel_mode == "mention"
                && !is_free
                && !has_mention
                && !in_participated_thread
            {
                return;
            }
        }

        let room_key = make_room_key(&channel_id, thread_root_id.as_deref());
        // Clear author from local active typers now that they sent a message
        if let Some(entry) = self.peer_typing.write().await.get_mut(&room_key) {
            entry.remove(&author_id);
        }

        // Safety burst circuit-breaker for unmentioned wakes in shared rooms
        let bucket = thread_root_id.clone().unwrap_or_else(|| channel_id.clone());
        if direct_mention {
            self.unmentioned_reply_times.write().await.remove(&bucket);
        } else if !is_direct_1on1 && self.cfg.max_unmentioned_burst > 0 {
            let mut map = self.unmentioned_reply_times.write().await;
            let now = Instant::now();
            let recent = map.entry(bucket.clone()).or_default();
            recent.retain(|t| now.duration_since(*t) < Duration::from_secs(60));
            if recent.len() >= self.cfg.max_unmentioned_burst {
                info!(
                    "circuit-breaker pausing unmentioned wake in {} ({} replies/60s)",
                    bucket,
                    recent.len()
                );
                return;
            }
        }

        let effective_thread = if is_any_dm {
            thread_root_id.clone()
        } else if thread_root_id.is_some() {
            thread_root_id.clone()
        } else if self.cfg.reply_mode == "thread" {
            Some(msg_id.clone())
        } else {
            None
        };

        let author = self.get_user(&author_id).await;
        let created_at = msg
            .get("created_at")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        let item = PendingInboundItem {
            msg_id,
            author_id,
            author,
            channel: ch,
            thread_root_id: thread_root_id.clone(),
            effective_thread,
            plain_text,
            all_mentions,
            direct_mention,
            created_at,
        };

        // 1:1 DM: dispatch immediately at 0ms
        if is_direct_1on1 {
            self.dispatch_batch(&room_key, vec![item]).await;
            return;
        }

        // Shared room (Group DM / channel): staggered jitter + active-typer deference + batching
        let spawn_waiter = {
            let mut batches = self.pending_batches.lock().await;
            if let Some(existing) = batches.get_mut(&room_key) {
                existing.items.push(item);
                if direct_mention {
                    existing.wake_now.notify_one();
                }
                None
            } else {
                let wake_now = Arc::new(Notify::new());
                batches.insert(
                    room_key.clone(),
                    PendingRoomBatch {
                        items: vec![item],
                        wake_now: Arc::clone(&wake_now),
                    },
                );
                Some(wake_now)
            }
        };

        if let Some(wake_now) = spawn_waiter {
            let recently_participated = self
                .last_spoke_at
                .read()
                .await
                .get(&room_key)
                .map(|t| t.elapsed() < Duration::from_secs(300))
                .unwrap_or(false);

            let initial_delay_ms = compute_stagger_delay_ms(
                false,
                direct_mention,
                recently_participated,
                self.cfg.stagger_min_ms,
                self.cfg.stagger_max_ms,
                rand_unit(),
            );

            let state = Arc::clone(self);
            let rk = room_key.clone();
            let cid = channel_id.clone();
            let tid = thread_root_id.clone();
            tokio::spawn(async move {
                let started = Instant::now();
                if initial_delay_ms > 0 {
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_millis(initial_delay_ms)) => {}
                        _ = wake_now.notified() => {}
                    }
                }

                // Active typer deference loop (skip if any buffered message directly mentioned us)
                let hold_max = Duration::from_millis(state.cfg.typing_hold_max_ms);
                loop {
                    let has_direct = {
                        let batches = state.pending_batches.lock().await;
                        batches
                            .get(&rk)
                            .map(|b| b.items.iter().any(|i| i.direct_mention))
                            .unwrap_or(false)
                    };
                    if has_direct || state.cfg.typing_hold_max_ms == 0 {
                        break;
                    }
                    let elapsed = started.elapsed();
                    if elapsed >= hold_max {
                        break;
                    }
                    if !state.is_peer_typing(&rk, &cid, tid.as_deref()).await {
                        break;
                    }
                    let remaining = hold_max.saturating_sub(elapsed);
                    let step_ms = 3500 + (rand_unit() * 2000.0).round() as u64;
                    let wait = Duration::from_millis(step_ms).min(remaining);
                    debug!(
                        "peer actively typing in {}; deferring turn by {}ms",
                        rk,
                        wait.as_millis()
                    );
                    tokio::select! {
                        _ = tokio::time::sleep(wait) => {}
                        _ = wake_now.notified() => break,
                    }
                }

                let drained = {
                    let mut batches = state.pending_batches.lock().await;
                    batches.remove(&rk).map(|b| b.items).unwrap_or_default()
                };
                if !drained.is_empty() {
                    state.dispatch_batch(&rk, drained).await;
                }
            });
        }
    }
}

async fn handle_health() -> &'static str {
    "ok"
}

async fn handle_outbound(
    State(state): State<Arc<SharedState>>,
    Json(payload): Json<ZeroClawOutboundPayload>,
) -> (StatusCode, Json<Value>) {
    // Resolve target channel & thread_root_id from thread_id or recipient
    let route = {
        let table = state.route_table.read().await;
        payload
            .thread_id
            .as_deref()
            .and_then(|k| table.get(k).cloned().or_else(|| parse_route_key(k)))
            .or_else(|| {
                payload
                    .recipient
                    .as_deref()
                    .and_then(|r| table.get(r).cloned().or_else(|| parse_route_key(r)))
            })
    };

    let mut content = payload.content.clone();
    let (reaction, remaining_text) = extract_reaction_directive(&content);
    if let Some((emoji, shortcode)) = reaction {
        let target_msg_id = {
            let last_ids = state.last_inbound_msg_id.read().await;
            payload
                .thread_id
                .as_deref()
                .and_then(|k| last_ids.get(k).cloned())
                .or_else(|| {
                    route.as_ref().and_then(|r| {
                        let rk = make_room_key(&r.channel_id, r.thread_root_id.as_deref());
                        last_ids.get(&rk).cloned()
                    })
                })
        };
        if let Some(mid) = target_msg_id {
            let react_path = format!("/v1/messages/{mid}/reactions");
            let react_body = json!({ "emoji": emoji, "shortcode": shortcode });
            let _ = state.api_post(&react_path, &react_body).await;
        }
        if remaining_text.is_empty() || is_silent_no_reply(&remaining_text) {
            debug!("handled reaction-only directive {} from ZeroClaw", emoji);
            return (StatusCode::OK, Json(json!({ "ok": true, "reacted": true })));
        }
        content = remaining_text;
    }

    if is_silent_no_reply(&content) {
        debug!("suppressed silent NO_REPLY from ZeroClaw");
        return (StatusCode::OK, Json(json!({ "ok": true, "suppressed": true })));
    }
    if is_internal_notice(&content) {
        let preview = content.lines().next().unwrap_or("").trim();
        warn!("suppressed internal health/provider notice from ZeroClaw: {}", &preview[..preview.len().min(140)]);
        return (StatusCode::OK, Json(json!({ "ok": true, "suppressed": true })));
    }

    let Some(target) = route else {
        warn!(
            "cannot resolve BotBrain Chat route for outbound ZeroClaw reply (thread_id={:?}, recipient={:?})",
            payload.thread_id, payload.recipient
        );
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "ok": false, "error": "unknown route target" })),
        );
    };

    let body = json!({
        "body": markdown_to_richtext(&content),
        "thread_root_id": target.thread_root_id,
        "broadcast_to_channel": false,
        "client_mutation_id": Uuid::new_v4().to_string(),
        "attachments": [],
    });

    let path = format!("/v1/channels/{}/messages", target.channel_id);
    match state.api_post(&path, &body).await {
        Ok(saved) => {
            let bucket = target
                .thread_root_id
                .clone()
                .unwrap_or_else(|| target.channel_id.clone());
            let room_key = make_room_key(&target.channel_id, target.thread_root_id.as_deref());
            {
                let mut map = state.unmentioned_reply_times.write().await;
                let now = Instant::now();
                let recent = map.entry(bucket).or_default();
                recent.retain(|t| now.duration_since(*t) < Duration::from_secs(60));
                recent.push(now);
            }
            state
                .last_spoke_at
                .write()
                .await
                .insert(room_key, Instant::now());
            if let Some(root) = target.thread_root_id {
                state.participated_threads.write().await.insert(root);
            }
            let msg_id = saved.get("id").and_then(|v| v.as_str()).unwrap_or("");
            info!("delivered ZeroClaw reply -> {} (msg_id={})", target.channel_id, msg_id);
            (
                StatusCode::OK,
                Json(json!({ "ok": true, "message_id": msg_id })),
            )
        }
        Err(e) => {
            error!("failed to post ZeroClaw reply to BotBrain Chat: {e}");
            (
                StatusCode::BAD_GATEWAY,
                Json(json!({ "ok": false, "error": e })),
            )
        }
    }
}

fn build_ws_url(base_url: &str, token: &str, after_seq: Option<i64>) -> Result<String, String> {
    let ws_base = if let Some(rest) = base_url.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = base_url.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        base_url.to_string()
    };
    let mut u = url::Url::parse(&format!("{ws_base}/ws")).map_err(|e| e.to_string())?;
    {
        let mut q = u.query_pairs_mut();
        q.append_pair("token", token);
        if let Some(seq) = after_seq {
            if seq > 0 {
                q.append_pair("after_seq", &seq.to_string());
            }
        }
    }
    Ok(u.to_string())
}

async fn run_ws_loop(state: Arc<SharedState>, mut last_event_seq: Option<i64>) {
    let mut backoff_secs = 2u64;
    loop {
        let ws_url = match build_ws_url(&state.cfg.bbchat_url, &state.cfg.bbchat_token, last_event_seq) {
            Ok(u) => u,
            Err(e) => {
                error!("invalid WS URL: {e}");
                tokio::time::sleep(Duration::from_secs(5)).await;
                continue;
            }
        };

        match connect_async(&ws_url).await {
            Ok((ws_stream, _)) => {
                backoff_secs = 2;
                let handle = state.bot_handle.read().await.clone();
                info!("WebSocket live for @{} (after_seq={:?})", handle, last_event_seq);
                let (mut sink, mut stream) = ws_stream.split();
                let inst_id = state.installation_id.read().await.clone();
                let hello_frame = build_ws_hello_frame(BBCHAT_CLIENT_ID, inst_id.as_deref());
                let _ = sink
                    .send(WsMessage::Text(hello_frame.to_string().into()))
                    .await;
                let (typing_tx, mut typing_rx) = mpsc::unbounded_channel::<String>();
                *state.ws_typing_tx.write().await = Some(typing_tx);

                let mut ping_interval = tokio::time::interval(Duration::from_secs(25));
                ping_interval.tick().await;

                loop {
                    tokio::select! {
                        _ = ping_interval.tick() => {
                            if sink.send(WsMessage::Text(r#"{"type":"ping"}"#.into())).await.is_err() {
                                break;
                            }
                        }
                        Some(outbound_ws) = typing_rx.recv() => {
                            if sink.send(WsMessage::Text(outbound_ws.into())).await.is_err() {
                                break;
                            }
                        }
                        frame = stream.next() => {
                            match frame {
                                Some(Ok(WsMessage::Text(txt))) => {
                                    let Ok(val) = serde_json::from_str::<Value>(&txt) else { continue };
                                    if val.get("type").and_then(|v| v.as_str()) != Some("event") {
                                        continue;
                                    }
                                    if let Some(seq) = val.get("seq").and_then(|v| v.as_i64()) {
                                        if seq > 0 {
                                            last_event_seq = Some(last_event_seq.map_or(seq, |prev| prev.max(seq)));
                                        }
                                    }
                                    let et = val.get("event_type").and_then(|v| v.as_str()).unwrap_or("");
                                    let payload = val.get("payload");
                                    if et == "channel_upserted" {
                                        if let Some(ch_val) = payload.and_then(|p| p.get("channel")) {
                                            if let Ok(ch) = serde_json::from_value::<ChannelInfo>(ch_val.clone()) {
                                                state.channels.write().await.insert(ch.id.clone(), ch);
                                            }
                                        }
                                    } else if et == "user_updated" {
                                        if let Some(u_val) = payload.and_then(|p| p.get("user")) {
                                            if let Ok(u) = serde_json::from_value::<UserInfo>(u_val.clone()) {
                                                state.users.write().await.insert(u.id.clone(), u);
                                            }
                                        }
                                    } else if et == "typing_started" {
                                        if let Some(p) = payload {
                                            let cid = p.get("channel_id").and_then(|v| v.as_str()).unwrap_or("");
                                            let uid = p.get("user_id").and_then(|v| v.as_str()).unwrap_or("");
                                            let tid = p.get("thread_root_id").and_then(|v| v.as_str()).filter(|s| !s.is_empty());
                                            let bot_uid = state.bot_user_id.read().await.clone();
                                            if !cid.is_empty() && !uid.is_empty() && uid != bot_uid {
                                                let rk = make_room_key(cid, tid);
                                                let mut map = state.peer_typing.write().await;
                                                map.entry(rk)
                                                    .or_default()
                                                    .insert(uid.to_string(), Instant::now() + Duration::from_millis(5500));
                                            }
                                        }
                                    } else if et == "message_created" {
                                        if let Some(msg) = payload.and_then(|p| p.get("message")).cloned() {
                                            let st = Arc::clone(&state);
                                            tokio::spawn(async move {
                                                st.handle_inbound_message(msg).await;
                                            });
                                        }
                                    }
                                }
                                Some(Ok(WsMessage::Ping(p))) => {
                                    let _ = sink.send(WsMessage::Pong(p)).await;
                                }
                                Some(Ok(WsMessage::Close(_))) | None => {
                                    warn!("WebSocket closed; reconnecting in {}s", backoff_secs);
                                    break;
                                }
                                Some(Err(e)) => {
                                    warn!("WebSocket error: {e}; reconnecting in {}s", backoff_secs);
                                    break;
                                }
                                _ => {}
                            }
                        }
                    }
                }
                *state.ws_typing_tx.write().await = None;
            }
            Err(e) => {
                warn!("WebSocket connect failed: {e}; retrying in {}s", backoff_secs);
            }
        }

        tokio::time::sleep(Duration::from_secs(backoff_secs)).await;
        backoff_secs = (backoff_secs * 2).min(60);
    }
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let cfg = match BridgeConfig::from_env() {
        Ok(c) => c,
        Err(e) => {
            error!("configuration error: {e}");
            std::process::exit(1);
        }
    };

    let http = Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .expect("failed to build HTTP client");

    let initial_installation_id =
        load_installation_id(&cfg.state_dir, cfg.installation_id.as_deref());

    let state = Arc::new(SharedState {
        cfg: cfg.clone(),
        http,
        installation_id: RwLock::new(initial_installation_id),
        bot_user_id: RwLock::new(String::new()),
        bot_handle: RwLock::new(String::new()),
        bot_display_name: RwLock::new(String::new()),
        channels: RwLock::new(HashMap::new()),
        users: RwLock::new(HashMap::new()),
        dedup_set: RwLock::new(HashSet::new()),
        dedup_order: RwLock::new(VecDeque::new()),
        participated_threads: RwLock::new(HashSet::new()),
        backfilled_threads: RwLock::new(HashSet::new()),
        initialized_sessions: RwLock::new(HashMap::new()),
        unmentioned_reply_times: RwLock::new(HashMap::new()),
        last_spoke_at: RwLock::new(HashMap::new()),
        peer_typing: RwLock::new(HashMap::new()),
        last_inbound_msg_id: RwLock::new(HashMap::new()),
        room_locks: RwLock::new(HashMap::new()),
        pending_batches: Mutex::new(HashMap::new()),
        ws_typing_tx: RwLock::new(None),
        route_table: RwLock::new(HashMap::new()),
    });

    // Authenticate & warm caches (retry briefly if BotBrain API is starting up)
    let mut who = None;
    for attempt in 1..=10 {
        match state.api_get("/v1/auth/whoami").await {
            Ok(v) if v.get("user").is_some() => {
                who = Some(v);
                break;
            }
            Ok(_) => warn!("whoami returned no user (attempt {attempt}/10)"),
            Err(e) => warn!("whoami failed (attempt {attempt}/10): {e}"),
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }

    let Some(who) = who else {
        error!("failed to authenticate with BotBrain Chat at {}", cfg.bbchat_url);
        std::process::exit(1);
    };

    state
        .capture_installation_id(who.get("installation_id").and_then(|v| v.as_str()))
        .await;

    let user = &who["user"];
    let uid = user["id"].as_str().unwrap_or("").to_string();
    let handle = user["handle"].as_str().unwrap_or("").to_string();
    let display_name = user["display_name"].as_str().unwrap_or(&handle).to_string();
    *state.bot_user_id.write().await = uid.clone();
    *state.bot_handle.write().await = handle.clone();
    *state.bot_display_name.write().await = display_name.clone();

    state.refresh_caches().await;

    let last_seq = match state.api_get("/v1/bootstrap").await {
        Ok(b) => b.get("latest_event_seq").and_then(|v| v.as_i64()),
        Err(_) => who.get("latest_event_seq").and_then(|v| v.as_i64()),
    };

    info!(
        "authenticated as @{} ({}, {}) on {} (seq={:?})",
        handle, display_name, uid, cfg.bbchat_url, last_seq
    );

    // Start outbound HTTP receiver for ZeroClaw [channels.webhook.bbchat].send_url
    let app = Router::new()
        .route("/health", get(handle_health))
        .route("/outbound", post(handle_outbound))
        .with_state(Arc::clone(&state));

    let listener = tokio::net::TcpListener::bind(&cfg.outbound_bind)
        .await
        .unwrap_or_else(|e| {
            error!("failed to bind outbound receiver {}: {e}", cfg.outbound_bind);
            std::process::exit(1);
        });
    info!("listening for ZeroClaw outbound replies on http://{}/outbound", cfg.outbound_bind);

    let ws_state = Arc::clone(&state);
    tokio::spawn(async move {
        run_ws_loop(ws_state, last_seq).await;
    });

    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
            info!("shutting down bbchat-zeroclaw bridge");
        })
        .await
        .expect("outbound HTTP server error");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silent_no_reply_detection() {
        assert!(is_silent_no_reply("NO_REPLY"));
        assert!(is_silent_no_reply("[[NO_REPLY]]"));
        assert!(is_silent_no_reply("  `NO_REPLY`  "));
        assert!(is_silent_no_reply("   "));
        assert!(!is_silent_no_reply("Good morning, Joe!"));
    }

    #[test]
    fn internal_health_and_error_notice_detection() {
        assert!(is_internal_notice("Compressing context..."));
        assert!(is_internal_notice("Compressing context...\n\nContext compacted."));
        assert!(is_internal_notice("Unable to compact context."));
        assert!(is_internal_notice(
            "⚠️ Error: Cannot reach the model provider at https://openrouter.ai/api/v1/chat/completions.\nDetail line"
        ));
        assert!(is_internal_notice(
            "The model request failed. Check the provider configuration or service status and try again."
        ));
        assert!(!is_internal_notice("Good afternoon, team!"));
    }

    #[test]
    fn webhook_hmac_signature_format() {
        let sig = sign_webhook_body("topsecret", br#"{"sender":"joe","content":"hi"}"#);
        assert!(sig.starts_with("sha256="));
        assert_eq!(sig.len(), 7 + 64);
    }

    #[test]
    fn route_key_roundtrip() {
        let cid = "01a29e35-0812-727d-8b30-23c72faf86fc";
        let tid = "01a29e35-0822-7473-aaef-c4ff5c19c591";
        let k1 = encode_route_key(cid, None);
        let r1 = parse_route_key(&k1).unwrap();
        assert_eq!(r1.channel_id, cid);
        assert_eq!(r1.thread_root_id, None);

        let k2 = encode_route_key(cid, Some(tid));
        let r2 = parse_route_key(&k2).unwrap();
        assert_eq!(r2.channel_id, cid);
        assert_eq!(r2.thread_root_id.as_deref(), Some(tid));
    }

    #[test]
    fn direct_vs_broadcast_mentions() {
        let ast = json!({"blocks": [{"type": "mention", "user_id": "u-123"}]});
        assert!(is_direct_mention("Hey @ada please check", None, "ada", "u-123"));
        assert!(is_direct_mention("Hey there", Some(&ast), "ada", "u-123"));
        assert!(!is_direct_mention("Hey @here check this", None, "ada", "u-123"));
        assert!(!is_direct_mention("Hey @channel update", None, "ada", "u-123"));
        assert!(!is_direct_mention("Hey @everyone!", None, "ada", "u-123"));

        assert!(is_mentioned("Hey @here check this", None, "ada", "u-123"));
        assert!(is_mentioned("Hey @channel update", None, "ada", "u-123"));
        assert!(!is_mentioned("Hey @grace only", None, "ada", "u-123"));
    }

    #[test]
    fn staggered_jitter_calculation() {
        assert_eq!(compute_stagger_delay_ms(true, false, false, 2000, 10000, 0.5), 0);
        assert_eq!(compute_stagger_delay_ms(false, true, false, 2000, 10000, 0.5), 0);
        assert_eq!(compute_stagger_delay_ms(false, false, true, 2000, 10000, 0.5), 2350);
        assert_eq!(compute_stagger_delay_ms(false, false, false, 2000, 10000, 0.0), 2000);
        assert_eq!(compute_stagger_delay_ms(false, false, false, 2000, 10000, 1.0), 10000);
    }

    #[test]
    fn reaction_directive_parsing() {
        let (r1, rem1) = extract_reaction_directive("[[REACT:👍]]");
        assert_eq!(r1, Some(("👍".to_string(), "thumbsup".to_string())));
        assert_eq!(rem1, "");

        let (r2, rem2) = extract_reaction_directive("[[REACT:white_check_mark]] Done!");
        assert_eq!(r2, Some(("✅".to_string(), "white_check_mark".to_string())));
        assert_eq!(rem2, "Done!");
    }

    #[test]
    fn live_room_tail_formatting() {
        let tail = format_live_room_tail(
            &["- Grace (@grace): Already answered!".to_string()],
            &["Nikola (@nikola)".to_string()],
        );
        assert!(tail.contains("[room activity while you waited]"));
        assert!(tail.contains("- Grace (@grace): Already answered!"));
        assert!(tail.contains("[[REACT:👍]]"));
        assert!(tail.contains("NO_REPLY"));
        assert!(tail.contains("[currently typing: Nikola (@nikola)]"));
    }

    #[test]
    fn client_id_and_installation_id_persistence() {
        assert_eq!(BBCHAT_CLIENT_ID, "bbchat-zeroclaw/0.1.0");
        assert_eq!(
            normalize_installation_id("  k7m9p2x4qr\n").as_deref(),
            Some("K7M9P2X4QR")
        );
        assert_eq!(normalize_installation_id("short"), None);
        assert_eq!(normalize_installation_id("bad-id!"), None);
        assert_eq!(normalize_installation_id("AAAAAAAAAAAAAAAAA"), None);

        let tmp = std::env::temp_dir().join(format!("bbchat-zeroclaw-test-{}", Uuid::new_v4()));
        assert_eq!(load_installation_id(&tmp, None), None);
        assert_eq!(
            save_installation_id(&tmp, "k7m9p2x4qr").as_deref(),
            Some("K7M9P2X4QR")
        );
        assert_eq!(
            fs::read_to_string(tmp.join(INSTALLATION_ID_FILENAME))
                .unwrap()
                .trim(),
            "K7M9P2X4QR"
        );
        assert_eq!(
            load_installation_id(&tmp, None).as_deref(),
            Some("K7M9P2X4QR")
        );
        assert_eq!(
            load_installation_id(&tmp, Some("abc12345")).as_deref(),
            Some("ABC12345")
        );
        let _ = fs::remove_dir_all(&tmp);

        assert_eq!(
            build_ws_hello_frame(BBCHAT_CLIENT_ID, None),
            json!({ "type": "hello", "client": "bbchat-zeroclaw/0.1.0" })
        );
        assert_eq!(
            build_ws_hello_frame(BBCHAT_CLIENT_ID, Some("k7m9p2x4qr")),
            json!({
                "type": "hello",
                "client": "bbchat-zeroclaw/0.1.0",
                "installation_id": "K7M9P2X4QR"
            })
        );
    }
}
