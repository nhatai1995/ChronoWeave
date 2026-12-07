# Plan — engine-bench (Bước 1: benchmark engine bằng replay, không LLM)

Quyết định: xem `decisions.md`. AC an toàn: xem `spec.md`.

## Mục tiêu
Crate `crates/cw-bench` (publish = false) gọi thẳng API `cw-core`. Nó replay dòng edit thật từ history của Rydex và ripgrep (tag `14.1.1`), cộng các episode lỗi cài sẵn có seed, vào một data dir tạm, rồi đo:
1. Dung lượng: byte/event, tách theo bảng, FTS, output, causal_links và CAS (byte logic so với trên đĩa).
2. Độ trễ p50/p95/p99 theo decile kích thước DB.
3. recall@k và MRR cho các episode cài sẵn; độ chính xác của cạnh nhân quả.
4. Mức khôi phục đúng từng byte so với git, kèm phân loại chỗ thiếu; khôi phục theo thời điểm báo `not_supported`.

Đạt khi: cùng seed thì cùng `event_stream_hash` và cùng số đếm DB; tier quick (~1e5 event) chạy ≤ 10 phút; mọi AC-SAFE pass; clippy sạch; `cargo test --workspace` xanh.

## Thiết kế
- **Replay theo segment:** clone tạm bằng `git clone --no-checkout --no-hardlinks`. HEAD đứng yên ở commit B; edit của từng commit được ghi ra đĩa rồi gọi `capture_file_revision`. Byte lấy qua `git cat-file --batch --filters`. Khi số file dirty gần chạm cap checkpoint thì `git reset --mixed`.
- **Đồng hồ mô phỏng có seed:** edit cách nhau 5–120 s, session dài 1–3 giờ, nghỉ giữa session 1–16 giờ. Mọi API cw-core đều nhận `now_ms` tường minh, nên không cần sửa cw-core.
- **PRNG:** SplitMix64 tự viết, không thêm crate `rand`.
- **Nguồn event có nhãn:** `real_edit`, `synthetic_intermediate`, `cmd_noise`, `planted`, `pass_k`. Báo cáo ghi rõ tỉ lệ trộn.
- **Episode cài sẵn:** fail → sửa thử → revert về H0 → edit thật kế tiếp làm bản fix → pass. Có các biến thể `expected_miss_by_design` (gap > 15 phút, khác session, fingerprint khác, revert gần đúng).
- **Ground truth của cạnh:** REVERTED/FIXED_BY/MENTIONED lấy từ episode. EDITED_BEFORE có hai mức `strict` (đúng scope của lệnh) và `loose`.
- **Retrieval:** `query_hybrid_search_hits(FtsOnly)` + mở rộng qua `causal_links` bằng SQL chỉ-đọc (seam để thay bằng API sau này). Câu hỏi hai tầng: `unique` (kiểm tra sanity) và `generic` (thước đo xếp hạng).
- **Restore:** WAL TRUNCATE → fork data dir → clone mới ở B → `rollback_checkpoint(force, no safety)` → so BLAKE3 từng file. Trait `RestoreProbe` có 2 impl: `CheckpointRollback` và `PointInTime` (= NotSupported).
- **Cấu hình:** defaults cố định (`Config::load_from(None)` hoặc `CwConfig::default()`). Cấm `load_default` trong crate bench.
- **An toàn:** newtype `SafePath` cho mọi đường dẫn; temp tạo bằng `tempfile` kèm marker và nonce; xoá `GIT_*` khỏi môi trường; đặt `GIT_CEILING_DIRECTORIES`; git chạy với hooks rỗng, `fsmonitor=false`, `symlinks=false`, `protectNTFS=true`.

## Các bước
**Slice 1 — nhỏ nhất end-to-end: Rydex, ~1e4 event, storage + latency ingest**
1. `mức: quan trọng` — Crate + CLI `run` + lớp an toàn (`SafePath`, guard hai chiều, marker cleanup, xoá env, `.gitignore` thêm `eval/engine_bench/runs/`).
   files: `Cargo.toml`, `.gitignore`, `crates/cw-bench/{Cargo.toml,clippy.toml,src/main.rs,src/lib.rs,src/safety.rs,src/gitcmd.rs,src/rng.rs}`.
   verify: `cargo test -p cw-bench safety` có test cho từng AC-SAFE-01…11; `cargo clippy -p cw-bench --all-targets -- -D warnings` sạch.
