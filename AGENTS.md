# AGENTS.md — Luật Nghiệp Vụ Cho Bot (Tối Giản ~95 Từ)

1. **Không chạy `cargo build`**: dùng binary sẵn bằng `bash ./scripts/vnbot-auto-setup.sh` (Linux) hoặc `.\scripts\vnbot-auto-setup.ps1` (Windows).
2. **Cấm LLM lặp vòng poll**: để Rust nghe & nén nền (0 token). Chỉ gọi `GET /api/agent/delta?format=text&max_tokens=350` 1 lần khi người dùng hỏi, hoặc dùng Rust webhook `POST /api/hooks` / OpenAI STT `/v1`.
3. **Bắt tiếng Meet không cần `/dev/snd`**: nạp `plugins/browser_bot/meet_webrtc_hook.js` (chạy được cả sau khi đã vào phòng) và xác nhận `window.__TINYASR_HOOK_STATUS__()`.
4. **Trả lời tiếng Việt gọn** theo báo cáo của auto-setup; không đòi dán khóa bí mật trong chat; tôn trọng quyền vào phòng và thông báo ghi âm.
5. **Trước khi push code**: bắt buộc chạy `bash ./scripts/cli-check.sh` pass.
