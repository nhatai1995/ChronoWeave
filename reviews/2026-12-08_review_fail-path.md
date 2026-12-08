# Review — trích path từ dòng FAIL/FAILED (2026-12-08)

Phạm vi: `crates/cw-core/src/extractor.rs` (`extract_mentioned_paths`), `crates/cw-core/tests/edge_quality.rs`. Review inline (diff < 50 dòng, logic thuần).

## Important (đã sửa)
- `extractor.rs` regex `FAIL_LINE_RE`: `\s` trong chế độ `(?m)` khớp cả `\n`, nên dòng `FAIL` trơn (Go) lấy path ở dòng sau. Sửa: dùng `[ \t]`. Test: `go_fail_lines_name_a_package_not_a_file`.

## Nit (có từ trước, không sửa)
- `extract_ts_node_errors` chèn cả phần đuôi dòng `FAIL` (vd. `src/a.ts > suite > test` của vitest) vào `file_refs`. Path rác không khớp rev nào nên vô hại; path đúng nay đã có nhờ regex mới.

## Kiểm chứng
- `cargo test --workspace` 161 pass; clippy `-D warnings` sạch.
- Smoke Rydex `fail-path-a`: hash, `db_row_counts`, `quality` trùng `edge-tier-a`. Bench không đo được thay đổi vì output planted luôn có `path:line`.
