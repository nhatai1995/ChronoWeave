# Review — engine-bench slice 1 (cw-bench, an toàn dữ liệu) — 2026-12-07

Phạm vi: `crates/cw-bench` (safety, gitcmd, corpus, replay, measure, report, main) và spec `docs/changes/engine-bench/spec.md` (AC-SAFE-01…12).
Hình thức: doubt review đối kháng 2 vòng (vòng 1 trên plan, vòng 2 trên code thật) + skeleton check của architect.

## Vòng 1 (plan): 10 phát hiện, giữ cả 10
Nặng nhất:
- Repo ChronoWeave đang là workspace được daemon thật theo dõi, mà `eval/engine_bench/runs/` chưa bị ignore.
- `GIT_*` kế thừa từ môi trường làm `git reset` chạy vào repo thật.
- Guard đường dẫn yếu.
- Rollback `force` vào nhầm root.
- Clone dùng hardlink.
- Filter/hook/LFS.

Tất cả đã thành AC-SAFE-01…12.

## Vòng 2 (code)
Không tìm thấy đường nào xoá hoặc ghi đè dữ liệu thật hay repo nguồn.

| # | Phát hiện | Mức | Trạng thái |
|---|---|---|---|
| 1 | Đường >260 ký tự canonicalize ra `\\?\C:` còn root ra `C:` → guard cho ghi `--out`/scratch vào trong repo nguồn (đã tái hiện) | Cao | Đã sửa: chuẩn hoá prefix trong `comparable_components`; unit test + e2e `refuses_long_output_path_inside_source_repo` |
| 2 | Không có handler Ctrl+C / `Drop` → bản clone Rydex private nằm lại trong `%TEMP%` | Trung bình | Đã sửa: crate `ctrlc` bật cờ → `interrupted` + ghi kết quả từng phần; `Drop` dọn khi panic (vẫn kiểm marker) |
| 3 | `ScratchDir::create` tạo thư mục trước rồi mới kiểm | Trung bình | Đã sửa: `Guard::check_parent(base)` chạy trước khi tạo; test xác nhận không ghi gì |
| 4 | Nguồn là worktree liên kết hoặc submodule (`.git` là file) → checkout chính không được bảo vệ | Trung bình | Đã sửa: bắt buộc `.git` là thư mục |
| 5 | Hai lần chạy song song cùng `--out` ghi đè lên nhau | Thấp | Đã sửa: file khoá `create_new` khi giữ chỗ output |
| 6 | `--rydex-path` tương đối: kiểm một đường, dùng một đường khác | Thấp | Đã sửa: dùng chung một đường đã canonicalize |
| 7 | Commit gốc checkout nguyên khối (chỉ dựa vào `core.protectNTFS`); `CW_DATA_DIR` tương đối; spec ghi sai về ceiling | Ghi chú | Spec đã sửa cho khớp; phần còn lại đưa vào việc của slice 2 |

## Skeleton check (architect)
An toàn, PRNG, clock, tính tất định và cách chia module đều khớp plan. Có 4 chỗ lệch chặn các slice sau, cần làm đầu slice 2:
- decile chia theo target;
- Driver bị tiêu thụ và chỉ phục vụ 1 workspace;
- `Corpus::apply` gộp hai pha;
- schema results.json đang tính cho 1 corpus.

Thêm rủi ro throughput: khoảng 37 event/s, nên quick ≈ 45 phút. Chi tiết ở mục "Việc phải làm đầu slice 2" của plan.md.

## Kiểm chứng
- `cargo test -p cw-bench`: 25 unit + 4 e2e pass.
- `cargo clippy --workspace --all-targets -D warnings`: sạch.
- `cargo test --workspace`: xanh.
- Smoke thật trên Rydex chạy 2 lần với seed 1: `event_stream_hash` và số dòng trùng nhau.
- DB thật: 0 dòng của bench.
- Rydex: HEAD và status không đổi.
- Thư mục scratch đã được dọn.
