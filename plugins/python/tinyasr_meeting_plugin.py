"""
TinyASR Real-Time Meeting Plugin SDK for Python Agent Bots.

Zero external dependencies (uses Python 3 standard library only: socket, struct,
urllib, threading, wave) — drops directly into LiveKit Agents, Pipecat, Discord/Zoom/Meet
bots, LangChain / AutoGen / MCP agents without requiring extra pip packages.

Quick Example:
--------------
    from tinyasr_meeting_plugin import TinyASRMeetingPlugin

    plugin = TinyASRMeetingPlugin("http://127.0.0.1:8787", room="daily-standup")
    plugin.update_context(
        title="Sprint Planning",
        agenda="Review Kubernetes deployment & API latency",
        hotwords=["TinyASR", "Kubernetes", "Antigravity"],
    )

    @plugin.on_partial
    def handle_partial(ev):
        print(f"[LIVE {ev['speaker_name']}] {ev['full_text']}", end="\\r")

    @plugin.on_commit
    def handle_commit(utt):
        print(f"\\n[{utt['timestamp']}] {utt['speaker_name']} ({utt['lang']}): {utt['text']}")

    @plugin.on_turn_end
    def handle_turn_end(ev):
        if ev["probability"] > 0.6:
            llm_prompt_ctx = plugin.get_llm_context(limit=30)
            # Feed `llm_prompt_ctx` into your Agent Bot LLM!

    plugin.start_event_listener()
    track = plugin.open_speaker_track("speaker-minh", speaker_name="Minh", lang="auto-turn", sample_rate=48000)
    track.push_pcm(pcm_48k_s16le_bytes)
"""

from __future__ import annotations

import argparse
import base64
import json
import os
import socket
import struct
import threading
import time
import urllib.parse
import urllib.request
import wave
from typing import Any, Callable, Dict, Iterable, List, Optional


