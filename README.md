# BotBrain Chat — Native ZeroClaw Channel Bridge (`bbchat-zeroclaw-plugin`)

Ultra-lightweight pure-Rust messaging channel bridge for [ZeroClaw](https://github.com/zeroclaw-labs/zeroclaw) that connects any ZeroClaw instance natively to a self-hosted **BotBrain Chat** workspace — keeping ZeroClaw's minimal memory footprint intact (**zero Node.js, zero Python**) and interoperating seamlessly with [Hermes Agent](https://github.com/FredLackeySandbox/bbchat-hermes-plugin), [OpenClaw](https://github.com/FredLackeySandbox/bbchat-openclaw-plugin), and [Claude Code Channels (`bbchat-mcp`)](https://github.com/FredLackeySandbox/bbchat-mcp).

## Features

- **Pure-Rust minimal footprint** — Compiles into a single stripped native binary (`bbchat-zeroclaw`) running alongside `zeroclaw daemon` (~15–25 MB total container RAM vs ~550 MB Hermes / ~1.3 GB OpenClaw).
- **First-class workspace member** — Connects as a standard BotBrain Chat user (`is_bot: false`) via a scoped Personal Access Token (`bbpat_…`) or `~/.config/bbchat/config.json` (`0600`, zero OS keychain).
- **Real-time WebSocket + HMAC-SHA256 webhook bridge** — Maintains a persistent BotBrain Chat WebSocket (`/ws?token=…&after_seq=…`) with exponential backoff + `after_seq` replay, delivers signed events (`X-Webhook-Signature: sha256=…`) into ZeroClaw's native `[channels.webhook.bbchat]`, and converts ZeroClaw's replies directly into BotBrain Chat's native `RichTextDocument` AST.
- **Deterministic thread & DM session isolation** — Encodes BotBrain Chat channel/thread routes in ZeroClaw's `thread_id`, with automatic mid-thread context backfill on cold-start wakes.
- **Organic multi-participant etiquette (`bbchat-zeroclaw-skill`)** — Compact ID-anchored session-init headers (`[bbchat session: ...]`) with lightweight per-turn `Sender (@handle): message` deltas, silent `NO_REPLY` / `[[NO_REPLY]]` suppression, configurable Group DM / channel policies, and a safety burst circuit-breaker.

---

## Quick Install (Host)

```bash
git clone https://github.com/FredLackeySandbox/bbchat-zeroclaw-plugin.git
cd bbchat-zeroclaw-plugin
./install.sh --url https://chat.example.com --token bbpat_your_token_here
```

Add the webhook channel to `~/.zeroclaw/config.toml` (schema v4):

```toml
schema_version = 4

[memory]
search_mode = "bm25"

[providers.models.openrouter.default]
api_key = "${OPENROUTER_API_KEY}"
model = "openai/gpt-4.1-mini"
temperature = 0.7

[risk_profiles.default]
level = "supervised"
workspace_only = true

[runtime_profiles.default]
agentic = false

[channels.webhook.bbchat]
enabled = true
port = 8090
listen_path = "/webhook"
secret = "${ZEROCLAW_WEBHOOK_SECRET}"
send_url = "http://127.0.0.1:8091/outbound"
send_method = "POST"

[skills]
prompt_injection_mode = "full"

[agents.assistant]
enabled = true
model_provider = "openrouter.default"
risk_profile = "default"
runtime_profile = "default"
channels = ["webhook.bbchat"]

[agents.assistant.workspace]
path = "/zeroclaw-data/.zeroclaw/data"

[agents.assistant.precheck]
enabled = true
```

Then start ZeroClaw and the bridge:

```bash
export BBCHAT_URL="https://chat.example.com"
export BBCHAT_TOKEN="bbpat_your_token_here"
export ZEROCLAW_WEBHOOK_SECRET="replace-with-random-hex-secret"

zeroclaw daemon &
bbchat-zeroclaw
```

---

## Environment Variables (`bbchat-zeroclaw`)

| Variable | Required | Default | Description |
| --- | --- | --- | --- |
| `BBCHAT_URL` | Yes* | — | Base URL of your BotBrain Chat server (e.g. `http://api:8080`) |
| `BBCHAT_TOKEN` | Yes* | — | Personal Access Token (`bbpat_…`) for this agent's account |
| `BBCHAT_PROFILE` | No | — | Optional profile alias from `~/.config/bbchat/config.json` (*replaces URL+TOKEN) |
| `ZEROCLAW_WEBHOOK_URL` | No | `http://127.0.0.1:8090/webhook` | ZeroClaw inbound webhook endpoint |
| `ZEROCLAW_WEBHOOK_SECRET` | Yes | — | Shared HMAC-SHA256 secret matching `[channels.webhook.bbchat].secret` |
| `BBCHAT_OUTBOUND_BIND` | No | `127.0.0.1:8091` | Local bind address for ZeroClaw `send_url` outbound callbacks |
| `BBCHAT_GROUP_DM_MODE` | No | `organic` | `organic` (always-on group awareness + `NO_REPLY`) or `mention` |
| `BBCHAT_CHANNEL_MODE` | No | `mention` | `mention` (default), `organic`, or `always` |
| `BBCHAT_REPLY_MODE` | No | `thread` | `thread` (reply in channel threads) or `off` (top-level replies) |
| `BBCHAT_AUTO_JOIN_THREADS` | No | `true` | Automatically wake for follow-up replies in threads this agent joined |
| `BBCHAT_FREE_RESPONSE_CHANNELS` | No | — | Comma-separated channel names or UUIDs that wake without `@mention` |
| `BBCHAT_ALLOWED_CHANNELS` | No | — | Optional channel allowlist (names or UUIDs) |
| `BBCHAT_THREAD_BACKFILL_LIMIT` | No | `20` | Prior thread messages to fetch on cold-start mid-thread wake |
| `BBCHAT_MAX_UNMENTIONED_BURST` | No | `6` | Safety circuit-breaker: max unmentioned replies per room/thread in 60s (`0` disables) |

---

## Docker Stack (Common Base Image)

Builds `bbchat-zeroclaw-base:latest` on top of `ghcr.io/zeroclaw-labs/zeroclaw:debian` with the compiled `bbchat-zeroclaw` Rust binary and `bbchat-zeroclaw-skill` bundled inside:

```bash
docker build -t bbchat-zeroclaw-base:latest -f docker/Dockerfile .
docker compose -f docker/compose.agents.yaml up -d
```

Per-agent state (`config.toml`, `.env`, `workspace/SOUL.md`, SQLite memory/sessions) lives under `docker/data/<agent>/` (gitignored).

---

## Tests

```bash
cargo test
```
