# Hướng Dẫn Tự Động Cho VNBot / AI Agent (Đọc Trước — Siêu Ít Token)

> **MỤC TIÊU:** Khi người dùng gửi repo này (`Rp0707/agent-voice-van-ban`), bot **TỰ ĐỘNG cài & chạy hết mọi thứ trên máy bot**, KHÔNG đọc lan man mã nguồn hay thư mục `models/` (tốn token), rồi **in hướng dẫn ngắn gọn các bước bấm tay trong giao diện VNBot** ngay trên đoạn chat.

## Bước 1 — Bot tự làm hết (CHỈ CHẠY 1 LỆNH DUY NHẤT — Hỗ trợ cả Linux & Windows)

**KHÔNG chạy `cargo build`** (binary dựng sẵn có trong `bin/` hoặc tự tải từ GitHub Releases).

- **Trên Linux (máy bot VNBot / VPS):**
  ```bash
  bash ./scripts/vnbot-auto-setup.sh
  ```
- **Trên Windows (PowerShell / VNBot Desktop):**
  ```powershell
  powershell -ExecutionPolicy Bypass -File .\scripts\vnbot-auto-setup.ps1
  ```
  *(Hoặc bấm đúp `scripts\vnbot-start.bat`)*

**Bắt tiếng Google Meet / Zoom trên trình duyệt (KHÔNG cần `/dev/snd` hay PulseAudio):**
- Nạp `plugins/browser_bot/meet_webrtc_hook.js` vào trang Meet (qua `addInitScript` hoặc `page.evaluate` ngay cả **sau khi đã vào phòng** — script tự quét tất cả thẻ `<audio>`/`<video>` đang phát mà không cần rời/vào lại phòng!).
- Kiểm tra trạng thái thu âm bằng `window.__TINYASR_HOOK_STATUS__()` (thấy `activeTracks > 0` và `framesSent > 0` là tiếng đang chảy vào server).

## Bước 2 — Cách bot trả lời trên đoạn chat cho người dùng

Sau khi auto-setup chạy xong, bot trả lời **ngắn gọn bằng tiếng Việt** gồm đúng 3 phần:
1. **Đã tự làm & kiểm chứng xong:** nêu rõ server đang chạy ở `http://127.0.0.1:8787`, kết quả kiểm tra `/api/health`, `/v1/models`, `/mcp`.
2. **Phần anh cần bấm kết nối trong giao diện VNBot (copy-paste là xong):**
   - **Gắn STT cục bộ (khuyên dùng — 0 tốn token LLM, dùng cho "Ghi âm cuộc họp trực tiếp" & Giọng nói):** Vào **Chữ tài khoản (góc dưới trái) → Cài đặt → Giọng nói → Nhà cung cấp: Tự lưu trữ (Self-hosted)** → điền:
     - Base URL: `http://127.0.0.1:8787/v1` *(trên VPS Docker dùng IP `docker0`, vd `http://172.17.0.1:8787/v1`)*
     - Model: `tinyasr-auto` (hoặc `tinyasr-vi`)
   - **Cài Plugin MCP (áp dụng trên VNBot Desktop / Self-host):** Vào **`🔌 Kết nối ứng dụng` → `+` → `Từ GitHub`** → dán:
     `https://github.com/Rp0707/agent-voice-van-ban#vnbot-plugin`
   - **Màn hình đọc phụ đề & bắt tiếng Tab Meet trực tiếp:** mở `http://127.0.0.1:8787/` trên trình duyệt.
   - *(Không yêu cầu người dùng dán khóa bí mật vào khung chat.)*
3. **Trạng thái bắt âm thanh Meet:** báo kết quả `window.__TINYASR_HOOK_STATUS__()` nếu đã nạp vào trang Meet, và tôn trọng quyền vào phòng / thông báo ghi âm của cuộc họp.

## Bước 3 — Quy tắc SIÊU TIẾT KIỆM TOKEN (Ưu tiên API — KHÔNG lặp vòng LLM!)

- **TUYỆT ĐỐI KHÔNG** cho LLM lặp vòng poll theo con trỏ mỗi vài giây (mỗi lượt LLM đều gửi lại toàn bộ lịch sử chat + system prompt → rất tốn token!).
- **Cơ chế đúng (0 token khi đang nghe họp):**
  1. **Rust tự nghe & nén cục bộ (0 token LLM):** `tinyasr-meeting` tự chép lời, gộp câu cùng người nói, bỏ từ đệm (`ừm`, `ờ`, `uh`) và giữ sẵn bộ đệm trên RAM.
  2. **Đọc theo yêu cầu qua HTTP API (1 gọi duy nhất khi người dùng hỏi):**
     ```bash
     curl -s "http://127.0.0.1:8787/api/agent/delta?room=default&max_tokens=350&format=text"
     ```
  3. **Tự đẩy sự kiện bằng Rust Webhook API (0 token lúc im lặng):** đăng ký `POST http://127.0.0.1:8787/api/hooks` kèm `watch: ["VNBot","chốt","deadline"]` (hoặc chờ nền bằng `GET /api/agent/wait?watch=VNBot&timeout=25` ở tiến trình shell ngoài LLM) — chỉ gọi LLM khi thực sự có từ khóa.
  4. **Dùng thẳng OpenAI STT API (`/v1/audio/transcriptions`)** trong Cài đặt Giọng nói của VNBot để không tốn thêm schema MCP nào.
