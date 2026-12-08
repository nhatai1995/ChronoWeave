# Review — bước 3 "Cạnh" (2026-12-08)

Phạm vi: `eec7509..329fde3` trên `feat/engine-bench`, gồm 5 commit:
- bench: top-tier metric, header bảng
- cw-core: net diff cho nguồn FIXED_BY, tier confidence, `linked_files_for_cmd` có ORDER BY

Reviewer: `kit:code-reviewer`. Không chạy security-reviewer, vì diff không đụng input, auth, secret hay endpoint mới.

**Phán quyết:** approve. Critical 0, Important 0.

## Điểm đã soát, không có lỗi
- **Cửa sổ `seq`** của `fix_candidate_revs`: giống hệt query cũ.
- **`net_effective_revs`:**
  - Rev excluded đầu tiên vẫn quyết định baseline.
  - Các path đan xen không ảnh hưởng nhau.
  - Hash `None` không bao giờ bằng nhau.
- **Nhánh flaky:** `all(excluded)` tương đương `intervening_revs.is_empty()` cũ. Edit triệt tiêu nhau vẫn ra `resolved`, đúng Q9.
- **Reader của FIXED_BY rev:** chỉ có bench và `attach_causal_links`. Không nơi nào giả định một failure `resolved` luôn có cạnh rev.
- **`mention_text`:** cùng công thức với code cũ. `find_prev_fail` đọc lại text đã redact và cắt, đúng như lúc ghi.
- **SQL `GROUP BY` / `ORDER BY MAX(..)`** hợp lệ trong SQLite. `i64::try_from(limit)` an toàn.

## Nits
| # | Nit | Xử lý |
|---|---|---|
| 1 | Hai dòng trống thừa ở chỗ hàm bị xoá (`compiler.rs`, `db_ops.rs`) | Đã sửa |
| 2 | `effective.contains` trên `Vec` là O(n²) khi cửa sổ dài | Đã sửa: `net_effective_revs` trả `HashSet` |
| 3 | Thang MENTIONED (1.0/0.4) và tier EDITED_BEFORE so chung | Đã thêm comment ở `linked_files_for_cmd` |
| 4 | Chưa có test tích hợp `top_tier_*` qua `Scorer` với DB thật | Bỏ qua: `episode_edges.rs` đã chạy `Scorer` trên DB thật và pin `top_tier_hit = 1`, EDITED_BEFORE top-tier = 1,0 |

## Kiểm tra sau khi sửa
`cargo test --workspace` có 159 pass, 0 fail. `cargo clippy --workspace --all-targets -D warnings` sạch.
