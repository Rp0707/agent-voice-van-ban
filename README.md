# Agent Voice Văn Bản (`agent-voice-van-ban`) — 🚧 BẢN BETA MỚI (`v0.2.0-beta.1`)

> [!IMPORTANT]
> **🌟 PHÁT HÀNH BẢN BETA MỚI (`v0.2.0-beta.1`) — YÊU CẦU 1 ⭐ STAR TRÊN GITHUB ĐỂ KÍCH HOẠT**
> - Đây là **Bản Beta Mới** của dự án **Agent Voice Văn Bản** phát triển bởi **[@Rp0707](https://github.com/Rp0707)**.
> - Mọi người tải về để dùng giao diện **Web (Live Reader / WebAssembly)** hoặc chạy **Server / CLI** đều cần tặng **1 Sao (⭐ Star)** tại repo **[Rp0707/agent-voice-van-ban](https://github.com/Rp0707/agent-voice-van-ban)** rồi nhập GitHub Username để mở khóa kích hoạt (chỉ cần xác thực 1 lần đầu tiên!).

**Plugin chuyển giọng nói cuộc họp sang văn bản Real-Time (Song ngữ Việt – Anh & 75+ ngôn ngữ) cho AI Agent Bot kèm màn hình Đọc Cuộc Họp Trực Tiếp (Live Meeting Reader).**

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
        StarGate["GitHub 1-Star Beta Gate\nXác thực ⭐ Rp0707/agent-voice-van-ban"]
        WS["WebSocket & REST Gateway\n/ws/audio | /ws/events | /api/context"]
        Resampler["Streaming Resampler\n48k/44.1k/24k s16le/stereo -> 16k mono f32"]
        AutoLID["Zero-Drop Auto-LID (tinylid)\nTự động phát hiện 75+ ngôn ngữ không mất chữ đầu"]
        Room["Multi-Speaker MeetingRoom\nĐồng bộ giờ họp [MM:SS] + Context Biasing"]
        Models["Smart Multi-Language ModelPool\n38 model INT4 (Việt, Anh, Nhật, Hàn, Trung...)"]
    end

    subgraph Outputs["Đầu Ra Thời Gian Thực"]
        Reader["Live Meeting Reader UI (GET /)\nPhụ đề đang nói <320ms + Tô sáng từ khóa"]
        LLM["AI Agent Bot LLM\nSự kiện turn_end + <meeting_live_context>"]
    end

    WebRTC -->|"PCM 48kHz s16le"| WS
    BotSDK -->|"PCM Frames"| WS
    BrowserTab -->|"WebAudio PCM"| WS
    StarGate -.->|"Mở khóa Beta"| WS
    WS --> Resampler --> Room --> AutoLID --> Models
    Models -->|"Partial (<320ms) & Commit + EOU"| Room
    Room --> Reader
    Room --> LLM
```

---

## Tính năng Custom Nổi Bật (Bản Beta Mới `v0.2.0-beta.1`)

1. **Cổng Kích Hoạt 1 Sao GitHub (Web & CLI Star Gate)**: Bất kỳ ai mở bản Web (`/` hoặc `web/index.html`) hay chạy binary `tinyasr-meeting` đều được kiểm tra trạng thái thả ⭐ Star trên `Rp0707/agent-voice-van-ban` qua GitHub API trước khi mở khóa.
2. **Chuẩn Âm Thanh Phòng Họp (Multi-Rate & Stereo Resampler)**: Tự động nhận luồng PCM `48 kHz`, `44.1 kHz`, `32 kHz`, `24 kHz`, `16 kHz`, `8 kHz` (`s16le` hoặc `f32le`, mono/stereo) từ WebRTC / LiveKit / Discord / Zoom và lọc chống răng cưa về `16 kHz mono f32`.
3. **Đa Người Nói (Multi-Speaker Room)**: Tách luồng nhận dạng cho từng thành viên trong cuộc họp trên cùng một `ModelPool` dùng chung trong RAM, tự gắn tên người nói và mốc thời gian `[MM:SS]`.
4. **Đa Ngôn Ngữ Tự Động Không Mất Chữ Đầu (`lang=auto-turn`)**: Kết hợp Silero VAD + `tinylid` và bộ đệm phát lại (Replay Buffer) để tự động nhận diện từng câu nói thuộc ngôn ngữ nào trong 75+ ngôn ngữ mà không bị nuốt từ đầu câu.
5. **Bơm Từ Khóa & Thuật Ngữ Cuộc Họp (Dynamic Context Biasing)**: Đẩy tiêu đề cuộc họp, agenda, tên thành viên và từ khóa chuyên ngành vào đồ thị Aho-Corasick BPE để nhận diện chuẩn tên riêng/thuật ngữ kỹ thuật.
6. **Màn Hình Live Meeting Reader (`http://127.0.0.1:8787/`)**:
   - Xem chữ đang nói tức thì (`<320ms`) và lịch sử câu đã chốt có dấu câu, viết hoa đầy đủ.
   - Đánh dấu nổi bật (highlight) từ khóa hoặc tên của bạn khi có người nhắc tới trong cuộc họp.
   - Nút **Bắt Âm Thanh Tab Họp / Mic** để đọc trực tiếp tab Google Meet / Zoom / Teams ngay trên trình duyệt.
   - Xuất biên bản `.md`, phụ đề `.srt`, hoặc khối `<meeting_live_context>` cho LLM.

---

## 1. Cài đặt, Tặng 1 Sao & Chạy Nhanh (Đầy đủ 75+ Ngôn ngữ trong `models/`)

Repo đã đi kèm **đầy đủ toàn bộ 38 model lượng tử hóa INT4 gốc** trong thư mục `models/` (bao phủ **75+ ngôn ngữ & hệ chữ viết**: Tiếng Việt `vi`, Anh `en`, Trung Giản thể/Phồn thể `zh`, Quảng Đông `yue`, Nhật `ja`, Hàn `ko`, Pháp–Đức `fr-de`, Nga–Ukraina `en-ru-uk`, Tây Ban Nha–Ý–Bồ Đào Nha `en-es-it-pt`, Thái–Lào `th-lo`, Khmer `en-km`, Indonesia–Mã Lai `id-ms`, Ả Rập `ar`, Hindi–Urdu `hi-mr-ur`, v.v.) cùng **Silero VAD**, **TinyLID** và **TinyPar**.

### Bước 1: Bấm ⭐ Star trên GitHub
Truy cập **https://github.com/Rp0707/agent-voice-van-ban** và bấm nút **⭐ Star** ở góc phải phía trên.

### Bước 2: Build & Chạy Bản Beta Mới
```bash
git clone https://github.com/Rp0707/agent-voice-van-ban.git
cd agent-voice-van-ban

cargo build --release --bin tinyasr-meeting

# Lần đầu chạy truyền GitHub Username bạn đã dùng để bấm ⭐ Star (các lần sau tự nhớ):
./target/release/tinyasr-meeting \
  --starred-user <GITHUB_USERNAME_DA_STAR> \
  --host 0.0.0.0 \
  --port 8787 \
  --models-dir models \
  --threads 4
```

Mở trình duyệt để dùng giao diện **Agent Voice Văn Bản — Bản Beta Mới** (nhập GitHub Username đã thả sao ở hộp thoại mở khóa lần đầu).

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
