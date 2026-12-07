# Review — engine-bench slice 3 (planted episodes + quality)

Ngày: 2026-12-08 · Branch: `feat/engine-bench` · Phạm vi: diff chưa commit của slice 3 + commit `e29e134` (`safety.rs`).
Reviewer: `kit:code-reviewer` + `kit:security-reviewer` (song song).

## Kết quả
| Reviewer | Critical | Important | Nit | Gate |
|---|---|---|---|---|
| code | 0 | 2 | 3 | approve |
| security | 0 | 0 | 0 (1 gợi ý test) | PASS |

## Findings và xử lý
| # | Mức | Nội dung | Xử lý |
|---|---|---|---|
| 1 | Important | File planted là untracked và không bao giờ bị xoá, nên tích dần lại. `git status --untracked-files=all` trong `create_checkpoint` liệt kê hết chúng ở mọi checkpoint sau đó. Ở tier lớn (≤2.000 episode) sẽ vượt cap 2.000 entry và làm lệch latency `create_checkpoint`. | **Đã sửa.** `EpisodeSink::remove_planted` xoá file khi episode xong, hoặc khi bị bỏ qua ở H0. Thao tác này đi qua `Corpus::delete_file`, không theo link. Test `every_variant…` kiểm không còn file `__cwb*`; đã thử bỏ lời gọi xoá thì test đỏ. |
| 2 | Important | Vi phạm luật ≤3 tham số / ≤50 dòng: `make_spec` (56 dòng, 4 tham số), `EpisodeRunner::new`, `has_edge`/`sources_of`/`targets_of` (5 tham số), `EdgeAcc::add`. | **Đã sửa.** Thêm `SpecInput`, tách `make_texts` và `make_commands`, thêm `EpisodePlan`. Truy vấn cạnh chuyển thành method của `Scorer`. `EdgeAcc::add` nhận `Observation`. |
| 3 | Nit | Nhãn tuổi trong `summary.md` lệch khi có ít hơn 5 nhóm. | **Đã sửa.** `AgeScore { bucket }` giữ chỉ số của nhóm. |
| 4 | Nit | Lỗi serde bị nuốt thành key rỗng trong `episode_summary`. | **Đã sửa.** Dùng `Variant::name()`. |
| 5 | Nit | Event của episode chiếm một phần target, nên vài episode cuối có thể không được bắt đầu. | Giữ nguyên. `planned` và `completed` đều hiện trong summary. |
| 6 | Gợi ý (security) | Thêm test hồi quy dùng symlink/junction ở thư mục top-level cho `capture_planted`. | Hoãn. Hiện đã được phủ gián tiếp qua test `write_file` và `resolve_safe_workspace_rel_path` của cw-core. |

## Kiểm chứng sau khi sửa
- `cargo test -p cw-bench`: 43 unit + 2 + 1 + 7 integration đều pass.
- `cargo clippy --workspace --all-targets -- -D warnings`: sạch.
- Smoke Rydex 2 lần sau khi sửa: xem phần "Kết quả slice 3" trong `docs/changes/engine-bench/plan.md`.
