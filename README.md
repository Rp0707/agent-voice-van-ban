# Agent Voice Văn Bản (`agent-voice-van-ban`) — 🚧 BẢN BETA MỚI (`v0.3.0-beta.1` • Thuần Rust • Tối ưu cho VNBot & Siêu Ít Token)

> [!TIP]
> **Dành cho VNBot / AI Agent (Tự động cài 1 lệnh, 0 cần Rust/`cargo`):**
> Đọc [`AGENTS.md`](AGENTS.md) và chạy `bash ./scripts/vnbot-auto-setup.sh` (Linux) hoặc `.\scripts\vnbot-auto-setup.ps1` (Windows).

**Hệ thống chuyển giọng nói cuộc họp sang văn bản Real-Time (Tiếng Việt, Tiếng Anh & 75+ ngôn ngữ) thuần Rust không phụ thuộc thư viện ngoài — thiết kế chuyên biệt để AI Agent / [VNBot](https://github.com/aikingcorp-spec/VNBot) tự nghe và đọc cuộc họp với lượng token tối thiểu.**

Phát triển custom trên nền engine on-device siêu nhẹ [`dkaraush/tinyasr`](ORIGINAL_TINYASR_README.md) (INT4 Zipformer/Zapformer + Silero VAD + TinyLID + TinyPar, chạy trực tiếp trên CPU nhanh gấp ~50×–155× thời gian thực, không gửi âm thanh ra cloud).

---

## Kiến Trúc Tối Ưu (0 Token Khi Đang Nghe Họp)

```mermaid
flowchart LR
    Meet["Google Meet / Zoom / Teams\n(Trình duyệt Máy bot — không cần /dev/snd)"] -->|"SFU Active-Gated Mixer\n+ 7-tap 16kHz + AGC/Soft-Limiter\n+ 320ms Pre-Roll"| Hook["meet_webrtc_hook.js (v6)"]
    Hook -->|"CDP Runtime.addBinding\n(vượt CSP 100%)"| Bridge["vnbot-cdp-bridge.mjs\n(Browser-flatten CDP + RMS/Clip telemetry)"]
    Bridge -->|"PCM 16kHz s16le"| Rust["tinyasr-meeting (Rust thuần, static musl)\n38 model INT4 (vi + English code-switching)"]
    Rust -->|"0 token lúc nghe"| API["API Tiết Kiệm Token\n/api/agent/delta | /api/hooks | /api/agent/wait\n/v1/audio/transcriptions | /mcp"]
    API -->|"Chỉ gọi 1 lần khi hỏi\nhoặc khi trúng từ khóa"| Bot["VNBot / AI Agent"]
```

### Điểm tối ưu nổi bật
- **Hook âm thanh v6 (SFU Active-Gated Mixer + Studio AGC/Soft-Limiter + 320ms Pre-Roll)**:
  - Tự động gộp các kênh WebRTC SFU của Google Meet (`activeTracks=3..6`) bằng cổng năng lượng thông minh (`>-58 dBFS` + trộn đẳng công suất `1/sqrt(K)`), loại trừ track im lặng, chặn thu trùng microphone local (`getUserMedia`) và bỏ qua âm báo UI (`join/chat chime`).
  - Chuỗi xử lý tín hiệu `70 Hz High-Pass` + `7-tap Hamming Low-Pass 16 kHz` + **Deadband Voice-Gated AGC** (kéo tiếng nói nhỏ `-42 dBFS` lên vùng chuẩn `-21 dBFS` mà không kích nhiễu nền, ghim mềm đỉnh lớn qua `Soft-Knee Limiter` chống clipping `32767`) + **đệm Pre-Roll `320 ms`** giữ trọn phụ âm đầu câu tiếng Việt.
- **Cầu nối CDP miễn nhiễm CSP (`scripts/vnbot-cdp-bridge.mjs`)**: nối qua Browser-level CDP (`Target.attachToTarget({ flatten: true })`) chạy song song êm ru với Playwright của VNBot, mặc định `--lang vi` (model `vi.tzf` Zapformer c6 hỗ trợ sẵn tiếng Việt đầy đủ dấu thanh + tiếng Anh xen kẽ code-switching không trễ Auto-LID), đo thực tế `avgRms (dBFS)`, `winMaxPeak` và `clip%`, giữ nguyên ngữ cảnh 4 giây của `Session` thay vì cắt cưỡng bức mỗi 1.2s.
- **Tương thích mọi bản Linux (0 lỗi `GLIBC_2.39`)**: CI xuất bản binary Linux tĩnh `x86_64-unknown-linux-musl` hoàn toàn không phụ thuộc `glibc`, kèm cơ chế tự kiểm tra thực thi (`--version`) trong `scripts/vnbot-start.sh` và cờ `--restart` trong `scripts/vnbot-auto-setup.sh`.
- **0 token LLM khi đang nghe họp (`src/meeting/compact.rs`)**:
  - Rust tự chép lời, gộp câu cùng người nói, lọc từ đệm (`ừm`, `ờ`, `uh`), lọc trùng và khóa trần `max_tokens`.
  - **Không lặp vòng LLM poll**: chỉ gọi `GET /api/agent/delta?format=text&max_tokens=350` 1 lần khi hỏi, hoặc đăng ký **Rust Push Webhook (`POST /api/hooks`)** / **Long-Poll (`GET /api/agent/wait`)** để chỉ đánh thức agent khi có từ khóa (`watch=VNBot,deadline`).

---

## 1. Cài Đặt & Chạy Nhanh (Hỗ Trợ Cả Linux & Windows — Không Cần Rust)

Repo đi kèm **đầy đủ 38 model INT4 (75+ ngôn ngữ)** trong `models/` và binary dựng sẵn cho Linux (`bin/tinyasr-meeting`) + bản tải sẵn **Windows `.exe` / Linux / macOS** tại **[Releases v0.3.0-beta.1](https://github.com/Rp0707/agent-voice-van-ban/releases/tag/v0.3.0-beta.1)**.

### Trên Linux / VPS / Máy bot VNBot
```bash
git clone https://github.com/Rp0707/agent-voice-van-ban.git
cd agent-voice-van-ban

# Khởi chạy nền + tự kiểm tra /api/health, /v1/models, /mcp:
bash ./scripts/vnbot-auto-setup.sh

# Bắt tiếng Google Meet / Zoom trên trình duyệt Máy bot (miễn nhiễm CSP, không cần /dev/snd):
nohup node scripts/vnbot-cdp-bridge.mjs --room default --lang vi >/tmp/tinyasr-cdp.log 2>&1 &
```

### Trên Windows (PowerShell hoặc bấm đúp `.bat`)
```powershell
git clone https://github.com/Rp0707/agent-voice-van-ban.git
cd agent-voice-van-ban

# Tự tải tinyasr-meeting-windows-x86_64.exe từ Releases & khởi chạy nền:
powershell -ExecutionPolicy Bypass -File .\scripts\vnbot-auto-setup.ps1
# Hoặc bấm đúp file: scripts\vnbot-start.bat
```

*(Nếu muốn tự build từ mã nguồn Rust: `cargo build --release --bin tinyasr-meeting`.)*

---

## 2. Kết Nối Vào VNBot

| Môi trường VNBot | Cách kết nối tối ưu nhất |
|---|---|
| **VNBot Cloud (`app.vnbot.run`)** | Server chạy ngay trong **Máy bot** (`http://127.0.0.1:8787`). Bot gọi thẳng API `curl -s "http://127.0.0.1:8787/api/agent/delta?room=default&format=text"` — **không cần cài plugin qua UI**, **ít tốn token nhất**. |
| **VNBot VPS (Self-host) / Desktop** | 1. **Giọng nói STT cục bộ (0 tốn phí Whisper):** Cài đặt → Giọng nói → **Tự lưu trữ (Self-hosted)** → Base URL: `http://127.0.0.1:8787/v1` *(Docker VPS dùng IP `docker0`, vd `http://172.17.0.1:8787/v1`)*, Model: `tinyasr-auto` hoặc `tinyasr-vi`.<br>2. **Cài Plugin MCP:** `🔌 Kết nối ứng dụng` → `+` → `Từ GitHub` → dán:<br>`https://github.com/Rp0707/agent-voice-van-ban#vnbot-plugin` |
| **Kết hợp Recall.ai (tự bay vào phòng họp)** | Cấu hình Recall.ai trong mục **Cuộc họp** của VNBot để bot tự vào Meet/Zoom/Teams, kết hợp `agent-voice-van-ban` làm STT Tự lưu trữ cho `MEETING_LIVE_VOICE=true`. |

---

## 3. Danh Sách API Chính (`http://127.0.0.1:8787`)

| Endpoint | Mục đích |
|---|---|
| `GET /` | Màn hình **Live Meeting Reader** (xem phụ đề `<320ms`, bắt tiếng Tab/Mic, xuất `.md`/`.srt`). |
| `GET /api/agent/delta?room=default&format=text&max_tokens=350` | Đọc văn bản nén siêu gọn (kèm câu đang nói real-time + `cursor=N`). |
| `GET /api/agent/wait?room=default&watch=VNBot&timeout=25` | Long-poll 0% CPU chờ đến khi có lời nói / từ khóa mới. |
| `POST /api/hooks` | Đăng ký Rust Push Webhook (`{"room":"default","url":"...","watch":["VNBot","deadline"]}`). |
| `POST /v1/audio/transcriptions` & `GET /v1/models` | Cổng **OpenAI-Compatible STT** (giải mã WAV thuần Rust cho VNBot). |
| `POST /mcp` | **MCP Server (Streamable HTTP)** gồm 4 tool gọn: `meeting_delta`, `meeting_context`, `meeting_summary_input`, `meeting_status`. |
| `POST /api/context?room=default` | Bơm tiêu đề họp & từ khóa (`hotwords`) để nhận dạng chuẩn tên riêng/thuật ngữ. |
| `WS /ws/audio` & `WS /ws/events` | Luồng nhận PCM real-time (16k/48kHz, `s16le`/`f32le`) và đẩy sự kiện live. |

---

## 4. Kiểm Tra Tự Động Trước Khi Push

Mọi thay đổi đều được kiểm tra bằng 1 lệnh duy nhất (kiểm tra cú pháp `.sh`/`.js`/`.py`, manifest VNBot, quét rò rỉ API key/mật khẩu và chạy toàn bộ Rust unit tests):

```bash
bash ./scripts/cli-check.sh
```

---

## Giấy Phép & Ghi Công

- Mã nguồn phát hành theo giấy phép **Apache-2.0**.
- Xây dựng trên nền [`dkaraush/tinyasr`](ORIGINAL_TINYASR_README.md), Silero VAD (MIT), TinyLID và TinyPar.
