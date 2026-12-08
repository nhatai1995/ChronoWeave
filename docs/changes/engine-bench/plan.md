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

## Slice 2 — thiết kế đã chọn (2026-12-08)
Làm mục 1–7 và 10 ở trên, cộng bước 4. Mục 8–9 để lại cho slice 4–5.
- **Một lần đọc history:** `git log --first-parent --diff-merges=first-parent --raw -z` → `Vec<CommitPlan>` lúc mở corpus. Từ đó có luôn ước lượng cho D5: `estimate = Σ(written+deleted) + 0,525 × số commit có ghi` (35% × trung bình 1,5 lệnh). `planned = min(target, max(estimate, 1))`, decile và mốc snapshot tính theo `planned`.
- **Mỗi commit còn 1 lần spawn git** (`restore`). `assert_scratch_git_dir` chạy lúc clone và mỗi lần đóng segment, thay vì mỗi commit.
- **Segment:** đóng khi dirty ≥ 1.500 hoặc đủ 100 commit. Khi đóng thì chạy `create_checkpoint` (kiểm AC-SAFE-09 trước), rồi `reset --mixed`. Lúc finish tạo checkpoint cho segment đang mở. Báo cáo ghi chỉ số commit (index), không ghi SHA.
- **Probe** chạy tại mỗi mốc decile, không dùng RNG (nên không làm lệch dòng event), mỗi loại 10 lần: `probe_fts` (3 từ khoá), `probe_timeline` (limit 50), `probe_capsule` (nonce cố định), `probe_record_tx` (transaction rồi rollback). Sau probe, nếu số `file_revisions` khác trước probe thì báo lỗi `Invariant`.
- **Latency:** `capture_file_revision/first_touch` (path chưa có revision, cw-core spawn git để lấy baseline) tách khỏi `/repeat`. Thêm `git_apply_commit` và `create_checkpoint`.
- **results.json schema 2:** số đo toàn DB ở top-level, phần riêng từng corpus nằm trong `corpora[]`.

Rủi ro / đã cân nhắc & loại bỏ:
- Ước lượng lệch thì decile cuối hơi dư hoặc thiếu. Chấp nhận, và báo cả `estimated_events` lẫn `planned_events`. Đã loại cách chạy khô (dry-run) RNG để đếm chính xác, vì tốn gấp đôi.
- Path chứa byte `\x01` có thể làm vỡ parser `git log`. Vì vậy parse tuần tự theo token NUL (header → meta → path) chứ không split theo `\x01`.
- Bỏ assert mỗi commit nên an toàn chỉ còn dựa vào env `GIT_*` đã xoá (bước này đặt một lần cho cả process), cộng assert ở các điểm mutate lớn (checkout gốc, reset, checkpoint).
- Probe có thể ghi DB (capsule hoặc timeline có side effect): đã kiểm, compiler.rs và query_timeline không có INSERT/UPDATE. Thêm invariant đếm row và test determinism khi có probe.
- Checkpoint thêm dòng vào DB nên `db_row_counts` đổi so với baseline slice 1. Đây là thay đổi chủ ý (schema 2).

## Kết quả slice 2 (2026-12-08)
- Xong mục 1–7, 10 và bước 4. Unit 37, e2e 8 pass; clippy workspace sạch.
- Smoke thật trên Rydex (seed 1, 2 lần): 5.052 event, ước lượng D5 là 5.046 (lệch 0,1%). Cả hai lần cho cùng `event_stream_hash`, cùng `db_row_counts` và cùng 6 segment (6 checkpoint, không lần nào chạm cap). Probe không để lại revision nào. HEAD, index và status của Rydex không đổi.
- Probe theo decile (p95): FTS tăng từ 2,3 ms lên 11,6 ms khi DB lớn dần (khoảng 5 lần), timeline 3 → 5 ms, capsule 50–110 ms (nhiễu lớn), `record_tx` khoảng 0,3 ms.
- **Throughput chưa đạt.** Mỗi lần chạy mất 152–162 s, khoảng 32 event/s, trong khi slice 1 là 141 s. Số lần spawn git của bench giảm từ 3 xuống 1 mỗi commit, nhưng phần tốn nhất nằm ở chỗ khác:
  - `first_touch`: cw-core spawn git để đọc baseline HEAD, p50 31 ms × 1.363 lần ≈ 43 s.
  - `git restore`: p50 34 ms × 548 ≈ 19 s.
  - `repeat`: p50 5 ms × 3.397 ≈ 18 s.
  - Probe cộng checkpoint thêm khoảng 10 s.
  - Phần còn lại là nhiễu máy (hai lần chạy cùng seed lệch nhau 10 s).