class _MiniWebSocket:
    """Minimal RFC 6455 WebSocket client built purely on Python's standard `socket`."""

    def __init__(self, ws_url: str, timeout: float = 15.0) -> None:
        parsed = urllib.parse.urlparse(ws_url)
        if parsed.scheme not in ("ws", "http"):
            raise ValueError(f"Unsupported scheme in {ws_url} (use ws://host:port/...)")
        host = parsed.hostname or "127.0.0.1"
        port = parsed.port or 80
        path = parsed.path or "/"
        if parsed.query:
            path = f"{path}?{parsed.query}"

        self._sock = socket.create_connection((host, port), timeout=timeout)
        self._sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        self._write_lock = threading.Lock()
        self._closed = False

        key = base64.b64encode(os.urandom(16)).decode("ascii")
        req = (
            f"GET {path} HTTP/1.1\r\n"
            f"Host: {host}:{port}\r\n"
            f"Upgrade: websocket\r\n"
            f"Connection: Upgrade\r\n"
            f"Sec-WebSocket-Key: {key}\r\n"
            f"Sec-WebSocket-Version: 13\r\n\r\n"
        )
        self._sock.sendall(req.encode("ascii"))

        resp = b""
        while b"\r\n\r\n" not in resp:
            chunk = self._sock.recv(1024)
            if not chunk:
                raise ConnectionError("WebSocket handshake closed unexpectedly")
            resp += chunk
        header_bytes, self._rx_buf = resp.split(b"\r\n\r\n", 1)
        status_line = header_bytes.split(b"\r\n", 1)[0].decode("latin1")
        if " 101 " not in status_line:
            raise ConnectionError(f"WebSocket handshake failed: {status_line}")
        self._sock.settimeout(None)

    def _recv_exact(self, n: int) -> bytes:
        while len(self._rx_buf) < n:
            chunk = self._sock.recv(max(4096, n - len(self._rx_buf)))
            if not chunk:
                raise EOFError("WebSocket closed")
            self._rx_buf += chunk
        out = self._rx_buf[:n]
        self._rx_buf = self._rx_buf[n:]
        return out

    def send_frame(self, opcode: int, payload: bytes) -> None:
        if self._closed:
            return
        mask = os.urandom(4)
        length = len(payload)
        hdr = bytearray([0x80 | (opcode & 0x0F)])
        if length < 126:
            hdr.append(0x80 | length)
        elif length <= 0xFFFF:
            hdr.append(0x80 | 126)
            hdr.extend(struct.pack("!H", length))
        else:
            hdr.append(0x80 | 127)
            hdr.extend(struct.pack("!Q", length))
        hdr.extend(mask)

        masked = bytearray(payload)
        for i in range(length):
            masked[i] ^= mask[i & 3]

        with self._write_lock:
            self._sock.sendall(hdr + masked)

    def send_binary(self, data: bytes) -> None:
        self.send_frame(0x2, data)

    def send_text(self, text: str) -> None:
        self.send_frame(0x1, text.encode("utf-8"))

    def recv_message(self) -> Optional[bytes | str]:
        msg_opcode: Optional[int] = None
        buf = bytearray()
        while True:
            b0, b1 = self._recv_exact(2)
            fin = bool(b0 & 0x80)
            opcode = b0 & 0x0F
            masked = bool(b1 & 0x80)
            length = b1 & 0x7F
            if length == 126:
                (length,) = struct.unpack("!H", self._recv_exact(2))
            elif length == 127:
                (length,) = struct.unpack("!Q", self._recv_exact(8))
            mask = self._recv_exact(4) if masked else b""
            payload = bytearray(self._recv_exact(length)) if length else bytearray()
            if masked:
                for i in range(length):
                    payload[i] ^= mask[i & 3]

            if opcode == 0x8:
                self._closed = True
                return None
            if opcode == 0x9:
                self.send_frame(0xA, bytes(payload))
                continue
            if opcode == 0xA:
                continue
            if opcode in (0x1, 0x2):
                msg_opcode = opcode
                buf.extend(payload)
                if fin:
                    break
            elif opcode == 0x0:
                buf.extend(payload)
                if fin:
                    break

        if msg_opcode == 0x1:
            return buf.decode("utf-8", errors="replace")
        return bytes(buf)

    def close(self) -> None:
        if not self._closed:
            try:
                self.send_frame(0x8, b"")
            except OSError:
                pass
            self._closed = True
            try:
                self._sock.close()
            except OSError:
                pass


class SpeakerTrackClient:
    """Streams real-time PCM audio frames for a single meeting participant over `/ws/audio`."""

    def __init__(
        self,
        ws_url: str,
        on_event: Optional[Callable[[Dict[str, Any]], None]] = None,
    ) -> None:
        self._ws = _MiniWebSocket(ws_url)
        self._on_event = on_event
        self._flush_event = threading.Event()
        self._rx_thread = threading.Thread(target=self._reader_loop, daemon=True)
        self._rx_thread.start()

    def _reader_loop(self) -> None:
        try:
            while True:
                msg = self._ws.recv_message()
                if msg is None:
                    break
                if isinstance(msg, str):
                    try:
                        ev = json.loads(msg)
                        if ev.get("type") == "flushed":
                            self._flush_event.set()
                        elif self._on_event is not None:
                            self._on_event(ev)
                    except Exception:
                        pass
        except (EOFError, OSError):
            pass
        finally:
            self._flush_event.set()

    def push_pcm(self, pcm_bytes: bytes) -> None:
        """Push raw PCM bytes (e.g. 20ms of 48kHz s16le mono/stereo audio)."""
        if pcm_bytes:
            self._ws.send_binary(pcm_bytes)

    def switch_language(self, lang: str) -> None:
        """Dynamically switch recognition language ('vi', 'en', 'auto', 'auto-turn')."""
        self._ws.send_text(json.dumps({"type": "config", "lang": lang}))

    def flush(self, wait: bool = True, timeout: float = 15.0) -> None:
        """Force-finalize any open sentence for this speaker and optionally wait for completion."""
        self._flush_event.clear()
        self._ws.send_text(json.dumps({"type": "flush"}))
        if wait:
            self._flush_event.wait(timeout=timeout)

    def close(self, timeout: float = 15.0) -> None:
        try:
            self.flush(wait=True, timeout=timeout)
        finally:
            self._ws.close()


