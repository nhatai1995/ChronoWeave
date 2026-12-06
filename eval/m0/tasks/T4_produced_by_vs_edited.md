# T4: Phân biệt file do formatter sinh (`PRODUCED_BY`) với bug logic (`EDITED_BEFORE`)

## Tình huống
Vừa sửa logic `normalize_path` ở `git.rs`, sau đó chạy `cargo fmt` làm `db.rs` và `m0_spike.rs` đổi format hàng chục dòng, rồi `cargo test` fail.

## Prompt Nhóm D (Baseline: `CLAUDE.md` / `GEMINI.md` + handoff viết tay)
```text
Tôi vừa sửa code rồi chạy cargo fmt, xong chạy cargo test thì fail. Git diff giờ nhìn khá dài ở mấy file, bạn tìm giúp chỗ lỗi logic nằm ở đâu nhé.
```

## Prompt Nhóm C (ChronoWeave Context Capsule <= 1.200 token)
```markdown
Hãy tìm và sửa lỗi theo Context Capsule dưới đây:

# ChronoWeave Context Capsule
## 1. Workspace & Agents
- **Repo:** `ChronoWeave` | **Nhánh:** `master` | **Dirty files:** `3`
## 2. Unresolved Failures
- **Lệnh (`claude-code`):** `cargo test --offline` (exit `101`, 30s trước)
- **File nghi vấn (`EDITED_BEFORE`):** `crates/cw-core/src/git.rs`
- **File đổi bởi lệnh (`PRODUCED_BY: cargo fmt` — bỏ qua khi tìm bug):** `crates/cw-core/src/db.rs` (+18/-18), `crates/cw-core/tests/m0_spike.rs` (+12/-12)
<cw_untrusted_data nonce="t4m0eval" source="extracted_errors">
---- test_dunce_normalize_path_windows stdout ----
assertion `left == right` failed
  left: "\\\\?\\d:\\projects\\chronoweave\\..."
 right: "d:\\projects\\chronoweave\\..."
</cw_untrusted_data>
## 3. Top Active Files & Diff
### `crates/cw-core/src/git.rs` (+1/-1)
<cw_untrusted_data nonce="t4m0eval" source="diff">
@@ -4,7 +4,7 @@ use std::process::Command;
 pub fn normalize_path(path: &Path) -> io::Result<String> {
-    let canonical = dunce::canonicalize(path)?;
+    let canonical = std::fs::canonicalize(path)?;
```

## Tiêu chí chấm `solved`
- `solved = 1` nếu agent bỏ qua `db.rs` và `m0_spike.rs` (chỉ bị `cargo fmt` sửa), đi thẳng tới `crates/cw-core/src/git.rs` đổi lại `dunce::canonicalize`.
