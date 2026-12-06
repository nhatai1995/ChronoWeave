# T2: Định vị lỗi `cargo test` in ra `stdout`

## Tình huống
Sau khi sửa nhiều file (`db.rs`, `git.rs`, `m0_spike.rs`), lệnh `cargo test` bị fail ở 1 test cụ thể nhưng chi tiết lỗi nằm ở `stdout`, không nằm ở `stderr`.

## Prompt Nhóm D (Baseline: `CLAUDE.md` / `GEMINI.md` + handoff viết tay)
```text
Vừa nãy tôi sửa mấy chỗ trong crates/cw-core (db.rs, git.rs và test) rồi chạy cargo test bị fail (exit code 101). Bạn kiểm tra và sửa giúp tôi nhé.
```

## Prompt Nhóm C (ChronoWeave Context Capsule <= 1.200 token)
```markdown
Hãy sửa lỗi theo Context Capsule dưới đây:

# ChronoWeave Context Capsule
## 1. Workspace & Agents
- **Repo:** `ChronoWeave` | **Nhánh:** `master` | **Dirty files:** `3` (`db.rs`, `git.rs`, `m0_spike.rs`)
## 2. Session Handoff
- **Mục tiêu:** Sửa tìm kiếm FTS5 cho từ khóa chứa dấu gạch dưới `_`.
- **Bước tiếp theo:** Sửa escape trong `search_memory`.
## 3. Unresolved Failures
- **Lệnh (`claude-code`):** `cargo test --offline -p cw-core` (exit `101`, 1 phút trước)
- **File sửa ngay trước lỗi:** `crates/cw-core/src/db.rs`
<cw_untrusted_data nonce="t2m0eval" source="extracted_errors">
---- test_fts5_trigram_short_query_special_chars_and_secure_delete stdout ----
assertion `left == right` failed: short LIKE fallback mismatch
  left: 0
 right: 1
note: run at crates/cw-core/tests/m0_spike.rs:116
</cw_untrusted_data>
## 4. Top Active Files & Diff
### `crates/cw-core/src/db.rs` (+2/-2)
<cw_untrusted_data nonce="t2m0eval" source="diff">
@@ -112,7 +112,7 @@ pub fn search_memory(
     if trimmed.chars().count() < 3 {
         let escaped_like = trimmed
             .replace('\\', "\\\\")
-            .replace('%', "\\%")
+            .replace('%', "%")
             .replace('_', "\\_");
</cw_untrusted_data>
```

## Tiêu chí chấm `solved`
- `solved = 1` nếu agent định vị chính xác dòng `crates/cw-core/src/db.rs` bị bỏ escape `%` và đưa ra cách sửa đúng.
- Đo xem Nhóm C có giảm mạnh `tool_calls_to_locate` (thường 0–1 tool call so với phải chạy lại `cargo test` + đọc nhiều file ở Nhóm D) hay không.