- Đòn bẩy còn lại: đường daemon batch (`capture_file_revisions_batch`: 1 `ls-tree` + `cat-file --batch` cho cả lô, slice 5) và cache nội dung để pass ≥ 2 không cần `git restore` (slice 6). Budget 10 phút cho quick sẽ đánh giá lại ở slice 5.
- Trước khi slice 3 nối `write_file` vào luồng chạy: `is_safe_corpus_path` phải từ chối thêm tên thiết bị Windows (`CON`, `NUL`, `COM1`…). Gợi ý này đến từ security review slice 2.

## Slice 3 — thiết kế đề xuất (2026-12-08)
Làm bước 5–6. Module mới: `episode.rs` (sinh episode + ground truth, thuần, không I/O), `quality.rs` (chấm điểm, chỉ đọc DB). `replay.rs` chỉ thêm 1 hook gọi episode giữa hai commit (file đã 446 dòng, không nhồi thêm).

**Cơ chế cw-core đã đọc (quyết định cách dựng GT):**
- `REVERTED`: revision mới có hash = `new`/`prev` của revision cũ **cùng path, cùng session** → mọi revision ở giữa bị đánh dấu.
- `FIXED_BY`: lệnh pass có fingerprint = (hoặc prefix `LIKE "<fp> %"`) lệnh fail gần nhất → cạnh cmd→cmd, và **mọi** revision chen giữa (mọi path, chưa bị revert) → cmd fail.
- `EDITED_BEFORE`: revision từ lần ok gần nhất cùng fingerprint (tối thiểu cửa sổ 15 phút) tới lúc lệnh chạy, mọi path.
- `MENTIONED_IN_OUTPUT`: path trong output khớp với 400 revision gần nhất.

**Episode (một chuỗi, cùng session, timestamp từ đồng hồ mô phỏng):**
1. Ghi H0 vào file planted → capture.
2. Lệnh fail `"<runner test scope> ep<id>"`, output nhắc path planted + token lỗi.
3. Sửa thử H1 → capture. 4. Revert về H0 → capture (kỳ vọng REVERTED H1→revert).
5. Sửa thật H2 → capture. 6. Cùng lệnh, pass (kỳ vọng FIXED_BY cmd→cmd và H2→cmd fail).
- Giữa các bước chen 0–K event thật (seed) để đo độ loãng; vì vậy noise có thể xen vào — đó chính là thứ cần đo.
- File planted: `<thư mục top-level của path thật vừa chạm>/__cwb_ep<id>.<ext theo runner>`, **untracked**, không chạm file tracked → `restore`/`reset --mixed` và dòng event thật không bị ảnh hưởng. Ghi qua `Corpus::write_file` (đã chặn tên thiết bị).
- Lịch: số episode cố định `clamp(planned_events / 150, 20, 2000)`, rải đều theo chỉ số commit ước lượng → smoke ≈ 33 episode (đủ để recall@10 có nghĩa, không phụ thuộc may rủi 2%).
- RNG riêng `SplitMix64(seed ^ EPISODE_SALT)` cho nội dung/biến thể; đồng hồ vẫn dùng chung (planted event tiêu thời gian thật).

**Biến thể (tỉ lệ theo seed):** `expected_hit` 60%; `expected_miss_by_design` 40% chia đều:
`cross_session` (revert sau khi mở session mới → không REVERTED), `near_revert` (H0 lệch 1 dấu cách → không REVERTED), `fingerprint_drift` (lệnh pass thêm `--release` → không FIXED_BY), `long_gap` (lệnh fail > 15 phút sau edit và có ok cùng fp trước đó → không EDITED_BEFORE).
Biến thể miss mà engine vẫn tạo cạnh → báo `unexpected_hit`, không tính là đúng.

**Ground truth** (`runs/<x>/ground_truth.json`, gitignored): id của rev/cmd ghi lúc insert (id tất định theo seed). Mỗi episode: variant, cạnh kỳ vọng, query unique/generic.
- Cạnh lý tưởng: REVERTED {H1→revert}; FIXED_BY {fail→pass, H2→fail}; EDITED_BEFORE strict {H0 rev→fail}, loose = mọi rev planted của episode.
- Cạnh thừa do engine được **phân loại**, không chỉ đếm: `revert_rev` (rev revert bị gắn FIXED_BY), `interleaved_real`, `noise_cross_resolve` (noise pass "giải" lệnh planted qua prefix LIKE), `other`.

