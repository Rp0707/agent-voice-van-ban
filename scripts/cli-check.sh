#!/usr/bin/env bash
# Automated CLI verification gate (run before every git push).
# Converts prose rules into hard automated checks so regressions fail fast.
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

echo "[1/6] Checking shell script syntax..."
bash -n scripts/vnbot-start.sh scripts/vnbot-auto-setup.sh scripts/vnbot-meet-capture.sh scripts/cli-check.sh

echo "[2/7] Checking JS/Node syntax..."
node --check plugins/browser_bot/meet_webrtc_hook.js
node --check plugins/node/tinyasr_meeting_plugin.mjs
node --check scripts/vnbot-cdp-bridge.mjs

echo "[3/6] Checking Python syntax..."
python3 -m py_compile plugins/python/tinyasr_meeting_plugin.py

echo "[4/6] Validating VNBot plugin manifest & MCP JSON..."
python3 -c '
import json, pathlib
p = json.loads(pathlib.Path("vnbot-plugin/plugin.json").read_text())
m = json.loads(pathlib.Path("vnbot-plugin/mcp.json").read_text())
assert p["name"] == "agent-voice-van-ban", "invalid plugin name"
assert m["mcpServers"]["agent-voice-van-ban"]["type"] == "http", "must be streamable http"
assert m["mcpServers"]["agent-voice-van-ban"]["url"].startswith("http://127.0.0.1:"), "must be loopback"
'

echo "[5/6] Checking docs/scripts for broken /tree/feat/ plugin URL..."
if rg -n --glob '!cli-check.sh' "tree/feat/meeting-plugin/vnbot-plugin" AGENTS.md README.md scripts/ vnbot-plugin/ 2>/dev/null; then
  echo "FAIL: Use #vnbot-plugin instead of /tree/feat/meeting-plugin/vnbot-plugin (VNBot splits slashes in /tree/)." >&2
  exit 1
fi

echo "[6/7] Scanning tracked files for leaked API keys, passwords, or .env files..."
if git ls-files | rg -i "(^|/)\.env(\.|$)|\.pem$|\.key$|\.p12$" 2>/dev/null; then
  echo "FAIL: Sensitive file (.env / .pem / .key) is tracked in git!" >&2
  exit 1
fi
if rg -n --glob '!models/**' --glob '!bin/**' --glob '!target/**' --glob '!scripts/cli-check.sh' \
  "(ghp_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}|sk-[A-Za-z0-9]{20,}|AIza[0-9A-Za-z_-]{25,}|whsec_[A-Za-z0-9]{12,}|BEGIN (RSA|OPENSSH|EC|PGP) PRIVATE KEY|AKIA[0-9A-Z]{16})" . 2>/dev/null; then
  echo "FAIL: Potential API key or secret detected in repository!" >&2
  exit 1
fi

echo "[7/7] Checking Linux binary & Rust tests..."
if [[ "$(uname -s)" == "Linux" && -x bin/tinyasr-meeting ]]; then
  if ! ./bin/tinyasr-meeting --version >/dev/null 2>&1; then
    echo "WARN: bin/tinyasr-meeting requires newer host libc; scripts/vnbot-start.sh will auto-fallback to portable musl release/cargo."
  else
    ./bin/tinyasr-meeting --version
  fi
fi
if command -v cargo >/dev/null 2>&1; then
  cargo test --quiet --lib meeting
  cargo test --quiet --bin tinyasr-meeting
fi

echo "ALL CLI CHECKS PASSED!"
