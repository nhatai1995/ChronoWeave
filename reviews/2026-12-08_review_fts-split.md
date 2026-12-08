# Review — FTS multi-term split (engine-bench bước 2) — 2026-12-08

Phạm vi: `crates/cw-core/src/fts.rs` (mới), `crates/cw-core/src/db.rs`, `crates/cw-core/src/lib.rs`, `crates/cw-bench/tests/episode_edges.rs`.
Reviewer: `kit:code-reviewer` (approve, critical=0 important=1), `kit:security-reviewer` (Gate PASS, 0 finding).

## Findings và xử lý

| # | Mức | Nguồn | Finding | Xử lý |
|---|---|---|---|---|
| 1 | Important | code | Không test nào gọi `search_memory_filtered` với filter kind/since; filter-trước-LIMIT ở đường AND/OR không được bảo vệ | Đã sửa: `kind_and_since_filters_apply_before_limit_on_and_and_or` (handoff mới hơn + cmd cũ hơn `since`, `limit=1`, cả AND và OR) |
| 2 | Gợi ý hiệu năng | security | Query toàn từ < 3 ký tự nhưng cả chuỗi ≥ 3 (`ab cd`) rơi xuống `LIKE` quét toàn workspace, trước đây là MATCH | Đã sửa: `split_query_terms` trả cả chuỗi làm một phrase term như hành vi cũ; `LIKE` chỉ còn cho keyword < 3 ký tự |
| 3 | Nit | code | LIKE chỉ fold ASCII, trigram fold Unicode → coverage có thể đếm thiếu với non-ASCII | Đã ghi rõ trong doc comment `run_match`; chỉ ảnh hưởng thứ tự nhánh OR |
| 4 | Nit | code + security | Chi phí OR fallback với term phổ biến (≤ 8 LIKE/dòng, sort toàn tập) | Không sửa; theo dõi bằng `probe_fts` ở tier lớn |

## Kiểm chứng
- `cargo test --workspace --no-fail-fast`: 146 passed, 0 failed.
- `cargo clippy --workspace --all-targets -- -D warnings`: sạch.
- Bench smoke Rydex `fts-split-a` vs `bench-fix-c` (cùng stream hash `205758e2`): generic + file R@10 0.00 → 1.00; generic + scope R@10 0.00 → 0.67; cạnh/FIXED_BY/generic không đổi; `probe_fts` p95 4957 → 5026 µs (≈1.01×, ngưỡng 1.5×).