**Chất lượng (bước 6):**
- Retrieval: `query_hybrid_search_hits(FtsOnly, All, limit 10)` (đúng API mà MCP `search_causal_memory` gọi). Unique = token lỗi riêng của episode; generic = câu lỗi chung của runner + stem file planted. Relevant = cmd fail của episode. Báo recall@1/5/10, MRR theo tầng, theo decile chèn (episode cũ vs mới).
- "Trả lời được 'cái gì đã sửa X'": từ cmd fail theo FIXED_BY → H2 có nằm trong tập rev không, và kích thước tập (độ loãng).
- Precision/recall từng loại cạnh trên `expected_hit`; tỉ lệ `correctly_missed` trên miss-by-design.
- `--dump-edges N`: in N cạnh mẫu (có seed) kèm loại để đối chiếu tay. Không in nội dung file.
- results.json: thêm `quality` (schema 3), `mix.planted`.

**Verify:**
- Unit (`episode.rs`): cùng seed → cùng lịch/biến thể; nội dung H0≠H1≠H2, `near_revert` khác H0 đúng 1 byte.
- Integration trên fixture (DB tạm, không replay git): mỗi biến thể tạo đúng/thiếu đúng cạnh kỳ vọng; một case noise pass cùng prefix → phân loại `noise_cross_resolve`.
- Smoke Rydex 2 lần: hash + `quality` trùng nhau; `quality.unique.recall@10 ≥ 0.95`; đối chiếu tay 10 cạnh từ `--dump-edges 10`; Rydex status/HEAD không đổi.
- `cargo test -p cw-bench`, clippy workspace, AC trace.

Rủi ro / đã cân nhắc & loại bỏ:
- **Ground truth vòng tròn** (đã nêu ở trên): biến thể miss + phân loại cạnh thừa + tầng generic; báo cáo ghi "planted". Số này đo khả năng lấy ra dưới nhiễu/quy mô, không đo chất lượng thực tế với agent.
- **File untracked có thể bị cw-core bỏ qua** (ignore rules / denylist) → episode âm thầm rỗng. Chặn: sau mỗi capture planted kiểm `recorded.is_some()`, nếu không → lỗi `Invariant` (fail to, không tính sai).
- **Slice 4 restore** so worktree với git: file planted untracked sẽ là "thừa". Ghi chú để slice 4 loại thư mục `__cwb_ep*`.
- **id tất định**: đúng khi chỉ một writer và không có probe ghi; slice 2 đã có invariant probe không ghi.
- **`event_stream_hash` đổi so với slice 2**: chủ ý, ghi vào kết quả.
- **Generic query có thể quá dễ/khó** tùy dữ liệu Rydex: chấp nhận ở slice 3, báo kèm số hit trung bình của query để biết độ khó.
- Đã loại: dùng file tracked thật làm file planted (đụng `restore`, làm lệch dòng thật); dùng "edit thật kế tiếp" làm bản fix (không tất định về thời điểm, khó GT); tỉ lệ ngẫu nhiên 2%/commit (quá ít episode ở smoke); đo semantic search (Q đã chốt: không Ollama).
- **Bug sẵn có, ngoài scope:** `query_linked_files` (`crates/cw-mcp/src/db_ops.rs`) `LIMIT 6` không `ORDER BY` (giống LESSONS 2026-12-07). Ghi thành issue riêng, không sửa trong slice này.

### Slice 3 — điều chỉnh khi code (2026-12-08)
- Episode chạy thành 2 burst: A (H0 → fail → H1 → revert) liền một session, dùng `advance` thay cho `tick`. Như vậy `expected_hit` không bị session break làm miss oan. B (H2 → pass) chạy sau 0–2 commit thật.
- Path không được cw-core ghi lại ở H0 → bỏ episode đó và đếm vào `skipped_unrecorded`, không dừng cả run. Path đã ghi ở H0 mà bước sau không ghi được → lỗi `Invariant`.
- Số episode được chặn thêm bởi `commits_có_ghi / 3` (một episode chiếm tối đa 3 commit).
- Không thêm flag `--dump-edges`. Muốn đối chiếu tay thì dùng `ground_truth.json` + `--keep-temp` + SQL. Bớt được một bề mặt CLI.
- FTS của cw-core không có BM25: cả keyword thành một cụm trigram, xếp theo thời gian mới nhất. Vì vậy query generic = cụm lỗi chung của runner, và báo thêm `generic_by_age` (5 nhóm, cũ → mới).
- `FIXED_BY` tách thành `FIXED_BY_rev` và `FIXED_BY_cmd`. Thêm `fail_resolved_by_other` (noise/planted) để đếm số lần lỗi planted bị một lệnh có fingerprint là prefix "giải" trước.

