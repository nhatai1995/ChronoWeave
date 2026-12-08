# Review — engine-bench slice 2 (2026-12-08)

Phạm vi: diff chưa commit trên `feat/engine-bench` (gốc `7cdf403`), gồm `crates/cw-bench/src/{gitcmd,corpus,replay,store,probe,safety,report,lib}.rs`, `tests/smoke_fixture.rs` và `docs/changes/engine-bench/plan.md`.

## Kiểm chứng
- `cargo test -p cw-bench`: 37 unit + 8 integration pass. `cargo clippy --workspace --all-targets -- -D warnings`: sạch.
- AC trace: 12/12 AC-SAFE có test pass (AC-SAFE-09 mới có 2 test).
- Hai lần smoke thật trên Rydex, seed 1: `event_stream_hash`, `db_row_counts` và `segments` trùng nhau. HEAD, index và status của Rydex không đổi.

## kit:code-reviewer — approve (critical 0, important 1)
- **Important (đã sửa):** `replay.rs`: Ctrl+C rơi đúng lúc đóng segment cuối thì `?` thoát ra và mất kết quả từng phần. Đã sửa: lỗi xảy ra khi cờ stop đã bật thì kết thúc với lý do `interrupted`.
- Nit (để lại):
  - `count_event` chỉ nhảy một mốc mỗi event khi `planned < 10`.
  - Probe decile 9 bị trộn hai trạng thái DB khi `target < estimate`.
  - `commits_replayed` đếm cả commit đang làm dở khi bị interrupt.
  - Path không phải UTF-8 bị `from_utf8_lossy` biến đổi.

## kit:security-reviewer — PASS (không có phát hiện nào)
- Đã kiểm `write_file`/`delete_file` (không traverse, không đi theo link), AC-SAFE-09 (canonical, so cả hai chiều, gọi trước mọi `create_checkpoint`), việc bỏ assert mỗi commit (không mở đường tới repo nguồn), parser `git log -z` (không bị injection) và output (không lộ path hay SHA).
- Gợi ý đã xử lý: sửa doc comment ở đầu `gitcmd.rs`.
- Gợi ý ghi lại cho slice 3: chặn tên thiết bị Windows trước khi `write_file` được dùng trong luồng chạy (xem plan).

Gate: PASS
