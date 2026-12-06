# Giao thức Eval Sớm M0 (Go / No-Go Gate)

Mục tiêu của M0 là kiểm chứng **trước khi viết code M1** xem **Context Capsule (Nhóm C)** có thực sự vượt trội hơn **Baseline `CLAUDE.md` / `GEMINI.md` + handoff viết tay (Nhóm D)** trên chính quy trình làm việc Antigravity + Claude Code của bạn hay không.

## 1. Thiết lập thử nghiệm
- Chọn **5 tác vụ thực tế** từ repo bạn đang làm (ví dụ: debug lỗi test, nối tiếp tính năng đang làm dở khi chuyển từ Antigravity sang Claude Code hoặc ngược lại, sửa lỗi build liên quan nhiều file).
- So sánh **4 nhóm** (trọng tâm đối đầu là **C vs D**):
  - **Nhóm A:** Không cung cấp ngữ cảnh bổ sung (chỉ gửi prompt yêu cầu làm tiếp).
  - **Nhóm B:** Kèm đầu ra `git status` + `git diff`.
  - **Nhóm C (ChronoWeave):** Đính kèm **Context Capsule** (< 1.200 token) lắp theo mẫu `eval/m0/capsule_template.md`.
  - **Nhóm D (Đối thủ mạnh nhất):** Dùng `CLAUDE.md` / `GEMINI.md` sẵn có + 1 đoạn handoff viết tay 3–5 dòng.
- Mỗi tác vụ chạy **tối thiểu 3 lần** (mở phiên mới hoàn toàn để tránh rò rỉ ngữ cảnh) nhằm khử tính ngẫu nhiên của LLM.

## 2. Các chỉ số ghi vào `scoreboard.csv`
1. `solved` (`1` hoặc `0`): Tác vụ có hoàn thành đúng ngay ở lượt giải quyết chính không.
2. `tool_calls_to_locate`: Số lượt agent gọi tool đọc file/tìm kiếm trước khi xác định đúng vị trí cần sửa.
3. `input_tokens`: Tổng token đầu vào của phiên (hoặc ước lượng số ký tự ngữ cảnh nạp đầu phiên).

## 3. Cổng Go / No-Go để bước vào M1
- **Đạt (GO):**
  1. Nhóm **(C)** thắng hoặc hòa Nhóm **(D)** ở **tối thiểu 3/5 tác vụ** về `tool_calls_to_locate` và giảm tổng token đầu vào trung bình.
  2. Đã thu được payload hook thật từ `fixtures/hook_probes/` cho Claude Code (`PostToolUse` + `PostToolUseFailure`) và xác nhận được hành vi 4 event của Antigravity trên Windows.
- **Chưa đạt (NO-GO):** Dừng lại chỉnh sửa cấu trúc `capsule_template.md` (ví dụ tăng trọng số lỗi, đổi cách nén diff hoặc tóm tắt `REVERTED`) rồi đo lại trước khi code M1.