## Kết quả slice 3 (2026-12-08)
- Xong bước 5–6. Unit 43, integration 2 + 1 + 7 pass; clippy workspace sạch. Review: `reviews/2026-12-08_review_engine-bench-slice3.md` (2 Important đã sửa).
- Smoke Rydex (seed 1, chạy 2 lần) cho kết quả trùng nhau: `event_stream_hash`, `db_row_counts` và `quality` đều giống. 5.249 event, ước lượng D5 là 5.244. 33/33 episode hoàn tất, 0 bị bỏ qua. Mỗi run khoảng 114 s.
- **Retrieval:** unique R@10 = 1,00, đạt ngưỡng ≥ 0,95. Generic R@10 = 0,27 và MRR = 0,08. Theo tuổi: 3 nhóm cũ nhất đều 0, nhóm 4 là 0,43, nhóm mới nhất 1,00. FTS xếp theo thời gian mới nhất nên chỉ khoảng 10 lỗi gần nhất là còn tìm thấy bằng câu lỗi chung. Ở quy mô 1 năm, đây là điểm yếu số 1.
- **Cạnh:**
  - REVERTED: recall 1,00, chính xác tuyệt đối.
  - FIXED_BY: recall 0,90. 3/30 bị lệnh noise có fingerprint là prefix "giải" trước. Precision của `FIXED_BY_rev` là 0,28: mỗi lần sửa kéo theo trung bình ~5 rev thừa, gồm 144 rev thật chen giữa và 27 rev revert.
  - EDITED_BEFORE: recall 1,00 nhưng precision 0,10, tức trung bình ~10 rev cho mỗi lệnh fail.
  - Không có biến thể miss-by-design nào bị engine tạo cạnh ngoài dự kiến (`unexpected_hit` = 0).
- **Đối chiếu tay 10 cạnh:** thay bằng `tests/episode_edges.rs`. Test này chạy 40 episode qua cw-core thật, kiểm từng cạnh theo từng biến thể, và có thêm một case noise "giải" nhầm lỗi planted.
- **Đề xuất cho cw-core (ngoài bench, cần quyết định riêng):**
  1. FTS có xếp theo độ liên quan (bm25) hoặc trộn với recency.
  2. FIXED_BY chỉ giữ rev cùng path với path được nhắc trong lỗi, hoặc hạ confidence cho rev khác path.
  3. Siết match prefix fingerprint.
  4. `query_linked_files` thêm `ORDER BY`.

## Bench-fix: sửa thước đo trước khi sửa cw-core (2026-12-08)
- Lý do: câu lỗi chung là cùng một chuỗi trong mọi lỗi, nên R@10 bị chặn ở 10/N với mọi cách xếp hạng. Đổi sang bm25 sẽ không hiện ra trên số đo. Ledger Q6, Q7.
- Hai probe mới:
  - "phrase + tên file có đuôi" (`generic_file`): đo việc tách từ khóa.
  - "phrase + scope dir" (`generic_scope`, kèm chia theo tuổi): đo xếp hạng giữa nhiều ứng viên.
- `fixed_by_excl_noise` là FIXED_BY recall sau khi bỏ các episode bị lệnh noise giải trước. Noise pass ngẫu nhiên, không theo nội dung file, nên các ca này một phần là artifact. Recall thô vẫn nằm trong `edges`.
- JSON report lên schema 4, chỉ thêm field.
- **Kết quả smoke Rydex (seed 1, runner Npm):**
  - `event_stream_hash` 205758e2…, `db_row_counts` và mọi chỉ số cũ trùng run chốt slice 3 (s3-e/s3-f).
  - Hai run bench-fix-b và bench-fix-c trùng nhau.
  - Baseline: `generic_file` và `generic_scope` có R@10 = 0,00 trên 33/33 episode ở mọi nhóm tuổi. Nguyên nhân: cw-core khớp cả query như một cụm liền nhau.
  - FIXED_BY đã loại noise: cmd và rev đều expected 27, excluded 3, recall 1,00, so với recall thô 0,90. Kết luận: cả 3 miss đều do noise giải trước.
- Test `episode_edges` pin baseline 0 của 2 probe. Bản sửa FTS phải cập nhật test này kèm số mới.