2. `mức: thường` — Đọc corpus + replay real edit + `cmd_noise` tối thiểu.
   verify: `cargo test -p cw-bench --test smoke_fixture` (repo fixture 5 commit, có `.gitattributes`, path có dấu cách, symlink, gitlink, path `.GIT/x`) → số revision trong DB đúng kỳ vọng; các path nguy hiểm nằm trong `skipped`.
3. `mức: thường` — Đo storage + latency ingest, xuất `results.json` + `summary.md`.
   verify: chạy `--tier smoke` 2 lần → `event_stream_hash` và `db_row_counts` trùng nhau; mtime của graph.db thật trước = sau; `git -C D:/Projects/Rydex/Rydex status` và HEAD không đổi (AC-SAFE-05).

**Slice 2 — probe đọc + tạo checkpoint**
4. `mức: thường` — Probe theo decile: FTS, timeline, capsule và `record_file_revision_in_tx` trong transaction rollback; `create_checkpoint` ở cuối segment.
   verify: JSON có `latency.<op>.by_decile[0..9]`; số revision trước và sau probe bằng nhau.

**Slice 3 — episode cài sẵn + chất lượng**
5. `mức: thường` — Sinh episode + biến thể + `ground_truth.json` (chỉ nằm trong `runs/`).
   verify: unit test trên fixture → biến thể `expected_hit` tạo đúng cạnh REVERTED/FIXED_BY.
6. `mức: thường` — recall@1/5/10, MRR (unique/generic), precision/recall của cạnh.
   verify: smoke → `quality.unique.recall@10 ≥ 0.95`; đối chiếu tay 10 cạnh mẫu từ `--dump-edges 10`.

**Slice 4 — khôi phục**
7. `mức: quan trọng` — Fork + rollback (`force:true`) + so hash + phân loại + seam `PointInTime`. Đây là chỗ ghi đè/xoá file trong worktree, nên phải qua AC-SAFE-09.
   verify: fixture có file binary, file 3 MB, `.env`, `node_modules/` → mỗi file đúng loại; `exact_match_within_coverage = 1.0`; `point_in_time.status == "not_supported"`; test AC-SAFE-09 (root sai → dừng trước khi gọi).

**Slice 5 — ripgrep + tier quick ~1e5**
8. `mức: thường` — Clone ripgrep vào cache, `synthetic_intermediate`, đường daemon batch, tự tính hệ số scale.
   verify: `--tier quick --corpus rydex,ripgrep` ≤ 10 phút; `mix` có đủ tỉ lệ; ghi số real event của ripgrep vào ledger.

**Slice 6 — full ~1e6 + baseline**
9. `mức: thường` — Đa lượt (`pass_k`), `--max-minutes`, baseline quick (chỉ số tổng hợp), CV từ 3 lần chạy.
   verify: `git status` chỉ thấy file baseline; baseline không chứa chuỗi path Rydex (grep); `cargo test --workspace` + clippy xanh.

Sau slice 1: `kit:architect` kiểm khung (lưu trữ, ranh giới module, kiểu dữ liệu, tích hợp ngoài) trước khi sang slice 2.

