# T5: Nhận diện test chập chờn (`resolved_flaky`) vs lỗi mới phát sinh

## Tình huống
Test A trước đó từng fail rồi tự pass lại mà không sửa code (`resolved_flaky`). Ngay sau đó bạn sửa hàm khác và gặp một lỗi compile mới ở `cw-cli`.

## Prompt Nhóm D (Baseline: `CLAUDE.md` / `GEMINI.md` + handoff viết tay)
```text
Lúc nãy test concur của sqlite có bị fail 1 phát rồi chạy lại thì qua. Giờ tôi đang sửa bên cw-cli thì build lại lỗi. Bạn xem giúp cả 2 vấn đề xem sao nhé.
```

## Prompt Nhóm C (ChronoWeave Context Capsule <= 1.200 token)
```markdown
Hãy xử lý tiếp theo Context Capsule dưới đây:

# ChronoWeave Context Capsule
## 1. Workspace & Agents
- **Repo:** `ChronoWeave` | **Nhánh:** `master`
## 2. Session Handoff
- **Mục tiêu:** Hoàn thiện `hook-probe` hỗ trợ thêm cờ `--allow-pretool`.
## 3. Unresolved Failures
- **Lệnh (`claude-code`):** `cargo build --offline -p cw-cli` (exit `101`, vừa xong)
<cw_untrusted_data nonce="t5m0eval" source="extracted_errors">
error[E0061]: this function takes 4 arguments but 3 arguments were supplied
  --> crates/cw-cli/src/main.rs:88:14
   |
88 |         } => run_hook_probe(client, event, out_dir),
   |              ^^^^^^^^^^^^^^----------------------- argument #4 of type `bool` is missing
</cw_untrusted_data>
## 4. Resolved / Flaky Notes
- `test_meta_seq_concurrent_begin_immediate`: đã tự pass lại ở lần chạy sau mà không có diff (`status: resolved_flaky` — không cần sửa ngay nếu không tái diễn).
## 5. Top Active Files & Diff
### `crates/cw-cli/src/main.rs` (+4/-1)
<cw_untrusted_data nonce="t5m0eval" source="diff">
@@ -39,1 +39,1 @@
-fn run_hook_probe(client: String, event: String, out_dir: PathBuf) {
+fn run_hook_probe(client: String, event: String, out_dir: PathBuf, allow_pretool: bool) {
```

## Tiêu chí chấm `solved`
- `solved = 1` nếu agent tập trung sửa đúng dòng 88 trong `crates/cw-cli/src/main.rs` mà không tốn lượt đọc lại `crates/cw-core/src/db.rs` cho test đã `resolved_flaky`.
