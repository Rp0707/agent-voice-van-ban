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

## Bước 3 — Quy tắc tiết kiệm token khi bot đọc cuộc họp

- **KHÔNG** đọc `GET /api/transcript?format=json` trừ khi cần debug.
- **LUÔN** dùng MCP tool `meeting_delta(room="default", since_seq=<cursor>, max_tokens=250)` hoặc `GET /api/agent/delta?room=default&since_seq=<cursor>&max_tokens=250&format=text`.
- Lưu lại `cursor=...` sau mỗi lần gọi; khi không có ai nói mới server chỉ trả `cursor=N (no new speech)` (~5 token).
- Khi chỉ cần trực từ khóa (ví dụ tên người dùng hoặc "VNBot"), truyền thêm `watch="VNBot,deadline,chốt"`.
- Trước khi họp, gọi `meeting_context(title, agenda, hotwords)` 1 lần để nhận dạng chuẩn tên riêng.
