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

can_run_bin() {
  local candidate="$1"
  [[ -x "$candidate" ]] && "$candidate" --version >/dev/null 2>&1
}

BIN=""
if can_run_bin "$ROOT_DIR/target/release/tinyasr-meeting"; then
  BIN="$ROOT_DIR/target/release/tinyasr-meeting"
elif can_run_bin "$ROOT_DIR/bin/tinyasr-meeting"; then
  BIN="$ROOT_DIR/bin/tinyasr-meeting"
elif [[ -x "$ROOT_DIR/bin/tinyasr-meeting" ]]; then
  echo "[vnbot-start] Local bin/tinyasr-meeting cannot run on this host libc (e.g. older GLIBC); resolving portable binary..." >&2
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
    DL_TMP="$ROOT_DIR/bin/.tinyasr-meeting.download"
    URL="https://github.com/$REPO/releases/latest/download/$ASSET"
    echo "[vnbot-start] Downloading prebuilt binary ($ASSET) — no Rust/cargo required..."
    if ! (curl -fsSL "$URL" -o "$DL_TMP" && chmod +x "$DL_TMP" && can_run_bin "$DL_TMP"); then
      FALLBACK_URL="$(curl -fsSL "https://api.github.com/repos/$REPO/releases?per_page=1" 2>/dev/null | grep -oE "https://github.com/$REPO/releases/download/[^\"]+/$ASSET" | head -n 1 || true)"
      if [[ -n "$FALLBACK_URL" ]]; then
        curl -fsSL "$FALLBACK_URL" -o "$DL_TMP" && chmod +x "$DL_TMP" || true
      fi
    fi
    if can_run_bin "$DL_TMP"; then
      mv -f "$DL_TMP" "$ROOT_DIR/bin/tinyasr-meeting"
      BIN="$ROOT_DIR/bin/tinyasr-meeting"
    else
      rm -f "$DL_TMP"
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
