# Agent Voice Văn Bản — TinyASR Real-Time Meeting Plugin (`v0.2.0-beta.1` • BẢN BETA MỚI)

> **⭐ Yêu cầu Kích hoạt Bản Beta Mới**: Tặng **1 Sao (Star)** tại [https://github.com/Rp0707/agent-voice-van-ban](https://github.com/Rp0707/agent-voice-van-ban) để mở khóa Web UI và CLI/Server (`--starred-user <github_username>`).

Custom real-time multi-speaker meeting transcription plugin & live reader dashboard built directly on top of `tinyasr`.

## Highlights

- **Zero External Dependencies**: Pure safe Rust (`src/meeting/`) + standalone server (`src/bin/tinyasr_meeting.rs`), loading compressed `.tzf.gz`, `silero_vad.onnx.gz`, `tinylid.bin.gz`, and `tinypar.tpar.gz` directly from `models/`.
- **WebRTC / Meeting Audio Ready**: Accepts `48 kHz`, `44.1 kHz`, `32 kHz`, `24 kHz`, `16 kHz`, or `8 kHz` PCM (`s16le` or `f32le`, mono or stereo) and downmixes + anti-alias resamples to `16 kHz` mono `f32` across arbitrary packet boundaries.
- **Multi-Speaker Room Multiplexing**: Each participant (`speaker_id`) runs an independent 2-pass streaming `Session` sharing the same ~120 MiB RAM `ModelPool`, with global meeting timestamps (`[MM:SS]`).
- **Zero-Drop Multilingual Auto-LID (All 75+ languages)**:
  - `lang=auto`: Detects a participant's language via `tinylid` + Silero VAD on initial speech and replays buffered audio so zero initial words are lost.
  - `lang=auto-turn`: Re-detects language on each new utterance turn for multilingual meetings.
- **Dynamic Context & Jargon Biasing**: Push meeting title, agenda, participant names, and domain hotwords (`POST /api/context`) to bias RNN-T / TDT beam search live.
- **Live Meeting Reader UI (`GET /`)**: Read real-time `<320ms` partial captions + finalized speaker-attributed utterances, highlight keywords/names, capture browser tab/mic audio directly, and export `.md`, `.srt`, or `<meeting_live_context>` for LLMs.

---

## 1. Build & Run Server (Bản Beta Mới)

```bash
cargo build --release --bin tinyasr-meeting

./target/release/tinyasr-meeting \
  --starred-user <YOUR_GITHUB_USERNAME> \
  --host 0.0.0.0 \
  --port 8787 \
  --models-dir models \
  --threads 4
```

Open `http://127.0.0.1:8787/` in your browser to view the **Live Meeting Reader**.

---

## 2. Attach to Your Agent Bot

### Option A: Python Agent Bot (`plugins/python/tinyasr_meeting_plugin.py`)

```python
from plugins.python.tinyasr_meeting_plugin import TinyASRMeetingPlugin

plugin = TinyASRMeetingPlugin("http://127.0.0.1:8787", room="product-sync")
plugin.update_context(
    title="Họp Kiến Trúc Sản Phẩm",
    agenda="Tích hợp TinyASR plugin cho Agent Bot",
    hotwords=["TinyASR", "WebRTC", "Kubernetes"],
)

@plugin.on_partial
def on_live_subtitle(ev):
    print(f"[ĐANG NÓI - {ev['speaker_name']}] {ev['full_text']}")

@plugin.on_commit
def on_final_sentence(utt):
    print(f"[{utt['timestamp']}] {utt['speaker_name']} ({utt['lang']}): {utt['text']}")

@plugin.on_turn_end
def on_speaker_finished(ev):
    if ev["probability"] > 0.6:
        llm_context = plugin.get_llm_context(limit=30)
        # Pass `llm_context` to your Agent Bot's LLM

plugin.start_event_listener()

# Feed 48kHz 16-bit PCM frames from LiveKit / Discord / Zoom / Meet / PyAudio:
track = plugin.open_speaker_track("user-minh", speaker_name="Anh Minh", lang="auto-turn", sample_rate=48000)
track.push_pcm(pcm_48k_s16le_chunk)
```

### Option B: Node.js / TypeScript Agent Bot (`plugins/node/tinyasr_meeting_plugin.mjs`)

```javascript
import { TinyASRMeetingPlugin } from "./plugins/node/tinyasr_meeting_plugin.mjs";

const plugin = new TinyASRMeetingPlugin("http://127.0.0.1:8787", "product-sync");
plugin.on("partial", (ev) => console.log("[LIVE]", ev.speaker_name, ev.full_text));
plugin.on("commit", (utt) => console.log(`[${utt.timestamp}] ${utt.speaker_name}: ${utt.text}`));
await plugin.connectEvents();

const track = await plugin.openSpeakerTrack({
  speakerId: "alex",
  speakerName: "Alex",
  lang: "auto-turn",
  sampleRate: 48000,
});
track.pushPcm(pcmInt16Buffer);
```

### Option C: Browser Meeting Bot (Google Meet / Zoom Web / Teams via Playwright)

```javascript
await page.addInitScript({
  content: `window.__TINYASR_CONFIG__ = { wsBase: "ws://127.0.0.1:8787", room: "google-meet", lang: "auto-turn" };`
});
await page.addInitScript({ path: "plugins/browser_bot/meet_webrtc_hook.js" });
await page.goto("https://meet.google.com/xxx-yyyy-zzz");
```

---

## 3. HTTP & WebSocket API Reference

| Endpoint | Method | Description |
| :--- | :--- | :--- |
| `/` | `GET` | Live Meeting Reader Dashboard UI |
| `/ws/audio` | `WS` | Stream binary PCM frames (`?room=default&speaker=id&name=Name&lang=auto-turn&rate=48000&channels=1&format=s16le`) |
| `/ws/events` | `WS` | Subscribe to initial snapshot + real-time `partial`, `commit`, `turn_end`, `lang_detected` JSON events |
| `/api/events` | `GET` | Server-Sent Events (SSE) stream for `?room=default` |
| `/api/context` | `POST` | JSON `{ "title", "agenda", "hotwords": [...], "participants": [...] }` |
| `/api/transcript` | `GET` | Export room transcript (`?room=default&format=json\|markdown\|llm\|srt&limit=50`) |
| `/api/flush` | `POST` | Force-finalize open utterances (`?room=default&speaker=optional_id`) |
| `/api/health` | `GET` | Health check, loaded languages, and Auto-LID availability |
