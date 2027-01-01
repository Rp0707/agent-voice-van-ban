---
name: meeting-voice
description: Đọc nội dung cuộc họp thời gian thực (Việt/Anh & 75+ ngôn ngữ) với lượng token tối thiểu qua server Rust tinyasr-meeting (MCP /api/agent/delta & OpenAI STT).
---

# Meeting Voice (VNBot Low-Token Rust Skill)

Dùng plugin này để đọc cuộc họp real-time mà **không tốn nhiều token**. Mọi bước gộp câu, lọc từ thừa (`ừm`, `ờ`, `uh`), lọc trùng và giới hạn ngân sách token đều chạy sẵn bằng Rust trên server `tinyasr-meeting` (`http://127.0.0.1:8787`).

## Quy tắc tiết kiệm token (BẮT BUỘC)

1. **Luôn dùng `meeting_delta` kèm `since_seq`**:
   - Lần đầu gọi: `meeting_delta(room="default", since_seq=0, max_tokens=250)` → lưu lại giá trị `cursor=...` trả về.
   - Các lần sau: truyền `since_seq=<cursor cũ>`. Nếu chưa có ai nói mới, server trả `cursor=N (no new speech)` (~5 token).
2. **Dùng `watch` khi chỉ cần trực lệnh / từ khóa**:
   - Ví dụ `meeting_delta(since_seq=12, watch="VNBot,deadline,chốt")` — Rust tự lọc, tiết kiệm 90%+ token.
3. **Bơm từ khóa trước khi họp** bằng `meeting_context(title, agenda, hotwords)` để nhận dạng đúng tên riêng & thuật ngữ.
4. **Chỉ gọi `meeting_summary_input(max_tokens=800)`** khi người dùng yêu cầu tóm tắt toàn bộ cuộc họp.
5. **Không đọc raw `/api/transcript?format=json`** trừ khi cần debug — luôn ưu tiên MCP `meeting_delta` hoặc `GET /api/agent/delta?format=text`.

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