## Rủi ro / đã cân nhắc & loại bỏ
- **Ground truth vòng tròn:** episode dựng khớp heuristic, nên chỉ đo "có lấy ra được dưới nhiễu và quy mô không". Giảm nhẹ bằng biến thể `expected_miss_by_design`, EDITED_BEFORE strict theo scope, và câu hỏi tầng generic. Báo cáo ghi rõ "planted".
- **History ripgrep không giống nhịp sửa của agent:** dùng để so trước/sau tối ưu, không coi là số tuyệt đối.
- **Đa lượt làm CAS dedup cao bất thường:** báo pass 1 riêng.
- **Nhiễu thời gian trên Windows/Defender:** ghi metadata máy; dùng CV của 3 lần chạy làm ngưỡng; ghi rõ cache OS đang ấm.
- **`dbstat` có thể không có trong SQLite bundled:** fallback `SUM(LENGTH())`.
- **CI build thêm `cw-bench`:** chấp nhận; release không đóng gói nó (staging liệt kê tên binary cụ thể).
- **Đã loại:** harness Python điều khiển CLI; đo gc/retention; semantic/Ollama; đưa kết quả lên README; đặt env `CW_DATA_DIR` (thay bằng đường dẫn tường minh + defaults cố định).

## Doubt review (vòng 1) đã sửa gì
- Tìm 10 vấn đề, giữ cả 10.
- Nặng nhất: (1) repo ChronoWeave đang là workspace được daemon theo dõi mà `runs/` chưa bị ignore; (2) biến `GIT_*` kế thừa làm `git reset` chạy vào repo thật; (3) guard đường dẫn yếu (hoa thường, 8.3, chỉ kiểm một chiều); (4) rollback `force` vào nhầm root.
- Sửa tiền đề sai: cw-core CÓ gọi `data_dir()` trong `Config::load_default`.
- Tất cả thành AC-SAFE-01…12.
- Vòng 2 sẽ chạy trên code thật của slice 1 bước 1, trước khi sang bước 2.

## Kết quả slice 1 (2026-12-07)
- Xong bước 1–3. Unit 25 + e2e 4 pass, clippy workspace sạch, `cargo test --workspace` xanh.
- Smoke thật trên Rydex: 5.052 event (hết history ở ~50% mục tiêu 1e4). Hai lần chạy seed 1 cho cùng `event_stream_hash` và cùng số dòng. DB thật không có dòng nào của bench; HEAD và status của Rydex không đổi.
- Doubt review vòng 2: không có đường xoá hoặc ghi đè. Đã sửa 6 phát hiện: guard bị vượt bởi prefix `\\?\`, thiếu Ctrl+C/Drop, kiểm sau khi tạo, nguồn có `.git` là file, ghi đè `--out` khi chạy song song, kiểm một đường dùng một nẻo với path tương đối. Chi tiết: `reviews/2026-12-07_review_engine-bench-slice1.md`.

## Việc phải làm đầu slice 2 (skeleton check)
1. **Cách chia decile:** đang theo `target_events` nên run dừng sớm để trống decile 6–9. Cần user chốt (xem ledger D5).
2. Tách `Store` (conn, cas, latency, stream, snapshots) và `WorkspaceReplay` (corpus, workspace, session, dirty, segments). Không tiêu thụ Driver nữa, để slice 3–4 còn chạy tiếp được.
3. Đưa các số đo của cả DB lên top-level trong results.json; phần riêng từng corpus thành mảng `corpora[]` (trước khi commit baseline).
4. Tách `Corpus::plan(index)` và `materialize()`, thêm `write_file` an toàn (cần cho episode và intermediate).
5. Ghi danh sách segment {base, end, checkpoint_id}. Tạo checkpoint lúc finish, và thêm điều kiện đóng segment theo số commit (run thật chỉ có 1 segment).
6. Tách nhãn latency `first_touch`/`repeat` (lần chạm đầu spawn git, p95 khoảng 30 ms), và đo riêng thời gian git.
7. **Throughput:** khoảng 37 event/s, nên quick 1e5 sẽ mất khoảng 45 phút so với budget 10 phút. Cần cache `CommitPlan` và nội dung giữa các pass, và assert một lần mỗi segment.
8. Slice 4: UPDATE `workspaces.root_path` trong DB fork, và fail nếu `checkpoint_truncate_with_retry` trả false.
9. Slice 5: `CachePath` cho cache ripgrep (guard hai chiều, không `remove_dir_all`), `mức: quan trọng`.
10. Fixture thêm path `.GIT/x` và assert `skipped.unsafe_path`. Ghi chú: commit gốc được checkout nguyên khối, chỉ dựa vào `core.protectNTFS`.