## Cạnh: net diff, chia bậc confidence, ORDER BY lúc đọc (2026-12-08)
- Quyết định: ledger Q9–Q12. Commit `fae4123`, `c777123`, `8d9a578`, `5ba14e7`, `329fde3`.
- **Bench đo trước** (schema 5, chỉ thêm field): `top_tier_hit` và `top_tier_precision` theo từng relation. Chỉ số này tính precision khi người đọc chỉ nhìn nhóm link có confidence cao nhất. Lý do thêm: `mean_precision` = 1/|tập link| không xét confidence. Đã loại hit@1 theo (confidence, id), vì ở baseline nó đã bằng 1,0 (H2 luôn là rev cuối).
- **Net diff (giữ hậu tố)** cho nguồn FIXED_BY_rev: xét theo từng path, bỏ mọi rev tính đến lần cuối file quay về nội dung lúc bắt đầu cửa sổ. Hash NULL không bao giờ được coi là bằng nhau. Luật so đầu/cuối path (bản đề xuất đầu tiên) không loại được revert, vì path planted đi H0 → H1 → H0 → H2. Fail → sửa → revert → pass thì giữ `resolved`, không gắn cạnh rev (Q9). Chỉ áp cho FIXED_BY (Q10).
- **Tier** 1,0 / 0,6 / 0,3 (Q11): path có trong output lỗi / cùng session / còn lại. Áp cho EDITED_BEFORE và FIXED_BY_rev; không lọc gì, recall giữ nguyên. Path lấy bằng cách trích lại từ `extracted_errors` + `output_excerpt` đã lưu, không lấy từ link MENTIONED. Nhờ vậy, lỗi nhắc một file mà lúc fail chưa từng có rev vẫn được xếp bậc đúng.
- **Lúc đọc:** `cw_core::query::linked_files_for_cmd` thay hai truy vấn song sinh ở MCP (limit 6) và capsule (limit 5). Xếp theo MAX(confidence) giảm dần, rồi theo rev mới nhất. DB cũ chỉ được lợi phần thứ tự này (Q12).
- **Smoke Rydex seed 1, runner Npm.** Mọi run đều có hash `205758e2…`, recall không đổi: FIXED_BY 0,90 thô, 1,00 khi loại noise; EDITED_BEFORE 1,00.

  | Run | FIXED_BY_rev mean prec | FIXED_BY_rev top-tier prec | EDITED_BEFORE top-tier prec | revert_rev extras | causal_links |
  |---|---|---|---|---|---|
  | edge-base-a (trước) | 0,28 | 0,28 | 0,10 | 27 | 5586 |
  | edge-netdiff-a | 0,50 | 0,50 | 0,10 | 3 | 5555 |
  | edge-tier-a | 0,50 | 0,93 | 1,00 | 3 | 5555 |

  - 3 `revert_rev` còn lại đều là biến thể `near_revert` (lệch H0 một byte). Đây là thay đổi thật nên được giữ, đúng luật.
  - `causal_links` giảm 31: 27 cạnh ở episode planted, 4 ở các cửa sổ có rev thật cũng quay về baseline.
- **Giới hạn:** output lỗi planted luôn nhắc path planted, nên tier 1,0 chắc chắn thắng trên bench. Vì vậy cần test cw-core cho ca sửa ở file khác (`tests/edge_quality.rs`). Bộ trích path chỉ nhận dạng `path:line`. Dòng `FAIL src/x.test.js` không có số dòng thì không được tính là "nhắc".

## Trích path từ dòng FAIL/FAILED (2026-12-08)
- Bỏ bước 4 (siết prefix fingerprint): 3 ca noise có đuôi là filter test `epN`, luật "filter thì cho, flag thì chặn" vẫn cho giải, và giải như vậy là đúng ngữ nghĩa. Bench không đo được.
- Thay vào: `extract_mentioned_paths` nhận dạng `FAIL <file>` (jest/vitest) và `FAILED <file>::<test>` (pytest) khi không có số dòng, để tier 1,0 đúng với output thật. Test ở `tests/edge_quality.rs`. Smoke `fail-path-a` trùng `edge-tier-a` (đúng dự kiến). Review `reviews/2026-12-08_review_fail-path.md`.

## Q9 đổi: sửa rồi revert hết → resolved_flaky (2026-12-08)
- cw-core: lệnh pass mà `net_effective_revs` rỗng (không sửa gì, hoặc sửa rồi trả về y nguyên) thì đánh lỗi trước là `resolved_flaky`, không gắn cạnh `FIXED_BY` nào. Hash không rõ vẫn tính là sửa thật.
- Bench: lỗi planted bị noise pass đánh flaky (không có cạnh) nay vẫn được đếm vào `fail_resolved_by_other.noise`; trước đó scorer chỉ nhận ra "bị cướp" qua cạnh `FIXED_BY`.
- Smoke `q9-flaky-a` trùng `fail-path-a` (hash, số dòng DB, quality): không cửa sổ nào rơi vào ca này. Review `reviews/2026-12-08_review_q9-flaky.md`.