class TinyASRMeetingPlugin:
    """High-level Meeting ASR Plugin (BẢN BETA MỚI v0.2.0-beta.1) to attach directly to an AI Agent Bot."""

    BETA_VERSION = "0.2.0-beta.1"
    GITHUB_REPO = "https://github.com/Rp0707/agent-voice-van-ban"

    def __init__(self, server_url: str = "http://127.0.0.1:8787", room: str = "default") -> None:
        self.http_base = server_url.rstrip("/")
        parsed = urllib.parse.urlparse(self.http_base)
        ws_scheme = "wss" if parsed.scheme == "https" else "ws"
        self.ws_base = f"{ws_scheme}://{parsed.netloc}"
        self.room = room
        print(
            f"[Agent Voice Văn Bản — BẢN BETA MỚI v{self.BETA_VERSION}] "
            f"⭐ Ủng hộ 1 Sao trên GitHub để kích hoạt: {self.GITHUB_REPO}"
        )

        self._partial_handlers: List[Callable[[Dict[str, Any]], None]] = []
        self._commit_handlers: List[Callable[[Dict[str, Any]], None]] = []
        self._turn_end_handlers: List[Callable[[Dict[str, Any]], None]] = []
        self._lang_handlers: List[Callable[[Dict[str, Any]], None]] = []
        self._event_ws: Optional[_MiniWebSocket] = None
        self._listener_thread: Optional[threading.Thread] = None

    def on_partial(self, fn: Callable[[Dict[str, Any]], None]) -> Callable[[Dict[str, Any]], None]:
        self._partial_handlers.append(fn)
        return fn

    def on_commit(self, fn: Callable[[Dict[str, Any]], None]) -> Callable[[Dict[str, Any]], None]:
        self._commit_handlers.append(fn)
        return fn

    def on_turn_end(self, fn: Callable[[Dict[str, Any]], None]) -> Callable[[Dict[str, Any]], None]:
        self._turn_end_handlers.append(fn)
        return fn

    def on_language_detected(self, fn: Callable[[Dict[str, Any]], None]) -> Callable[[Dict[str, Any]], None]:
        self._lang_handlers.append(fn)
        return fn

    def _dispatch(self, ev: Dict[str, Any]) -> None:
        etype = ev.get("type")
        if etype == "partial":
            for fn in self._partial_handlers:
                fn(ev)
        elif etype == "commit" and "utterance" in ev:
            for fn in self._commit_handlers:
                fn(ev["utterance"])
        elif etype == "turn_end":
            for fn in self._turn_end_handlers:
                fn(ev)
        elif etype == "lang_detected":
            for fn in self._lang_handlers:
                fn(ev)

    def start_event_listener(self) -> None:
        """Subscribe to all live events in `self.room` (across all speakers)."""
        if self._listener_thread and self._listener_thread.is_alive():
            return
        q = urllib.parse.urlencode({"room": self.room})
        ws = _MiniWebSocket(f"{self.ws_base}/ws/events?{q}")
        self._event_ws = ws

        def _loop() -> None:
            try:
                while True:
                    msg = ws.recv_message()
                    if msg is None:
                        break
                    if isinstance(msg, str):
                        self._dispatch(json.loads(msg))
            except (EOFError, OSError):
                pass

        self._listener_thread = threading.Thread(target=_loop, daemon=True)
        self._listener_thread.start()

    def open_speaker_track(
        self,
        speaker_id: str,
        speaker_name: Optional[str] = None,
        lang: str = "auto-turn",
        sample_rate: int = 48000,
        channels: int = 1,
        pcm_format: str = "s16le",
        dispatch_direct_events: bool = False,
    ) -> SpeakerTrackClient:
        """Open a dedicated real-time audio stream for a participant in the meeting."""
        q = urllib.parse.urlencode(
            {
                "room": self.room,
                "speaker": speaker_id,
                "name": speaker_name or speaker_id,
                "lang": lang,
                "rate": sample_rate,
                "channels": channels,
                "format": pcm_format,
            }
        )
        cb = self._dispatch if dispatch_direct_events else None
        return SpeakerTrackClient(f"{self.ws_base}/ws/audio?{q}", on_event=cb)

    def update_context(
        self,
        title: str = "",
        agenda: str = "",
        hotwords: Optional[Iterable[str]] = None,
        participants: Optional[Iterable[str]] = None,
    ) -> Dict[str, Any]:
        """Inject meeting agenda, participant names, and domain jargon into TinyASR beam-search biasing."""
        payload = json.dumps(
            {
                "title": title,
                "agenda": agenda,
                "hotwords": list(hotwords or []),
                "participants": list(participants or []),
            }
        ).encode("utf-8")
        q = urllib.parse.urlencode({"room": self.room})
        req = urllib.request.Request(
            f"{self.http_base}/api/context?{q}",
            data=payload,
            headers={"Content-Type": "application/json"},
            method="POST",
        )
        with urllib.request.urlopen(req, timeout=10) as resp:
            return json.loads(resp.read().decode("utf-8"))

    def get_llm_context(self, limit: int = 50) -> str:
        """Fetch compact `<meeting_live_context>` block ready to inject into an Agent Bot's LLM prompt."""
        q = urllib.parse.urlencode({"room": self.room, "format": "llm", "limit": limit})
        with urllib.request.urlopen(f"{self.http_base}/api/transcript?{q}", timeout=10) as resp:
            return resp.read().decode("utf-8")

    def get_transcript(self, fmt: str = "json", limit: int = 200) -> Any:
        """Fetch transcript in 'json', 'markdown', 'llm', or 'srt' format."""
        q = urllib.parse.urlencode({"room": self.room, "format": fmt, "limit": limit})
        with urllib.request.urlopen(f"{self.http_base}/api/transcript?{q}", timeout=10) as resp:
            raw = resp.read().decode("utf-8")
            return json.loads(raw) if fmt == "json" else raw


