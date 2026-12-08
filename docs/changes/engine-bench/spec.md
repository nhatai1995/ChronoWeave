# Spec — engine-bench: an toàn dữ liệu (mức: quan trọng)

Phạm vi: crate `cw-bench` (publish = false). Các AC dưới đây chỉ bao phần **an toàn dữ liệu**, là phần duy nhất của thay đổi được gắn `mức: quan trọng` (có xoá đệ quy và ghi vào worktree). Các phép đo khác thuộc mức `thường`, verify theo từng bước trong `plan.md`.

## Bảo vệ dữ liệu thật
- AC-SAFE-01: KHI `--out`, temp root hoặc bất kỳ đường dẫn nào đưa vào cw-core (db, CAS root, workspace_root, fork dir) nằm trong `data_dir()` thật, trong `%LOCALAPPDATA%\ChronoWeave` mặc định, trong một repo nguồn hoặc trong gốc repo ChronoWeave (so sánh sau canonicalize, không phân biệt hoa thường trên Windows) THÌ bench dừng trước mọi thao tác ghi, exit ≠ 0. So sánh coi `\\?\C:` và `C:` (cũng như UNC verbatim và UNC thường) là một. Repo nguồn phải có thư mục `.git`; worktree liên kết và submodule bị từ chối.
- AC-SAFE-02: KHI một trong các thư mục được bảo vệ ở AC-SAFE-01 nằm **bên trong** temp root hoặc `--out` (chiều ngược lại) THÌ bench dừng, exit ≠ 0.
- AC-SAFE-03: KHI không canonicalize được một đường dẫn cần kiểm THÌ bench dừng (fail-closed), không đoán.
- AC-SAFE-04: KHI bench chạy THÌ cấu hình nạp bằng giá trị mặc định cố định, không đọc `config.toml` thật và không gọi Ollama.

## Không sửa repo nguồn
- AC-SAFE-05: KHI bench chạy xong (thành công, lỗi hoặc Ctrl+C) THÌ `git status --porcelain`, HEAD và mtime của `.git/index` của repo nguồn không đổi.
- AC-SAFE-06: KHI môi trường có sẵn `GIT_DIR`, `GIT_WORK_TREE`, `GIT_INDEX_FILE` hoặc `GIT_OBJECT_DIRECTORY` THÌ bench vẫn chỉ thao tác trên clone tạm; mọi lệnh git chạy với các biến `GIT_*` đã bị xoá và `GIT_CEILING_DIRECTORIES` đặt đúng bằng temp root (chặt hơn thư mục cha).
- AC-SAFE-07: KHI clone corpus THÌ dùng `--no-hardlinks` và `core.symlinks=false`, hooks trỏ tới thư mục rỗng, `core.fsmonitor=false`, `GIT_LFS_SKIP_SMUDGE=1`.
- AC-SAFE-08: KHI một path trong history là symlink, gitlink, chứa component `.git` (mọi kiểu hoa thường, kể cả dạng 8.3), `..`, ADS hoặc là path tuyệt đối THÌ bench không ghi path đó ra đĩa (symlink ghi thành file thường hoặc bỏ qua) và đếm vào `skipped`.
- AC-SAFE-09 *(áp dụng từ slice 4 — slice 1 chưa gọi checkpoint/rollback)*: KHI gọi `create_checkpoint` hoặc `rollback_checkpoint` THÌ workspace_root phải nằm dưới temp root và trùng `root_path` của workspace trong DB tạm; nếu không THÌ dừng trước khi gọi.

## Dọn dẹp và output
- AC-SAFE-10: KHI dọn dẹp THÌ chỉ xoá thư mục có file marker kèm nonce do chính lần chạy này tạo; xoá bằng `std::fs::remove_dir_all`. Handler Ctrl+C chỉ bật cờ dừng; vòng replay dừng với lý do `interrupted`, vẫn ghi kết quả từng phần rồi mới dọn. Khi panic, `Drop` dọn thư mục (vẫn kiểm marker).
- AC-SAFE-11: KHI `--out` đã tồn tại và không rỗng THÌ bench dừng, không ghi đè.
- AC-SAFE-12: KHI ghi kết quả vào repo (`eval/engine_bench/`) THÌ `eval/engine_bench/runs/` đã nằm trong `.gitignore` (daemon thật bỏ qua), và file baseline được commit chỉ chứa số liệu tổng hợp, không chứa đường dẫn hay nội dung của Rydex.
