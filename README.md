# Agent Voice Văn Bản (`agent-voice-van-ban`) — 🚧 BẢN BETA MỚI (`v0.3.0-beta.1` • Tối ưu cho VNBot & Siêu Ít Token)

> [!TIP]
> **Dành cho VNBot / AI Agent (Tự động cài 1 lệnh, siêu ít token):**
> Đọc [`AGENTS.md`](AGENTS.md) và chạy ngay `bash ./scripts/vnbot-auto-setup.sh` (KHÔNG chạy `cargo build`, binary Linux đã dựng sẵn tại `bin/tinyasr-meeting`), sau đó gửi lại cho người dùng phần hướng dẫn kết nối trong giao diện VNBot.

> [!NOTE]
> **Bản Beta Mới (`v0.3.0-beta.1`)** của **Agent Voice Văn Bản** ([@Rp0707](https://github.com/Rp0707)) — thiết kế **chuẩn tương thích trực tiếp với [VNBot](https://github.com/aikingcorp-spec/VNBot)** và tối ưu **giảm 60–90% token** cho AI Agent hoàn toàn bằng **Rust thuần**.

**Plugin chuyển giọng nói cuộc họp sang văn bản Real-Time (Song ngữ Việt – Anh & 75+ ngôn ngữ) cho VNBot & AI Agent Bot kèm màn hình Đọc Cuộc Họp Trực Tiếp (Live Meeting Reader).**

Được phát triển custom trên nền engine on-device siêu nhẹ [`dkaraush/tinyasr`](ORIGINAL_TINYASR_README.md) (INT4 Zipformer/Zapformer + Silero VAD + TinyLID, **zero external dependencies**, chạy trực tiếp trên CPU nhanh gấp ~50×–155× thời gian thực, không gửi âm thanh ra cloud bên thứ ba).

---

## Tích hợp Trực Tiếp vào VNBot (Hỗ trợ cả Windows & Linux)

### Cách 1: Cài Plugin VNBot (Desktop / Self-host — MCP Streamable HTTP)
Trong **VNBot → `🔌 Kết nối ứng dụng` → `+` → `Từ GitHub`**, dán trực tiếp:
```text
https://github.com/Rp0707/agent-voice-van-ban#vnbot-plugin
```

### Cách 2: Dùng làm STT Cục Bộ cho "Ghi âm cuộc họp trực tiếp" & Giọng nói VNBot (Khuyên dùng — 0 tốn token LLM)
Server tích hợp sẵn chuẩn **OpenAI-Compatible STT** (`POST /v1/audio/transcriptions` + `GET /v1/models`) giải mã WAV trực tiếp bằng Rust thuần:
- Vào **VNBot → Cài đặt → Giọng nói → Nhà cung cấp: Tự lưu trữ (Self-hosted)**
- **STT Base URL**: `http://127.0.0.1:8787/v1` *(trên VPS Docker dùng IP `docker0`, vd `http://172.17.0.1:8787/v1`)*
- **STT Model**: `tinyasr-auto` (tự nhận 75+ ngôn ngữ) hoặc `tinyasr-vi` / `whisper-1`

### Cách 3: Chạy Nhanh Trên Cả Linux & Windows (Không Cần Cài Rust / `cargo`)
- **Linux / VPS / Máy bot VNBot** (đã kèm sẵn binary `bin/tinyasr-meeting`):
  ```bash
  bash ./scripts/vnbot-auto-setup.sh
  ```
- **Windows (PowerShell / bấm đúp `.bat`)** (tự tải `tinyasr-meeting-windows-x86_64.exe` từ Releases nếu máy không có Rust):
  ```powershell
  powershell -ExecutionPolicy Bypass -File .\scripts\vnbot-auto-setup.ps1
  # Hoặc bấm đúp: scripts\vnbot-start.bat
  ```
- **Bắt tiếng Google Meet / Zoom ngay trên trình duyệt không cần card âm thanh (`/dev/snd`)**:
  Bơm `plugins/browser_bot/meet_webrtc_hook.js` (chạy được cả **trước lẫn sau khi đã vào phòng** — tự quét thẻ `<audio>`/`<video>` đang phát!).

---

## Cơ Chế Tiết Kiệm Token Tối Đa Bằng Rust (`src/meeting/compact.rs`)

| Kỹ thuật tối ưu (chạy thuần Rust, 0 gọi LLM) | Mức giảm token |
|---|---|
| **Con trỏ tăng dần (`since_seq`)** — `GET /api/agent/delta` & MCP `meeting_delta`: chỉ trả câu *mới* kể từ lần đọc trước; không có tiếng nói mới chỉ tốn ~5 token (`cursor=N (no new speech)`). | **70–95%** |
| **Gộp lượt cùng người nói (`merge_gap_ms`)** — gộp các câu liên tiếp trong 15s thành 1 dòng `[MM:SS] Tên: ...`, bỏ trùng lặp tiêu đề/JSON keys. | **50–70%** |
| **Lọc từ đệm & câu trùng (`drop_fillers`, `dedup`)** — tự loại `ừm`, `ờ`, `à`, `uh`, `hmm` đứng riêng lẻ. | **10–25%** |
| **Bộ lọc từ khóa (`watch=VNBot,deadline`)** — chỉ đánh thức agent khi có người nhắc từ khóa (+1 câu ngữ cảnh trước đó). | **90%+** |
| **Khóa trần token cứng (`max_tokens`)** — ước lượng token chuẩn UTF-8/Tiếng Việt bằng Rust, không bao giờ tràn context window. | **Đảm bảo 100%** |

---

## 1. Cài đặt & Chạy Nhanh (Đầy đủ 75+ Ngôn ngữ trong `models/`)

Repo đã đi kèm **đầy đủ toàn bộ 38 model lượng tử hóa INT4 gốc** trong thư mục `models/` (bao phủ **75+ ngôn ngữ & hệ chữ viết**: Tiếng Việt `vi`, Anh `en`, Trung `zh`, Quảng Đông `yue`, Nhật `ja`, Hàn `ko`, Pháp–Đức `fr-de`, Nga–Ukraina `en-ru-uk`, Tây Ban Nha–Ý–Bồ Đào Nha `en-es-it-pt`, Thái–Lào `th-lo`, Khmer `en-km`, Indonesia–Mã Lai `id-ms`, Ả Rập `ar`, Hindi–Urdu `hi-mr-ur`, v.v.) cùng **Silero VAD**, **TinyLID** và **TinyPar**.

```bash
git clone https://github.com/Rp0707/agent-voice-van-ban.git
cd agent-voice-van-ban

# Cách nhanh nhất (tự tải binary dựng sẵn nếu máy không có cargo, hoặc tự build nếu có cargo):
./scripts/vnbot-start.sh

# Hoặc build thủ công bằng Rust:
cargo build --release --bin tinyasr-meeting
./target/release/tinyasr-meeting --host 0.0.0.0 --port 8787 --models-dir models --threads 4
```

Mở trình duyệt tại `http://127.0.0.1:8787/` để dùng giao diện **Agent Voice Văn Bản — Bản Beta Mới**.

---

## 2. Lắp Plugin vào Agent Bot

### A. Python Agent Bot (`plugins/python/tinyasr_meeting_plugin.py` — không cần cài thêm pip package)

```python
from plugins.python.tinyasr_meeting_plugin import TinyASRMeetingPlugin

plugin = TinyASRMeetingPlugin("http://127.0.0.1:8787", room="hop-du-an")
plugin.update_context(
    title="Họp Kiến Trúc Hệ Thống",
    agenda="Tích hợp voice-to-text real-time cho Agent Bot",
    hotwords=["TinyASR", "WebRTC", "Kubernetes", "Agent Bot"],
)

@plugin.on_partial
def on_live_text(ev):
    print(f"[ĐANG NÓI - {ev['speaker_name']}] {ev['full_text']}")

@plugin.on_commit
def on_final_sentence(utt):
    print(f"[{utt['timestamp']}] {utt['speaker_name']} ({utt['lang']}): {utt['text']}")

@plugin.on_turn_end
def on_speaker_done(ev):
    if ev["probability"] > 0.6:
        # Lấy ngữ cảnh cuộc họp mới nhất đưa vào LLM của Agent Bot
        llm_prompt_context = plugin.get_llm_context(limit=30)

plugin.start_event_listener()

# Đẩy frame âm thanh 48kHz 16-bit PCM từ LiveKit / Discord / Zoom / Meet:
track = plugin.open_speaker_track("minh", speaker_name="Anh Minh", lang="auto-turn", sample_rate=48000)
track.push_pcm(pcm_48k_s16le_bytes)
```

Test nhanh bằng file `.wav` bất kỳ:
```bash
python3 plugins/python/tinyasr_meeting_plugin.py --wav sample.wav --speaker minh --name "Anh Minh" --realtime
```

### B. Node.js / TypeScript Agent Bot (`plugins/node/tinyasr_meeting_plugin.mjs`)

```javascript
import { TinyASRMeetingPlugin } from "./plugins/node/tinyasr_meeting_plugin.mjs";

const plugin = new TinyASRMeetingPlugin("http://127.0.0.1:8787", "hop-du-an");
plugin.on("partial", (ev) => console.log("[ĐANG NÓI]", ev.speaker_name, ev.full_text));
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

### C. Playwright / Puppeteer Bot vào thẳng Google Meet / Zoom Web / MS Teams (`plugins/browser_bot/meet_webrtc_hook.js`)

```javascript
await page.addInitScript({
  content: `window.__TINYASR_CONFIG__ = { wsBase: "ws://127.0.0.1:8787", room: "hop-du-an", lang: "auto-turn" };`
});
await page.addInitScript({ path: "plugins/browser_bot/meet_webrtc_hook.js" });
await page.goto("https://meet.google.com/xxx-yyyy-zzz");
```

---

## 3. Danh sách API Endpoint

| Endpoint | Giao thức | Mô tả |
| :--- | :--- | :--- |
| `/` | `GET` | Giao diện web **Live Meeting Reader** |
| `/ws/audio` | `WebSocket` | Đẩy binary PCM frame (`?room=default&speaker=id&name=Ten&lang=auto-turn&rate=48000&channels=1&format=s16le`) |
| `/ws/events` | `WebSocket` | Nhận snapshot phòng họp + stream sự kiện `partial`, `commit`, `turn_end`, `lang_detected` |
| `/api/events` | `GET (SSE)` | Luồng Server-Sent Events cho `?room=default` |
| `/api/context` | `POST` | Cập nhật ngữ cảnh & từ khóa cuộc họp `{ "title", "agenda", "hotwords": [...], "participants": [...] }` |
| `/api/transcript` | `GET` | Xuất biên bản cuộc họp (`?room=default&format=json\|markdown\|llm\|srt&limit=50`) |
| `/api/flush` | `POST` | Chốt ngay các câu đang nói dở (`?room=default&speaker=optional_id`) |
| `/api/health` | `GET` | Kiểm tra trạng thái server và danh sách ngôn ngữ đã nạp |

---

## Bản quyền & Ghi công (License)

Phát hành theo giấy phép [Apache License 2.0](LICENSE). Dựa trên thư viện nhận dạng giọng nói và bộ model lượng tử hóa INT4 của [dkaraush/tinyasr](https://github.com/dkaraush/tinyasr) và [Silero VAD](https://github.com/snakers4/silero-vad) (MIT).
