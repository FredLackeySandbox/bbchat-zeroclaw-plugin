#!/bin/sh
# Boot wrapper inside bbchat-zeroclaw-base:latest.
# Syncs the organic bbchat-zeroclaw-skill into the ZeroClaw workspace, starts
# `zeroclaw daemon`, starts the pure-Rust `bbchat-zeroclaw` WebSocket/webhook bridge,
# and forwards SIGTERM/SIGINT cleanly so ZeroClaw flushes SQLite on shutdown.
set -eu

CONFIG_DIR="${ZEROCLAW_CONFIG_DIR:-/zeroclaw-data/.zeroclaw}"
WORKSPACE_DIR="${ZEROCLAW_WORKSPACE_DIR:-${CONFIG_DIR}/data}"
SKILL_DIR="${WORKSPACE_DIR}/skills/bbchat-zeroclaw-skill"
ETIQUETTE_SKILL_DIR="${WORKSPACE_DIR}/skills/bbchat-etiquette"

mkdir -p "${SKILL_DIR}" "${ETIQUETTE_SKILL_DIR}"
cp /opt/bbchat-zeroclaw-src/skills/bbchat-zeroclaw-skill/SKILL.md "${SKILL_DIR}/SKILL.md"
if [ -f /opt/bbchat-zeroclaw-src/skills/bbchat-etiquette/SKILL.md ]; then
  cp /opt/bbchat-zeroclaw-src/skills/bbchat-etiquette/SKILL.md "${ETIQUETTE_SKILL_DIR}/SKILL.md"
fi
echo "[bbchat-zeroclaw-boot] Synced skills -> ${SKILL_DIR}/SKILL.md, ${ETIQUETTE_SKILL_DIR}/SKILL.md"

zeroclaw --config-dir "${CONFIG_DIR}" -v --log-level info daemon &
ZC_PID=$!

# Start the BotBrain Chat WS <-> ZeroClaw webhook bridge alongside the daemon
bbchat-zeroclaw &
BRIDGE_PID=$!

cleanup() {
  echo "[bbchat-zeroclaw-boot] Caught shutdown signal, stopping bridge and zeroclaw..."
  kill -TERM "${BRIDGE_PID}" "${ZC_PID}" 2>/dev/null || true
  wait "${BRIDGE_PID}" 2>/dev/null || true
  wait "${ZC_PID}" 2>/dev/null || true
  exit 0
}

trap cleanup INT TERM

# Wait for either process to exit; if one dies, stop the other so Docker restarts cleanly
while kill -0 "${ZC_PID}" 2>/dev/null && kill -0 "${BRIDGE_PID}" 2>/dev/null; do
  sleep 1
done

echo "[bbchat-zeroclaw-boot] A child process exited; shutting down container..."
cleanup
