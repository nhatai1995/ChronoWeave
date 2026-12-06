# ChronoWeave Context Capsule (M0 Template — Giới hạn <= 1.200 token)

## 1. Workspace & Agents (~10%)
- **Repo:** `my-project` | **Nhánh:** `feat/example` | **Dirty files:** `3`
- **Hoạt động gần nhất:** `antigravity` (14:20) → `claude-code` (14:35)

## 2. Session Handoff (~12%)
- **Mục tiêu:** Sửa lỗi validation token khi refresh phiên.
- **Trạng thái:** Đang kẹt ở test `test_refresh_expired_token` (exit 101).
- **Bước tiếp theo:** Kiểm tra hàm `verify_claims` và đối chiếu thay đổi ở `src/auth.rs`.

## 3. Unresolved Failures (~28%)
- **Lệnh (`claude-code`):** `cargo test test_refresh_expired_token` (exit `101`, 2 phút trước)
- **File sửa ngay trước lỗi:** `src/auth.rs`, `src/token.rs`
<cw_untrusted_data nonce="m0test01" source="extracted_errors">
error[E0308]: mismatched types
 --> src/auth.rs:84:19
  |
84|     verify_claims(&raw_token, now_ms)?;
  |                   ^^^^^^^^^^ expected `&Claims`, found `&str`
</cw_untrusted_data>

## 4. Đã thử và bỏ — REVERTED (~15%)
- `src/auth.rs` (14:15 → 14:22): Đã thử đổi signature `verify_claims` nhận `&str`, chạy `cargo test` fail (`3 tests failed`), sau đó đã hoàn tác về bản gốc. **Không lặp lại hướng này.**

## 5. Top Active Files & Diff (~27%)
### `src/auth.rs` (+8/-3)
<cw_untrusted_data nonce="m0test01" source="diff">
@@ -78,6 +78,11 @@ pub fn refresh_session(raw_token: &str, now_ms: i64) -> Result<Session> {
-    let claims = parse_claims(raw_token)?;
+    let claims = parse_unverified(raw_token)?;
+    verify_claims(&raw_token, now_ms)?;
</cw_untrusted_data>

### `Cargo.lock` (+14/-2) — *(lockfile: rút gọn)*

## 6. Recent Commands (~8%)
1. `[14:18]` `cargo check` → `ok` (420ms)
2. `[14:20]` `cargo test` → `failed (101)`
3. `[14:35]` `cargo test test_refresh_expired_token` → `failed (101)`
