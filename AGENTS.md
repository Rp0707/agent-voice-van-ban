# Hướng Dẫn Tự Động Cho VNBot / AI Agent (Đọc Trước — Siêu Ít Token)

> **MỤC TIÊU:** Khi người dùng gửi repo này (`Rp0707/agent-voice-van-ban`), bot **TỰ ĐỘNG cài & chạy hết mọi thứ trên máy bot**, KHÔNG đọc lan man mã nguồn hay thư mục `models/` (tốn token), rồi **in hướng dẫn ngắn gọn các bước bấm tay trong giao diện VNBot** ngay trên đoạn chat.

## Bước 1 — Bot tự làm hết (CHỈ CHẠY 1 LỆNH DUY NHẤT)

**KHÔNG chạy `cargo build`** (máy bot không cần Rust — binary Linux x86_64 đã dựng sẵn tại `bin/tinyasr-meeting`).

Chạy ngay lệnh này trong thư mục repo:

```bash
bash ./scripts/vnbot-auto-setup.sh
```

Script này sẽ tự động:
1. Kiểm tra binary `bin/tinyasr-meeting` (nếu khác kiến trúc sẽ tự tải bản release).
2. Khởi chạy server `tinyasr-meeting` chạy nền ở `http://127.0.0.1:8787` (log tại `/tmp/tinyasr-meeting.log`).
3. Tự kiểm chứng 3 cổng thật: `/api/health`, `/v1/models` (OpenAI STT), và `/mcp` (MCP Streamable HTTP).
4. Kiểm tra sẵn công cụ bắt âm thanh trình duyệt (`parec` / `pw-record`) để nghe Google Meet / Zoom.
5. In sẵn bản báo cáo ngắn để bot gửi lại cho người dùng.

*(Nếu người dùng đang mở Google Meet / Zoom trên trình duyệt máy bot và nhờ nghe cuộc họp, bot chạy thêm nền: `nohup bash ./scripts/vnbot-meet-capture.sh --room default --lang auto-turn >/tmp/tinyasr-capture.log 2>&1 &`)*

## Bước 2 — Cách bot trả lời trên đoạn chat cho người dùng

Sau khi `vnbot-auto-setup.sh` chạy xong, bot trả lời **ngắn gọn bằng tiếng Việt** gồm đúng 3 phần:
1. **Đã tự làm & kiểm chứng xong:** nêu rõ server đang chạy ở `http://127.0.0.1:8787`, số ngôn ngữ sẵn sàng, kết quả kiểm tra `/api/health`, `/v1/models`, `/mcp`.
2. **Phần anh cần bấm kết nối trong giao diện VNBot (copy-paste là xong):**
   - **Cài Plugin MCP (để bot đọc họp siêu ít token):** Vào **Tích hợp → Cài Plugin** → dán link:
     `https://github.com/Rp0707/agent-voice-van-ban/tree/feat/meeting-plugin/vnbot-plugin`
   - **Gắn làm STT cục bộ (thay Whisper cloud / Recall.ai cho nút "Ghi âm cuộc họp trực tiếp"):** Vào **Cài đặt → Giọng nói → OpenAI-Compatible** → điền:
     - Base URL: `http://127.0.0.1:8787/v1`
     - Model: `tinyasr-auto` (hoặc `tinyasr-vi`)
   - **Màn hình đọc phụ đề trực tiếp:** mở `http://127.0.0.1:8787/` trên trình duyệt.
   - *(Không yêu cầu người dùng dán khóa bí mật vào khung chat; nếu dùng Recall.ai thì nhập trực tiếp trong ô cài đặt của VNBot.)*
3. **Trạng thái bắt âm thanh Meet (nếu có):** báo rõ máy bot có sẵn `parec`/`pw-record` hay chưa, và tôn trọng quyền vào phòng / thông báo ghi âm của cuộc họp.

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
