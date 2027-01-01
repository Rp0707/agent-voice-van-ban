#!/usr/bin/env bash
# Zero-Rust launcher for VNBot sandbox & local machines.
# 1. Uses existing ./bin/tinyasr-meeting or ./target/release/tinyasr-meeting if present.
# 2. Otherwise downloads prebuilt Linux/macOS binary from GitHub Releases (no cargo/Rust needed!).
# 3. Falls back to `cargo build --release` only if cargo is installed locally.
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
HOST="${TINYASR_HOST:-127.0.0.1}"
PORT="${TINYASR_PORT:-8787}"
THREADS="${TINYASR_THREADS:-4}"
MODELS_DIR="${TINYASR_MODELS_DIR:-$ROOT_DIR/models}"
REPO="Rp0707/agent-voice-van-ban"

BIN=""
if [[ -x "$ROOT_DIR/bin/tinyasr-meeting" ]]; then
  BIN="$ROOT_DIR/bin/tinyasr-meeting"
elif [[ -x "$ROOT_DIR/target/release/tinyasr-meeting" ]]; then
  BIN="$ROOT_DIR/target/release/tinyasr-meeting"
fi

if [[ -z "$BIN" ]]; then
  OS="$(uname -s | tr '[:upper:]' '[:lower:]')"
  ARCH="$(uname -m)"
  ASSET=""
  if [[ "$OS" == "linux" && ( "$ARCH" == "x86_64" || "$ARCH" == "amd64" ) ]]; then
    ASSET="tinyasr-meeting-linux-x86_64"
  elif [[ "$OS" == "linux" && ( "$ARCH" == "aarch64" || "$ARCH" == "arm64" ) ]]; then
    ASSET="tinyasr-meeting-linux-aarch64"
  elif [[ "$OS" == "darwin" && "$ARCH" == "arm64" ]]; then
    ASSET="tinyasr-meeting-macos-arm64"
  fi

  if [[ -n "$ASSET" ]]; then
    mkdir -p "$ROOT_DIR/bin"
    URL="https://github.com/$REPO/releases/latest/download/$ASSET"
    echo "[vnbot-start] Downloading prebuilt binary ($ASSET) — no Rust/cargo required..."
    if curl -fsSL "$URL" -o "$ROOT_DIR/bin/tinyasr-meeting"; then
      chmod +x "$ROOT_DIR/bin/tinyasr-meeting"
      BIN="$ROOT_DIR/bin/tinyasr-meeting"
    else
      rm -f "$ROOT_DIR/bin/tinyasr-meeting"
    fi
  fi
fi

if [[ -z "$BIN" ]]; then
  if command -v cargo >/dev/null 2>&1; then
    echo "[vnbot-start] Prebuilt binary not available yet; building with cargo --release..."
    (cd "$ROOT_DIR" && cargo build --release --bin tinyasr-meeting)
    BIN="$ROOT_DIR/target/release/tinyasr-meeting"
  else
    echo "[vnbot-start] ERROR: No prebuilt binary found and cargo/Rust is not installed." >&2
    echo "Download the binary from https://github.com/$REPO/releases or install Rust." >&2
    exit 1
  fi
fi

exec "$BIN" \
  --host "$HOST" \
  --port "$PORT" \
  --models-dir "$MODELS_DIR" \
  --threads "$THREADS" \
  "$@"