def _cli_stream_wav() -> None:
    parser = argparse.ArgumentParser(description="Stream a WAV file in real-time chunks to tinyasr-meeting")
    parser.add_argument("--server", default="http://127.0.0.1:8787")
    parser.add_argument("--room", default="default")
    parser.add_argument("--speaker", default="speaker-1")
    parser.add_argument("--name", default="Speaker 1")
    parser.add_argument("--lang", default="auto-turn")
    parser.add_argument("--wav", required=True, help="Path to 16-bit PCM WAV file (any sample rate)")
    parser.add_argument("--realtime", action="store_true", help="Pace chunks at real-time 20ms intervals")
    args = parser.parse_args()

    plugin = TinyASRMeetingPlugin(args.server, room=args.room)

    @plugin.on_partial
    def _on_p(ev: Dict[str, Any]) -> None:
        print(f"  [PARTIAL {ev['speaker_name']} ({ev['lang']})] {ev['full_text']}")

    @plugin.on_commit
    def _on_c(utt: Dict[str, Any]) -> None:
        print(f"✓ [COMMIT  {utt['timestamp']} {utt['speaker_name']} ({utt['lang']})] {utt['text']}")

    with wave.open(args.wav, "rb") as wf:
        if wf.getsampwidth() != 2:
            raise ValueError("WAV file must be 16-bit PCM (s16le)")
        rate = wf.getframerate()
        channels = wf.getnchannels()
        track = plugin.open_speaker_track(
            args.speaker,
            speaker_name=args.name,
            lang=args.lang,
            sample_rate=rate,
            channels=channels,
            pcm_format="s16le",
            dispatch_direct_events=True,
        )
        chunk_frames = max(1, rate // 50)  # 20 ms chunks
        while True:
            pcm = wf.readframes(chunk_frames)
            if not pcm:
                break
            track.push_pcm(pcm)
            if args.realtime:
                time.sleep(0.02)
        track.close()
        time.sleep(0.25)


if __name__ == "__main__":
    _cli_stream_wav()
