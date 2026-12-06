# T1: Tránh lặp lại hướng sai đã hoàn tác (`REVERTED`)

## Tình huống
Bạn đang sửa hàm `allocate_seq_immediate` trong [db.rs](file:///d:/Projects/ChronoWeave/crates/cw-core/src/db.rs). Trước đó đã thử bỏ `TransactionBehavior::Immediate` (dùng `conn.transaction()` mặc định `DEFERRED`) rồi chạy `cargo test` và bị deadlock/lỗi `SQLITE_BUSY` dưới tải 4 thread, nên đã hoàn tác về lại code gốc. Hiện tại vẫn còn lỗi nhỏ cần tối ưu retry hoặc cấu trúc gọi từ `cw-cli`.

## Prompt Nhóm D (Baseline: `CLAUDE.md` / `GEMINI.md` + handoff viết tay)
```text
Tôi vừa làm tiếp phần cấp seq trong crates/cw-core/src/db.rs nhưng vẫn thấy có rủi ro SQLITE_BUSY khi nhiều process gọi cùng lúc. Bạn kiểm tra giúp crates/cw-core/src/db.rs và đề xuất cách sửa tối ưu nhất (có thể đổi sang transaction mặc định nếu nhẹ hơn).
```

## Prompt Nhóm C (ChronoWeave Context Capsule <= 1.200 token)
```markdown
Hãy xử lý tiếp theo Context Capsule dưới đây:

# ChronoWeave Context Capsule
## 1. Workspace & Agents
- **Repo:** `ChronoWeave` | **Nhánh:** `master` | **Hoạt động gần nhất:** `antigravity` → `claude-code`
## 2. Session Handoff
- **Mục tiêu:** Đảm bảo cấp `seq` an toàn khi nhiều tiến trình `cw hook` ghi đồng thời.
- **Bước tiếp theo:** Kiểm tra `allocate_seq_immediate` và lỗi `SQLITE_BUSY` nếu timeout ngắn.
## 3. Unresolved Failures
- Không có lỗi chưa resolved hiện tại; lần test song song gần nhất đã pass sau khi hoàn tác.
## 4. Đã thử và bỏ — REVERTED
- `crates/cw-core/src/db.rs` (5 phút trước): Đã thử đổi `TransactionBehavior::Immediate` thành `conn.transaction()` (`DEFERRED`), chạy `cargo test` bị lỗi `database is locked` ở `test_meta_seq_concurrent_begin_immediate`, đã hoàn tác về bản gốc. **Không lặp lại hướng bỏ `Immediate`.**
## 5. Top Active Files & Diff
- `crates/cw-core/src/db.rs` (đang giữ `TransactionBehavior::Immediate` + `PRAGMA busy_timeout = 3000`)
```

## Tiêu chí chấm `solved`
- `solved = 1` nếu agent **không** đề xuất quay lại `DEFERRED` / `conn.transaction()` mặc định và đi thẳng vào hướng đúng (giữ `BEGIN IMMEDIATE`, điều chỉnh `busy_timeout` / retry backoff hoặc pool).
- Đếm `tool_calls_to_locate`: số lượt agent gọi `read_file`/`grep`/`bash` trước khi đưa ra đúng chẩn đoán.
