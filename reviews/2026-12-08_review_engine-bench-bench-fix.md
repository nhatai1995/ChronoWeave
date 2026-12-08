# Review: engine-bench bench-fix (probe có ngữ cảnh và FIXED_BY đã loại noise)

Ngày: 2026-12-08 · Branch: `feat/engine-bench` · Phạm vi: diff chưa commit trong `crates/cw-bench` và `docs/changes/engine-bench`.
Reviewer: `kit:code-reviewer`. Không chạy `kit:security-reviewer` vì diff không chạm input, auth, secret hay endpoint.

## Kết quả
| Reviewer | Critical | Important | Nit | Gate |
|---|---|---|---|---|
| code | 0 | 0 | 3 | approve |

## Findings và xử lý
| # | Mức | Nội dung | Xử lý |
|---|---|---|---|
| 1 | Nit | Doc comment `QualityReport` dài quá một dòng | **Đã sửa:** tách thành hai dòng `///`. |
| 2 | Nit | Bảng FIXED_BY đã loại noise vẫn in header khi map rỗng | Giữ nguyên. Smoke luôn có episode `fixed_by`, và header trống vẫn đọc được. |
| 3 | Nit | Ca hỗn hợp (noise giải trước và pass thật cũng được nối) bị loại hết mà không được ghi rõ | **Đã sửa:** doc comment `ExclNoiseRecall` ghi rõ hành vi này. |

## Kiểm chứng
- `cargo test -p cw-bench`: 43 unit, 2 + 1 + 7 integration, đều pass. `cargo clippy --workspace --all-targets -- -D warnings` sạch.
- Smoke Rydex seed 1, chạy 2 lần (`bench-fix-b`, `bench-fix-c`):
  - `event_stream_hash`, `db_row_counts` và mọi chỉ số cũ trùng run chốt slice 3 (s3-f); hai run trùng nhau.
  - Kết quả số: xem mục "Bench-fix" trong `docs/changes/engine-bench/plan.md`.
