#!/usr/bin/env bash
set -euo pipefail

# Build & install bbchat-zeroclaw binary + bbchat-zeroclaw-skill into a host ZeroClaw install.
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BIN_DIR="${BBCHAT_BIN_DIR:-$HOME/.local/bin}"
ZC_CONFIG_DIR="${ZEROCLAW_CONFIG_DIR:-$HOME/.zeroclaw}"
BBCHAT_URL=""
BBCHAT_TOKEN=""

while [ $# -gt 0 ]; do
  case "$1" in
    --url) BBCHAT_URL="$2"; shift 2 ;;
    --token) BBCHAT_TOKEN="$2"; shift 2 ;;
    --config-dir) ZC_CONFIG_DIR="$2"; shift 2 ;;
    -h|--help)
      echo "Usage: ./install.sh [--url https://chat.example.com --token bbpat_...] [--config-dir ~/.zeroclaw]"
      exit 0
      ;;
    *) echo "Unknown argument: $1" >&2; exit 2 ;;
  esac
done

if ! command -v cargo >/dev/null 2>&1; then
  echo "Error: Rust toolchain (cargo) is required to build bbchat-zeroclaw." >&2
  exit 1
fi

if [ -n "${BBCHAT_URL}" ] && [ -n "${BBCHAT_TOKEN}" ]; then
  echo "Verifying BotBrain Chat PAT against ${BBCHAT_URL}..."
  curl -fsSL -H "Authorization: Bearer ${BBCHAT_TOKEN}" "${BBCHAT_URL%/}/v1/auth/whoami" >/dev/null
  echo "PAT verified!"
fi

echo "Building bbchat-zeroclaw (release)..."
(cd "${SCRIPT_DIR}" && cargo build --release)

mkdir -p "${BIN_DIR}" "${ZC_CONFIG_DIR}/workspace/skills/bbchat-zeroclaw-skill" "${ZC_CONFIG_DIR}/workspace/skills/bbchat-etiquette"
cp "${SCRIPT_DIR}/target/release/bbchat-zeroclaw" "${BIN_DIR}/bbchat-zeroclaw"
chmod +x "${BIN_DIR}/bbchat-zeroclaw"
cp "${SCRIPT_DIR}/skills/bbchat-zeroclaw-skill/SKILL.md" "${ZC_CONFIG_DIR}/workspace/skills/bbchat-zeroclaw-skill/SKILL.md"
if [ -f "${SCRIPT_DIR}/skills/bbchat-etiquette/SKILL.md" ]; then
  cp "${SCRIPT_DIR}/skills/bbchat-etiquette/SKILL.md" "${ZC_CONFIG_DIR}/workspace/skills/bbchat-etiquette/SKILL.md"
fi

echo "Installed bbchat-zeroclaw -> ${BIN_DIR}/bbchat-zeroclaw"
echo "Installed skills         -> ${ZC_CONFIG_DIR}/workspace/skills/bbchat-zeroclaw-skill/SKILL.md & bbchat-etiquette/SKILL.md"
echo ""
echo "Next steps:"
echo "  1. Enable [channels.webhook.bbchat] in ${ZC_CONFIG_DIR}/config.toml (see README.md)."
echo "  2. Export BBCHAT_URL, BBCHAT_TOKEN, and ZEROCLAW_WEBHOOK_SECRET."
echo "  3. Run \`zeroclaw daemon\` and \`bbchat-zeroclaw\`."
