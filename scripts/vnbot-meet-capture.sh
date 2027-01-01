#!/usr/bin/env bash
# Captures live browser/meeting audio (Google Meet / Zoom / Teams) inside VNBot's Linux computer
# via PulseAudio (`parec`) or PipeWire (`pw-record`) and streams 16kHz mono PCM to tinyasr-meeting.
set -euo pipefail

SERVER="${TINYASR_WS:-ws://127.0.0.1:8787}"
ROOM="default"
SPEAKER="meet"
NAME="Cuộc họp"
LANG="auto-turn"
SOURCE=""

while [[ $# -gt 0 ]]; do
  case "$1" in
    --server) SERVER="$2"; shift 2 ;;
    --room) ROOM="$2"; shift 2 ;;
    --speaker) SPEAKER="$2"; shift 2 ;;
    --name) NAME="$2"; shift 2 ;;
    --lang) LANG="$2"; shift 2 ;;
    --source) SOURCE="$2"; shift 2 ;;
    -h|--help)
      echo "Usage: $0 [--server ws://127.0.0.1:8787] [--room default] [--speaker meet] [--name 'Cuộc họp'] [--lang auto-turn] [--source <pulse_monitor>]"
      exit 0
      ;;
    *) shift ;;
  esac
done

if [[ -z "$SOURCE" ]] && command -v pactl >/dev/null 2>&1; then
  DEFAULT_SINK="$(pactl get-default-sink 2>/dev/null || true)"
  if [[ -n "$DEFAULT_SINK" ]]; then
    SOURCE="${DEFAULT_SINK}.monitor"
  fi
fi

if command -v parec >/dev/null 2>&1; then
  REC_CMD=(parec --format=s16le --rate=16000 --channels=1 --latency-msec=60)
  [[ -n "$SOURCE" ]] && REC_CMD+=(-d "$SOURCE")
elif command -v pw-record >/dev/null 2>&1; then
  REC_CMD=(pw-record --format=s16 --rate=16000 --channels=1 -)
else
  echo "[vnbot-meet-capture] ERROR: Neither parec (PulseAudio) nor pw-record (PipeWire) found." >&2
  exit 1
fi

echo "[vnbot-meet-capture] Streaming system/Meet audio (${SOURCE:-default}) -> ${SERVER}/ws/audio (room=${ROOM}, lang=${LANG})"

"${REC_CMD[@]}" | python3 - "$SERVER" "$ROOM" "$SPEAKER" "$NAME" "$LANG" <<'PY'
import base64, hashlib, os, socket, struct, sys, urllib.parse

server, room, speaker, name, lang = sys.argv[1:6]
u = urllib.parse.urlparse(server)
host = u.hostname or "127.0.0.1"
port = u.port or 8787
qs = urllib.parse.urlencode({
    "room": room, "speaker": speaker, "name": name,
    "lang": lang, "rate": "16000", "channels": "1", "format": "s16le",
})
path = f"/ws/audio?{qs}"

sock = socket.create_connection((host, port), timeout=10)
key = base64.b64encode(os.urandom(16)).decode()
req = (
    f"GET {path} HTTP/1.1\r\nHost: {host}:{port}\r\n"
    f"Upgrade: websocket\r\nConnection: Upgrade\r\n"
    f"Sec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
)
sock.sendall(req.encode())
resp = b""
while b"\r\n\r\n" not in resp:
    chunk = sock.recv(1024)
    if not chunk:
        raise RuntimeError("WebSocket handshake failed")
    resp += chunk
if b"101" not in resp.split(b"\r\n", 1)[0]:
    raise RuntimeError(f"Handshake rejected: {resp[:120]!r}")

def send_bin(data: bytes):
    mask = os.urandom(4)
    n = len(data)
    hdr = bytearray([0x82])
    if n < 126:
        hdr.append(0x80 | n)
    elif n < 65536:
        hdr.append(0x80 | 126)
        hdr.extend(struct.pack("!H", n))
    else:
        hdr.append(0x80 | 127)
        hdr.extend(struct.pack("!Q", n))
    hdr.extend(mask)
    masked = bytes(b ^ mask[i & 3] for i, b in enumerate(data))
    sock.sendall(bytes(hdr) + masked)

stdin = sys.stdin.buffer
CHUNK = 3200  # 100 ms @ 16kHz s16le mono
try:
    while True:
        buf = stdin.read(CHUNK)
        if not buf:
            break
        send_bin(buf)
except (KeyboardInterrupt, BrokenPipeError):
    pass
finally:
    sock.close()
PY
