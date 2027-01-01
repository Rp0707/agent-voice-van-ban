#!/usr/bin/env bash
# 1-command zero-Rust auto-setup & verification script for VNBot / AI Agents.
# Starts tinyasr-meeting in the background (idempotent), verifies /api/health, /v1/models, /mcp,
# checks Meet audio capture capability, and prints a ready-to-share Vietnamese handoff summary.
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
HOST="${TINYASR_HOST:-127.0.0.1}"
PORT="${TINYASR_PORT:-8787}"
THREADS="${TINYASR_THREADS:-4}"
MODELS_DIR="${TINYASR_MODELS_DIR:-$ROOT_DIR/models}"
LOG_FILE="${TINYASR_LOG:-/tmp/tinyasr-meeting.log}"
PID_FILE="${TINYASR_PID:-/tmp/tinyasr-meeting-${PORT}.pid}"
BASE_URL="http://${HOST}:${PORT}"
FORCE_RESTART="${TINYASR_RESTART:-0}"
for arg in "$@"; do
  if [[ "$arg" == "--restart" ]]; then
    FORCE_RESTART="1"
  fi
done

is_healthy() {
  curl -fsS --max-time 2 "${BASE_URL}/api/health" >/dev/null 2>&1
}

if [[ "$FORCE_RESTART" == "1" ]] && is_healthy; then
  echo "[auto-setup] Đang khởi động lại tiến trình tinyasr-meeting cũ để nạp bản cập nhật mới..."
  if [[ -f "$PID_FILE" ]]; then
    kill "$(cat "$PID_FILE" 2>/dev/null || true)" 2>/dev/null || true
    rm -f "$PID_FILE"
  fi
  pkill -f "tinyasr-meeting.*--port ${PORT}" 2>/dev/null || true
  sleep 0.5
fi

if is_healthy; then
  echo "[auto-setup] Server đã chạy sẵn tại ${BASE_URL} (tái sử dụng tiến trình hiện tại; truyền --restart nếu muốn nạp binary mới)."
else
  echo "[auto-setup] Đang khởi động tinyasr-meeting nền tại ${BASE_URL} (không cần cargo/Rust)..."
  nohup env \
    TINYASR_HOST="$HOST" \
    TINYASR_PORT="$PORT" \
    TINYASR_THREADS="$THREADS" \
    TINYASR_MODELS_DIR="$MODELS_DIR" \
    bash "$ROOT_DIR/scripts/vnbot-start.sh" >"$LOG_FILE" 2>&1 </dev/null &
  echo $! >"$PID_FILE"

  READY=0
  for _ in $(seq 1 40); do
    if is_healthy; then
      READY=1
      break
    fi
    sleep 0.25
  done

  if [[ "$READY" -ne 1 ]]; then
    echo "[auto-setup] LỖI: Server không lên được sau 10 giây. 20 dòng log cuối:" >&2
    tail -n 20 "$LOG_FILE" >&2 || true
    exit 1
  fi
fi

HEALTH_JSON="$(curl -fsS --max-time 3 "${BASE_URL}/api/health")"
MODELS_OK="FAIL"
if curl -fsS --max-time 3 "${BASE_URL}/v1/models" | grep -q "tinyasr-auto"; then
  MODELS_OK="OK"
fi

MCP_OK="FAIL"
if curl -fsS --max-time 3 -X POST "${BASE_URL}/mcp" \
  -H "Content-Type: application/json" \
  -d '{"jsonrpc":"2.0","id":1,"method":"tools/list"}' | grep -q "meeting_delta"; then
  MCP_OK="OK"
fi

CAPTURE_TOOL="none"
if command -v parec >/dev/null 2>&1; then
  CAPTURE_TOOL="parec (PulseAudio)"
elif command -v pw-record >/dev/null 2>&1; then
  CAPTURE_TOOL="pw-record (PipeWire)"
fi

VERSION="$(printf '%s' "$HEALTH_JSON" | sed -n 's/.*"version":"\([^"]*\)".*/\1/p')"
LANG_COUNT="$(printf '%s' "$HEALTH_JSON" | tr ',' '\n' | grep -c '"supported_langs"\|^"' || true)"

cat <<EOF

================ VNBOT AUTO-SETUP REPORT ================
STATUS: READY
SERVER_URL: ${BASE_URL}
VERSION: ${VERSION:-0.3.0-beta.1}
HEALTH_CHECK: OK (${BASE_URL}/api/health)
OPENAI_STT_CHECK: ${MODELS_OK} (${BASE_URL}/v1/models & ${BASE_URL}/v1/audio/transcriptions)
MCP_SERVER_CHECK: ${MCP_OK} (${BASE_URL}/mcp — tools: meeting_delta, meeting_context, meeting_summary_input, meeting_status)
AUDIO_CAPTURE_TOOL: ${CAPTURE_TOOL}
LOG_FILE: ${LOG_FILE}

--- HƯỚNG DẪN KẾT NỐI TRONG GIAO DIỆN VNBOT (ƯU TIÊN API — 0 TOKEN KHI NGHE HỌP) ---
1. [KHUYÊN DÙNG — ÍT TOKEN NHẤT] Gắn STT API cục bộ cho "Ghi âm cuộc họp trực tiếp" & Giọng nói:
   VNBot -> Cài đặt -> Giọng nói -> OpenAI-Compatible:
   - Base URL: ${BASE_URL}/v1
   - Model:    tinyasr-auto (hoặc tinyasr-vi)

2. API đọc nhanh 1 lần khi hỏi & Webhook tự đẩy (KHÔNG lặp vòng LLM):
   - Đọc 1 lần:  GET  ${BASE_URL}/api/agent/delta?room=default&max_tokens=350&format=text
   - Chờ sự kiện: GET ${BASE_URL}/api/agent/wait?room=default&watch=VNBot&timeout=25&format=text
   - Đẩy Webhook: POST ${BASE_URL}/api/hooks  {"room":"default","url":"...","watch":["VNBot","deadline"]}

3. (Tùy chọn trên Desktop / Self-host) Cài Plugin MCP:
   VNBot -> Kết nối ứng dụng -> + -> Từ GitHub -> dán URL:
   https://github.com/Rp0707/agent-voice-van-ban#vnbot-plugin

4. Màn hình đọc phụ đề trực tiếp:
   ${BASE_URL}/

5. Nếu đang mở Google Meet/Zoom trên trình duyệt máy bot, chạy thêm để đẩy tiếng vào:
   bash ./scripts/vnbot-meet-capture.sh --room default --lang auto-turn
=========================================================
EOF
