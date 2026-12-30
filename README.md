# Agent Voice Văn Bản (`agent-voice-van-ban`)

**Plugin chuyển giọng nói cuộc họp sang văn bản Real-Time (Song ngữ Việt – Anh & 75 ngôn ngữ) cho AI Agent Bot kèm màn hình Đọc Cuộc Họp Trực Tiếp (Live Meeting Reader).**

Được phát triển custom trên nền engine on-device siêu nhẹ [`dkaraush/tinyasr`](ORIGINAL_TINYASR_README.md) (INT4 Zipformer/Zapformer + Silero VAD + TinyLID, **zero external dependencies**, chạy trực tiếp trên CPU nhanh gấp ~50×–155× thời gian thực, không gửi âm thanh ra cloud bên thứ ba).

---

## Kiến trúc Hệ thống

```mermaid
flowchart LR
    subgraph Sources["Nguồn Âm Thanh Cuộc Họp"]
        WebRTC["Playwright / Puppeteer Bot\n(Google Meet / Zoom / Teams)"]
        BotSDK["Python / Node.js Agent Bot\n(LiveKit / Discord / Pipecat)"]
        BrowserTab["Trình duyệt (Bắt âm thanh Tab Họp / Mic)"]
    end

    subgraph Server["tinyasr-meeting Server (Rust - Zero Dependencies)"]
        WS["WebSocket & REST Gateway\n/ws/audio | /ws/events | /api/context"]
        Resampler["Streaming Resampler\n48k/44.1k/24k s16le/stereo -> 16k mono f32"]
        AutoLID["Zero-Drop Auto-LID (tinylid)\nTự động phát hiện Việt / Anh không mất chữ đầu"]
        Room["Multi-Speaker MeetingRoom\nĐồng bộ giờ họp [MM:SS] + Context Biasing"]
        Models["Shared ModelPool (~120 MiB RAM)\nvi.tzf.gz + en-es-it-pt.tzf.gz + Silero VAD"]
    end

    subgraph Outputs["Đầu Ra Thời Gian Thực"]
        Reader["Live Meeting Reader UI (GET /)\nPhụ đề đang nói <320ms + Tô sáng từ khóa"]
        LLM["AI Agent Bot LLM\nSự kiện turn_end + <meeting_live_context>"]
    end

    WebRTC -->|"PCM 48kHz s16le"| WS
    BotSDK -->|"PCM Frames"| WS
    BrowserTab -->|"WebAudio PCM"| WS
    WS --> Resampler --> Room --> AutoLID --> Models
    Models -->|"Partial (<320ms) & Commit + EOU"| Room
    Room --> Reader
    Room --> LLM
```

---

## Tính năng Custom Nổi Bật

1. **Chuẩn Âm Thanh Phòng Họp (Multi-Rate & Stereo Resampler)**: Tự động nhận luồng PCM `48 kHz`, `44.1 kHz`, `32 kHz`, `24 kHz`, `16 kHz`, `8 kHz` (`s16le` hoặc `f32le`, mono/stereo) từ WebRTC / LiveKit / Discord / Zoom và lọc chống răng cưa về `16 kHz mono f32`.
2. **Đa Người Nói (Multi-Speaker Room)**: Tách luồng nhận dạng cho từng thành viên trong cuộc họp trên cùng một `ModelPool` dùng chung trong RAM, tự gắn tên người nói và mốc thời gian `[MM:SS]`.
3. **Song Ngữ Tự Động Không Mất Chữ Đầu (`lang=auto-turn`)**: Kết hợp Silero VAD + `tinylid` và bộ đệm phát lại (Replay Buffer) để tự động nhận diện từng câu nói đang là **Tiếng Việt (`vi`)** hay **Tiếng Anh (`en`)** mà không bị nuốt từ đầu câu.
4. **Bơm Từ Khóa & Thuật Ngữ Cuộc Họp (Dynamic Context Biasing)**: Đẩy tiêu đề cuộc họp, agenda, tên thành viên và từ khóa chuyên ngành vào đồ thị Aho-Corasick BPE để nhận diện chuẩn tên riêng/thuật ngữ kỹ thuật.
5. **Màn Hình Live Meeting Reader (`http://127.0.0.1:8787/`)**:
   - Xem chữ đang nói tức thì (`<320ms`) và lịch sử câu đã chốt có dấu câu, viết hoa đầy đủ.
   - Đánh dấu nổi bật (highlight) từ khóa hoặc tên của bạn khi có người nhắc tới trong cuộc họp.
   - Nút **Bắt Âm Thanh Tab Họp / Mic** để đọc trực tiếp tab Google Meet / Zoom / Teams ngay trên trình duyệt mà chưa cần chạy bot.
   - Xuất biên bản `.md`, phụ đề `.srt`, hoặc khối `<meeting_live_context>` cho LLM.

---

## 1. Cài đặt & Chạy Nhanh (Đầy đủ 75+ Ngôn ngữ trong `models/`)

Repo đã đi kèm **đầy đủ toàn bộ 38 model lượng tử hóa INT4 gốc** trong thư mục `models/` (bao phủ **75+ ngôn ngữ & hệ chữ viết**: Tiếng Việt `vi`, Anh `en`, Trung Giản thể/Phồn thể `zh`, Quảng Đông `yue`, Nhật `ja`, Hàn `ko`, Pháp–Đức `fr-de`, Nga–Ukraina `en-ru-uk`, Tây Ban Nha–Ý–Bồ Đào Nha `en-es-it-pt`, Thái–Lào `th-lo`, Khmer `en-km`, Indonesia–Mã Lai `id-ms`, Ả Rập `ar`, Hindi–Urdu `hi-mr-ur`, Ba Lan–Séc `pl-cs-sk`, Hà Lan– Bắc Âu `nl-sv-no-da-is-af`, v.v.) cùng **Silero VAD**, **TinyLID** (nhận diện 78 ngôn ngữ nói) và **TinyPar**.

- **Cơ chế nạp thông minh (Smart On-Demand Multi-Language Pool)**: Mặc định khi khởi động, server nạp sẵn các model nóng (`vi`, `en`, `ru`, `uk`, `es`, `it`, `pt`) chỉ tốn ~250 MiB RAM, đồng thời đăng ký toàn bộ **75+ ngôn ngữ** cho `tinylid`. Ngay khi trong phòng họp có người phát biểu bằng tiếng Nhật (`ja`), Hàn (`ko`), Trung (`zh`), Pháp (`fr`)..., engine tự động bung model tương ứng từ `models/` lên RAM trong ~0.3 giây và dịch sang văn bản trực tiếp! (Hoặc truyền `--models all` nếu muốn nạp toàn bộ 38 model lên RAM ngay từ đầu).

```bash
git clone https://github.com/Rp0707/agent-voice-van-ban.git
cd agent-voice-van-ban

cargo build --release --bin tinyasr-meeting

# Chạy mặc định (tự động nhận diện & nạp on-demand toàn bộ 75+ ngôn ngữ trong models/):
./target/release/tinyasr-meeting \
  --host 0.0.0.0 \
  --port 8787 \
  --models-dir models \
  --threads 4
```

Mở trình duyệt tại `http://127.0.0.1:8787/` để mở màn hình **TinyASR Live Meeting Reader**.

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
