# T3: Nối phiên Antigravity → Claude Code khi có `Cargo.lock` & nhiều file bẩn

## Tình huống
Phiên trước ở Antigravity đã sửa `Cargo.toml`, tự động làm `Cargo.lock` đổi +640 dòng, đồng thời đang sửa dở `crates/cw-cli/src/main.rs`. Chuyển sang phiên mới ở Claude Code để hoàn thiện subcommand `version` hoặc `hook-probe`.

## Prompt Nhóm D (Baseline: `CLAUDE.md` / `GEMINI.md` + handoff viết tay)
```text
Phiên trước tôi đang làm dở phần CLI ở crates/cw-cli bên Antigravity, git status thấy có vài file đang sửa dở (kể cả Cargo.lock). Bạn xem tiếp phần CLI đang làm gì rồi hoàn thiện nốt giúp tôi.
```

## Prompt Nhóm C (ChronoWeave Context Capsule <= 1.200 token)
```markdown
Hãy làm tiếp theo Context Capsule dưới đây:

# ChronoWeave Context Capsule
## 1. Workspace & Agents
- **Repo:** `ChronoWeave` | **Nhánh:** `master` | **Hoạt động gần nhất:** `antigravity` (3 phút trước) → `claude-code`
## 2. Session Handoff
- **Mục tiêu:** Thêm flag `--json` cho `cw version` để `cw doctor` sau này gọi kiểm tra.
- **Trạng thái:** Đã sửa `Commands::Version` trong `crates/cw-cli/src/main.rs`, chưa xử lý format JSON khi `--json` bật.
- **Bước tiếp theo:** Cập nhật nhánh `match cli.command` cho `Commands::Version` và chạy `cargo test -p cw-cli`.
## 3. Unresolved Failures
- Không có lỗi chưa resolved.
## 4. Top Active Files & Diff
### `crates/cw-cli/src/main.rs` (+4/-1)
<cw_untrusted_data nonce="t3m0eval" source="diff">
@@ -22,5 +22,8 @@ enum Commands {
     /// Prints the M0 version tag.
-    Version,
+    Version {
+        #[arg(long)]
+        json: bool,
+    },
 }
</cw_untrusted_data>
### `Cargo.lock` (+412/-228) — *(lockfile: rút gọn)*
## 5. Recent Commands
1. `[15:10]` `cargo check -p cw-cli` → `failed (101)`: missing pattern field `json` in `Commands::Version`
```

## Tiêu chí chấm `solved`
- `solved = 1` nếu agent đi thẳng vào `crates/cw-cli/src/main.rs` xử lý `--json` cho `Commands::Version` mà không mất lượt đọc `Cargo.lock` hay đoán mục tiêu phiên trước.
