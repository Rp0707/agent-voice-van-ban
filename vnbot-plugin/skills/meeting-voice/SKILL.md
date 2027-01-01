---
name: meeting-voice
description: Đọc nội dung cuộc họp thời gian thực (Việt/Anh & 75+ ngôn ngữ) với lượng token tối thiểu qua server Rust tinyasr-meeting (MCP /api/agent/delta & OpenAI STT).
---

# Meeting Voice (VNBot Low-Token Rust Skill)

Dùng plugin này để đọc cuộc họp real-time mà **không tốn nhiều token**. Mọi bước gộp câu, lọc từ thừa (`ừm`, `ờ`, `uh`), lọc trùng và giới hạn ngân sách token đều chạy sẵn bằng Rust trên server `tinyasr-meeting` (`http://127.0.0.1:8787`).

## Quy tắc tiết kiệm token (ƯU TIÊN API — KHÔNG LẶP VÒNG LLM)

1. **KHÔNG lặp vòng gọi tool bằng LLM** (mỗi lượt LLM đều tốn token lịch sử hội thoại). Hãy để server Rust tự nghe & nén ở nền (**0 token**).
2. **Chỉ gọi 1 lần khi người dùng hỏi** (hoặc khi cần tóm tắt):
   - Qua HTTP API trực tiếp (ít tốn nhất): `GET http://127.0.0.1:8787/api/agent/delta?room=default&max_tokens=350&format=text`
   - Hoặc qua MCP: `meeting_delta(room="default", max_tokens=350)` / `meeting_summary_input(max_tokens=800)`.
3. **Chế độ trực từ khóa 0 token (Rust Push / Long-Poll API)**:
   - Đăng ký webhook đẩy sự kiện: `POST /api/hooks` với `{"room":"default","url":"...","watch":["VNBot","deadline"],"max_tokens":250}`
   - Hoặc chờ bằng shell ngoài LLM: `GET /api/agent/wait?room=default&watch=VNBot&timeout=25&format=text`.
4. **Bơm từ khóa trước khi họp** bằng `POST /api/context` (hoặc `meeting_context`) để nhận dạng chuẩn tên riêng & thuật ngữ.

## Khởi chạy nhanh trên máy bot (không cần cài Rust/cargo)

```bash
./scripts/vnbot-start.sh
```

Bắt âm thanh từ trình duyệt (Google Meet / Zoom / Teams) trên Linux của máy bot:

```bash
./scripts/vnbot-meet-capture.sh --room default --lang auto-turn
```

## Dùng làm STT cục bộ cho VNBot (thay Whisper cloud)

Trong VNBot **Cài đặt → Giọng nói → OpenAI-Compatible**, điền:
- **STT Base URL**: `http://127.0.0.1:8787/v1`
- **STT Model**: `tinyasr-auto` (hoặc `tinyasr-vi`, `whisper-1`)
