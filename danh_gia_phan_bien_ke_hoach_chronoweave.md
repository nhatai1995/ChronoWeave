# Đánh giá & Phản biện Kế hoạch ChronoWeave (V1.1 → V1.2)

> Tài liệu gốc: [k_ho_ch_tri_n_khai_chronoweave_mcp_server.md](k_ho_ch_tri_n_khai_chronoweave_mcp_server.md)

---

# Phần 1: Prompt đã viết lại

Prompt gốc thiếu bốn thứ: bối cảnh (dự án làm một mình hay có team, mốc thời gian), phạm vi đánh giá, tiêu chí xếp mức nghiêm trọng, và định dạng kết quả. Bản viết lại dùng để làm phần đánh giá bên dưới:

```text
Vai trò: Staff engineer, có kinh nghiệm về systems programming bằng Rust, Windows internals,
developer tooling và hệ sinh thái MCP/AI agent.

Bối cảnh: Đính kèm kế hoạch ChronoWeave V1.1. Tôi phát triển một mình, theo kiểu vibe coding
với AI agent, ưu tiên Windows. Tài liệu chưa có dòng code nào.

Nhiệm vụ: Phản biện kế hoạch trên 6 mặt:
 1. Giả thuyết giá trị: vấn đề có thật không, đối thủ/thay thế rẻ hơn là gì, kiểm chứng sớm thế nào.
 2. Kiến trúc: có cách nào đơn giản hơn mà vẫn đạt mục tiêu không.
 3. Đúng đắn kỹ thuật: bẫy Windows/PowerShell/SQLite/notify/IPC, ghi rõ chỗ nào chưa chắc, cần spike để xác minh.
 4. Bảo mật & quyền riêng tư.
 5. Kiểm thử & đánh giá (eval).
 6. Lộ trình: có khả thi với một người làm không.

Định dạng:
- Xếp theo mức P0 (có thể làm sai cả thiết kế) / P1 (phải sửa trước khi code phần đó) / P2 (nên bổ sung).
- Mỗi điểm: vấn đề → tình huống hỏng cụ thể → đề xuất sửa → trỏ tới mục trong tài liệu.
- Nêu điểm mạnh nên giữ, nhưng ngắn.
- Kết thúc bằng: lộ trình đề xuất, rủi ro của chính các đề xuất, và những câu hỏi tôi phải tự quyết.
Không viết lại toàn bộ tài liệu. Không khen chung chung.
```

---

# Phần 2: Đánh giá

## Kết luận tổng quan

Kế hoạch kỹ lưỡng ở tầng chi tiết: có ADR, có SLO, đã tính tới redaction và path traversal. Nhưng có một lỗ hổng ở tầng chiến lược. **Kiến trúc được thiết kế để bắt hoạt động của người gõ lệnh trong PowerShell, trong khi phần lớn lệnh và edit trong vibe coding lại do AI agent tự chạy.** Ngoài ra, giả thuyết giá trị phải tới tuần 5 mới được kiểm chứng, sau khi đã xây xong toàn bộ phần khó nhất.

**Điểm mạnh nên giữ nguyên:**
- Tách CAS lossless khỏi vùng dữ liệu đã redact.
- Không dùng ConPTY.
- `rusqlite` bundled.
- Kỷ luật không ghi gì ra stdout trong MCP server.
- Redact thêm một lần ở egress.
- Tool phẳng, ít tham số.
- Snapshot test bằng `insta`.

---

## P0: Những điểm có thể làm sai cả thiết kế

### P0-1. Nguồn lệnh chính bị bỏ sót: lệnh do agent chạy
Xem [§1.3](k_ho_ch_tri_n_khai_chronoweave_mcp_server.md#L31).
- **Tình huống hỏng:** Claude Code trên Windows chạy lệnh qua Git Bash hoặc một PowerShell không tương tác (`-NonInteractive`). Hàm `prompt` không bao giờ được gọi, nên hook bắt được **0%** lệnh của agent. Terminal agent của Cursor cũng tương tự.
- **Đề xuất:** Thêm một nấc 0 làm nguồn chính: hook vòng đời của agent.
  - Claude Code có `PostToolUse` cho Bash/Edit/Write. Hook nhận trực tiếp `command`, output, exit code, `tool_input` (có cả `old_string`/`new_string`), `session_id` và `transcript_path`.
  - Cursor đã có hook (`beforeShellExecution`, `afterFileEdit`, `stop`). Câu "rule mẫu cho Cursor" ở [§1.5](k_ho_ch_tri_n_khai_chronoweave_mcp_server.md#L49) đã lỗi thời, cần kiểm tra lại theo phiên bản Cursor hiện tại.
  - Dữ liệu từ hook agent giàu hơn hẳn PowerShell hook. Nó còn giải quyết luôn bài toán "agent nào sửa file nào" khi nhiều agent chạy song song.

### P0-2. Chỉ bắt stderr thì mất phần lớn lỗi test
Xem [§1.3](k_ho_ch_tri_n_khai_chronoweave_mcp_server.md#L36) và cột `stderr_excerpt`.
- **Tình huống hỏng:** Chi tiết test fail của `cargo test` và toàn bộ output của `pytest` đều in ra **stdout**. Với cách hiện tại, capsule sẽ chỉ thấy "lệnh fail" mà không biết fail ở đâu.
- **Đề xuất:**
  - Bắt cả stdout và stderr, theo thứ tự xen kẽ nếu làm được.
  - Ring buffer phải giữ **cả đầu lẫn đuôi** (ví dụ 16 KB mỗi phần). Lỗi đầu tiên của rustc/tsc nằm ở đầu output, còn đuôi chỉ là "could not compile".
  - Thêm bộ **Error Extractor xác định theo từng công cụ**, dựa trên các mẫu như `error[E…]` + `-->`, `file(l,c): error TS`, `FAILED`, frame cuối của Traceback. Đây là phần giá trị cao nhất trên mỗi token của capsule.

### P0-3. Thay đổi file do chính lệnh sinh ra bị gán nhầm thành "edit trước đó"
Xem [§2 quy tắc 3](k_ho_ch_tri_n_khai_chronoweave_mcp_server.md#L105) và [§3.2](k_ho_ch_tri_n_khai_chronoweave_mcp_server.md#L218).
- **Tình huống hỏng:** `cargo fmt`, `prettier --write`, codegen hay `npm install` (sửa lockfile) ghi file trong lúc lệnh đang chạy. Nấc 1 chỉ báo **sau** khi lệnh xong và PowerShell không có preexec thật. Vì vậy các thay đổi này thành `EDITED_BEFORE` của lệnh kế tiếp, tức là quan hệ nhân quả sai.
- **Đề xuất:**
  - Mỗi lệnh cần cả `started_at` và `ended_at`.
  - Thay đổi file nằm trong khoảng đó gán quan hệ `PRODUCED_BY` (cmd).
  - Có thể giả lập preexec trong PowerShell bằng `PSReadLine` key handler cho Enter, hoặc `AddToHistoryHandler`.

### P0-4. "Negative Memory", giá trị cốt lõi số 1, chưa có thuật toán
Xem [dòng 7](k_ho_ch_tri_n_khai_chronoweave_mcp_server.md#L7).
- Tài liệu hứa nhận diện chuỗi "sửa A → lỗi → hoàn tác → sửa B" nhưng không mô tả cách phát hiện việc "hoàn tác".
- **Đề xuất (xác định, 0 token):** Coi là revert khi `new_blob_hash` của một file trùng với một hash cũ hơn của chính file đó trong phiên. Khi đó gán `REVERTED` cho đoạn ở giữa và gói thành mục "Đã thử và bỏ" trong capsule. Đây là thứ `git diff` thực sự không làm được, nên nó xứng đáng có một phần riêng trong waterfall.

### P0-5. Giá trị chỉ được kiểm chứng ở tuần 5
Xem [§7.2 mục 5](k_ho_ch_tri_n_khai_chronoweave_mcp_server.md#L319).
- Nếu eval cho thấy capsule không giúp agent tốt hơn so với "git diff + một ghi chú handoff tay", thì 5 tuần làm daemon, watcher, CAS và GC là công cốc.
- **Đề xuất:** Chạy một bản eval rút gọn ngay tuần 1, dùng capsule ghép bán thủ công cho 5 tác vụ. Bổ sung baseline **(D) CLAUDE.md + handoff viết tay**, vì đây là đối thủ rẻ nhất và mạnh nhất. Mỗi tác vụ chạy ≥3 lần do LLM không tất định. Đo các chỉ số: tỉ lệ thành công, số lượt tool call để định vị lỗi, tổng token.

---

## P1: Lỗi kỹ thuật cụ thể (phải sửa trước khi code phần tương ứng)

### Watcher, baseline và Git

| Vấn đề | Tình huống hỏng | Đề xuất |
|---|---|---|
| `git show HEAD:path` làm baseline ([L110](k_ho_ch_tri_n_khai_chronoweave_mcp_server.md#L110)) | Với `core.autocrlf=true` (mặc định khi cài Git for Windows), blob trong repo dùng LF còn working tree dùng CRLF, nên diff báo **mọi dòng** đều thay đổi. | Dùng `git cat-file --filters HEAD:path`, hoặc chuẩn hóa EOL trước khi diff. |
| Baseline sai khi file đã bẩn sẵn | Các sửa đổi có từ trước `cw init`, hoặc trong lúc daemon tắt/`pause`, bị gán cho lần edit đầu tiên. | Thêm **reconciliation khi khởi động/resume**: so sánh manifest (mtime, size, hash) với lần cuối, sinh sự kiện `offline_change`. |
| Watch `NonRecursive` từng thư mục ([L103](k_ho_ch_tri_n_khai_chronoweave_mcp_server.md#L103)) | Đây là bài học từ inotify trên Linux. Trên Windows, `ReadDirectoryChangesW` đệ quy native chỉ cần 1 handle. Watch từng thư mục thì tốn hàng nghìn handle và có thể cản xóa/đổi tên thư mục. | Trên Windows: 1 watch đệ quy ở gốc, lọc sự kiện ở user-space bằng `ignore`. |
| Không xử lý tràn buffer | Một cơn bão sự kiện làm tràn buffer, notify phát cờ `Rescan`, và các thay đổi bị mất âm thầm. | Khi gặp `Rescan`, chạy reconciliation như ở dòng trên. |
| Force-Flush ([L107](k_ho_ch_tri_n_khai_chronoweave_mcp_server.md#L107)) | Theo hiểu biết hiện tại, `notify-debouncer-full` không có API flush công khai. **Cần xác minh trong spike.** | Rất có thể phải tự viết một lớp debounce mỏng trên `notify` raw. |
| Ngưỡng "> 20 file / 1 giây" là `bulk_change` | Formatter hay codegen bị xếp nhầm thành bulk change, còn `git checkout -- file` (một revert rất đáng nhớ) thì bị bỏ qua. | Phân loại theo **cửa sổ lệnh** (P0-3) và theo thay đổi ref (`HEAD`, `ORIG_HEAD`, `rebase-merge/`). Hỗ trợ `git worktree`, vì `.git` có thể là file. |
| Chuẩn hóa đường dẫn ([L104](k_ho_ch_tri_n_khai_chronoweave_mcp_server.md#L104)) | `std::fs::canonicalize` trả về dạng `\\?\C:\…`, không khớp với đường dẫn trong output. NTFS không phân biệt hoa thường trên **cả** đường dẫn, không chỉ ký tự ổ đĩa. | Dùng crate `dunce` và case-fold toàn bộ đường dẫn. Matcher đường dẫn trong output khớp theo hậu tố với tập `rel_path` đã biết, chấp nhận cả `/` và `\`. |

### PowerShell hook và `cw run`
- **Hook có thể không chạy:** `ExecutionPolicy` mặc định trên Windows client là `Restricted`, nên profile không được nạp. `cw setup` và `cw doctor` phải kiểm tra điều này.
- **Hai đường dẫn profile:** PS 5.1 và PS 7 có `$PROFILE` khác nhau, và thư mục Documents thường bị OneDrive chuyển hướng.
- **Xung đột hàm `prompt`:** oh-my-posh, starship và shell integration của VS Code đều ghi đè `prompt`. Hook phải **nối chuỗi** vào prompt sẵn có, không thay thế nó.
- **Exit code sai:** `$LASTEXITCODE` giữ nguyên giá trị cũ khi lệnh cuối là cmdlet. Nên lấy lệnh từ `Get-History -Count 1`, kết hợp `$?`.
- **Ngân sách 10 ms p99:** chỉ đạt được nếu ghi bằng .NET `NamedPipeClientStream` ngay trong tiến trình PowerShell. Spawn bất kỳ `.exe` nào trên Windows (cộng thêm Defender quét) đã tốn 20–50 ms.
- **`cw run` biến stdout thành pipe:** công cụ con mất màu và progress bar, một số còn đổi hành vi. Cần tee real-time ra console, đặt `CARGO_TERM_COLOR=always` / `FORCE_COLOR`, rồi lọc ANSI khi lưu. Ctrl+C phải chuyển cho tiến trình con, còn tiến trình cha chờ và trả lại đúng exit code.
- **`--wrap-build` bọc cả `npm`:** sẽ làm hỏng `npm init` / `npm login`, còn `cargo run` một ứng dụng TUI cũng vỡ. Chỉ nên bọc **subcommand** cụ thể: `cargo build|test|check|clippy`, `npm test`, `npm run build`, v.v. Lưu ý thêm quirk truyền tham số native của PS 5.1.

### SQLite và schema ([§3.1](k_ho_ch_tri_n_khai_chronoweave_mcp_server.md#L123))
- **Thiếu cột:** `started_at`, `ended_at`, `source` (`pwsh` | `cw-run` | `claude-code` | `cursor`), `agent_session_id`, `command_fingerprint` (để FIXED_BY biết "cùng một lệnh"), và một `seq` đơn điệu để sắp thứ tự sự kiện từ nhiều nguồn.
- **Thiếu index:** `(workspace_id, created_at)` và `(workspace_id, rel_path)`.
- **Mâu thuẫn trong tài liệu:** GC nói "event còn hiệu lực" nhưng schema không có bảng `events`.
- **Đơn vị thời gian chưa ghi rõ:** nên chốt là epoch ms UTC.
- **`causal_links` đa hình, không có FK:** `forget` và GC sẽ để lại link mồ côi. Cần dọn dẹp tường minh.
- **FTS5 `unicode61` tìm theo chuỗi con kém:** gõ `Capsule` không tìm ra `WorkCapsule`. Dùng tokenizer `trigram` cho code và đường dẫn.
- **Keyword chưa được escape:** người dùng hoặc agent gõ `"`, `*`, `-`, `AND` sẽ gây lỗi cú pháp FTS. Phải quote toàn bộ keyword.
- **`cw forget` chưa thật sự xóa:** dữ liệu vẫn còn trong page rỗng và trong file WAL. Cần `PRAGMA secure_delete=ON`, rồi `wal_checkpoint(TRUNCATE)`, và đồng bộ xóa FTS và CAS.
- **rusqlite là sync trong tokio:** dùng một **writer thread duy nhất kiểu actor**, nhận lệnh qua channel.

### Daemon, IPC và nâng cấp
- **Named pipe đọc được bởi user khác:** DACL mặc định cho phép Everyone đọc. Phải đặt security descriptor chỉ cho SID hiện tại. Cần kiểm tra `interprocess` 2.x có hỗ trợ không.
- **Singleton dựa vào PID lockfile thì mong manh:** PID bị tái sử dụng, và nhiều client có thể spawn cùng lúc. Dùng chính việc bind pipe (first instance) làm khóa.
- **Không nâng cấp được khi đang chạy:** `cargo install` báo "Access is denied" vì Windows khóa file `.exe` đang chạy (cả daemon lẫn các MCP shim do client mở). Cần `cw daemon stop` hoặc mẹo rename-rồi-thay-thế. Các shim phải tự kết nối lại khi daemon bị thay.
- **Quota xóa LRU mâu thuẫn với mark-and-sweep:** xóa revision vẫn còn được tham chiếu tạo ra blob treo. Diff phải xử lý được khi thiếu blob.

### MCP, client hook và capsule
- **Sai hook:** `PreCompact` không đưa output vào context sau khi compact. Hook đúng là `SessionStart` với matcher `compact` (và `startup`/`resume`).
- **Auto-handoff không cần chờ idle 30 phút:** dùng `SessionEnd`/`Stop` cộng `transcript_path`, lấy prompt đầu tiên của người dùng làm `goal`. Vẫn 0 token.
- **Ước lượng token `chars/3.5` sai với tiếng Việt:** tiếng Việt có dấu thường chỉ được khoảng 1,5–2,5 ký tự/token. Nên tính theo byte UTF-8 (≈ bytes/3) và thêm một test hiệu chỉnh với tokenizer thật.
- **Nonce ngẫu nhiên làm vỡ snapshot `insta`:** inject `Clock` và RNG có seed.
- **Resource `chronoweave://capsule/current` không phân biệt workspace:** URI nên chứa workspace.
- **Confidence 1.0 cho `MENTIONED_IN_STDERR` là quá cao:** stack trace nhắc tới file thư viện chưa từng bị sửa. Chỉ nên để 1.0 khi file vừa được nhắc vừa vừa bị sửa.
- **Test flaky:** test pass trở lại mà không có diff nào thì đánh dấu `resolved (no change — flaky?)` thay vì gắn `FIXED_BY`.

---

## P2: Nên bổ sung
- **Phần tài liệu còn thiếu:** Goals/Non-goals, chỉ số thành công ở cấp sản phẩm, danh sách rủi ro, các câu hỏi mở.
- **Gỡ cài đặt:** `cw uninstall` gỡ profile hook và config MCP. Đây là yếu tố quan trọng để người dùng tin cài thử.
- **Ký số file `.exe`:** một daemon vừa hook shell, vừa theo dõi file, vừa mở named pipe rất dễ bị Defender hoặc SmartScreen nghi ngờ.
- **Config:** `config.toml`, thứ tự ưu tiên flag > env > file > mặc định.
- **Xóa secret khỏi CAS:** thêm `cw forget --path <file>`. Secret đã được gỡ khỏi code vẫn nằm trong CAS tới 30 ngày.
- **Phát hiện file nhị phân:** dựa vào nội dung (sniff byte NUL), không dựa vào kích thước. File UTF-16 hoặc không phải UTF-8 thì coi là nhị phân.
- **Ghi công gitleaks:** thêm NOTICE cho phần luật trích từ gitleaks (MIT).
- **Câu chữ "0 token":** sửa lại cho rõ là *0 token khi tạo capsule*. Capsule vẫn tốn token trong context của client.
- **Phạm vi bị đánh giá thấp:** với một người làm, Giai đoạn 1 thực tế cần 6–8 tuần chứ không phải 3.

---

## Đề xuất lộ trình mới: giao giá trị sớm, giảm rủi ro

| Mốc | Nội dung | Phần chưa cần làm |
|---|---|---|
| **M0 (tuần 1)** | Eval thủ công (P0-5) và spike CRLF/notify/pipe DACL | — |
| **M1 (tuần 2–3)** | **Chưa có daemon.** `cw hook <event>` là tiến trình ngắn, đọc JSON từ hook Claude Code/Cursor qua stdin, ghi SQLite WAL và CAS. Thêm `cw run`. Mỗi mốc lệnh chụp snapshot các file bẩn bằng `git status --porcelain=v2 -z` để bắt cả edit của người. Capsule được bơm vào qua `SessionStart`. | Daemon, IPC, watcher, MCP |
| **M2** | Daemon + watcher + PowerShell hook, cho edit trong IDE và terminal của người | — |
| **M3** | MCP server (5 tool) | — |
| **Sau đó** | Rollback, đa nền tảng, TUI | — |

Lý do đề xuất: ở M1, hook đẩy capsule vào context mang lại phần lớn giá trị mà không cần MCP. Bản thân tài liệu cũng thừa nhận agent thường quên gọi tool MCP.

## Rủi ro của chính các đề xuất này
- **M1 không có daemon:** bỏ lỡ những edit không có lệnh nào theo sau. Edit của người chỉ được chụp ở mức thô, mỗi lần một lệnh. Mỗi lần gọi hook tốn thêm khoảng 30–100 ms trên Windows do spawn tiến trình và chạy `git status`.
- **Dựa vào hook của agent:** phụ thuộc API hook của từng client, vốn có thể thay đổi. Cần một lớp adapter riêng cho mỗi client.
- **Phương án đã cân nhắc và loại:** dùng shadow git repo thay CAS (cách Cline làm checkpoint). Có lợi là nén delta, nhưng spawn `git` liên tục trên Windows quá chậm, còn tự viết CAS chỉ khoảng 200 dòng. Loại bỏ.

## Cần xác minh trong spike
Ba điểm dưới đây được nêu từ trí nhớ, cần kiểm tra trước khi dựa vào:
1. `notify-debouncer-full` không có API flush công khai.
2. `interprocess` 2.x hỗ trợ đặt security descriptor cho named pipe.
3. Cursor đã có hệ thống hook (`beforeShellExecution`, `afterFileEdit`, `stop`).

## Câu hỏi cần tự quyết
1. **Người dùng mục tiêu:** chủ yếu là "người tự gõ lệnh trong PowerShell" hay "người giao việc cho agent"? Câu trả lời quyết định thứ tự M1/M2.
2. **Ngưỡng dừng dự án:** nếu eval ở M0 cho thấy capsule không hơn baseline (D), có dừng hay chuyển hướng không?
3. **Cách chọn lệnh "đáng nhớ":** chấp nhận chỉ bắt chính xác các lệnh chạy qua `cw run` hoặc agent hook, hay bắt buộc phải bắt toàn bộ lệnh trong PowerShell?

---

# Phần 3: Vòng 2 — Phản hồi phản biện của Gemini & đánh giá Kế hoạch V1.2

Kết luận ngắn: đồng ý 4/5 điểm phản biện của Gemini, điểm còn lại đúng một nửa. Tuy vậy bản V1.2 vẫn còn **một lỗi P0**: hook không bắt được lệnh fail. Các điểm dưới đây đã được đối chiếu với tài liệu hook của Claude Code và Antigravity (xem Nguồn ở cuối phần này).

## 3.1. Năm điểm phản biện của Gemini

| # | Điểm phản biện | Kết luận | Ghi chú |
|---|---|---|---|
| 1 | `trigram` bắt buộc từ khóa ≥ 3 ký tự, chỉ mục phình to | **Gemini đúng**, Phần 2 đã bỏ sót | Dùng fallback `LIKE` là hợp lý. Chỉ mục phình cũng là thật, nên chỉ index output đã qua Error Extractor, không index nguyên 32 KB output. |
| 2 | Watch đệ quy ở gốc dễ tràn buffer khi build | **Đúng** | Phần 2 có nhắc xử lý `Rescan`, nhưng chưa nói tới tần suất tràn. Nên thêm: tràn buffer trong lúc một lệnh đang chạy thì không reconcile ngay, đợi lệnh kết thúc rồi reconcile một lần. |
| 3 | `beforeShellExecution` của Cursor không có exit code/output | **Đúng.** Phần 2 viết quá gọn, chưa tách hook "trước" và "sau" | Phải kiểm tra bản Cursor hiện tại đã có hook chạy sau lệnh chưa. Nếu chưa thì Cursor chỉ dùng được `cw run`. V1.2 đã dời Cursor sang M4, hợp lý. |
| 4 | Lộ trình Phần 2 đặt MCP sau daemon | **Đúng.** Bảng ở Phần 2 đúng là xếp daemon ở M2 và MCP ở M3. Cho MCP đọc thẳng `graph.db` ở M2 tốt hơn. | Nên đẩy xa thêm: **MCP đọc thẳng DB luôn, kể cả khi đã có daemon ở M3.** WAL cho phép nhiều reader. Như vậy bỏ được ý "tự reconnect sang daemon" ở [L100](k_ho_ch_tri_n_khai_chronoweave_mcp_server.md#L100), vì nó thêm độ phức tạp mà không mang lại gì. |
| 5 | Chưa cần ký số file `.exe` | **Đồng ý** | Phần 2 vốn xếp mục này ở P2. |

Một lưu ý nhỏ: bản thân Ollama không phải MCP client. Muốn Local SLM dùng được MCP thì cần một client trung gian (Open WebUI, LM Studio, Continue…). Phần eval ở M2 cần ghi rõ dùng client nào.

## 3.2. Lỗ hổng mới trong V1.2

### P0-A. Claude Code: lệnh Bash fail không kích hoạt `PostToolUse`
Bảng hook ở [§5.1](k_ho_ch_tri_n_khai_chronoweave_mcp_server.md#L310) chỉ đăng ký `PostToolUse`. Theo hooks reference của Claude Code và một số issue, Bash trả exit code ≠ 0 kích hoạt **`PostToolUseFailure`** chứ không phải `PostToolUse`.

Hệ quả: ChronoWeave chỉ thấy lệnh **thành công**. Lệnh fail là nguyên liệu của Negative Memory, FIXED_BY và extracted_errors, nên cả ba sẽ trống.

Cần sửa hai việc:
- Đăng ký thêm `PostToolUseFailure`.
- Ở M0, ghi lại payload thật của cả hai event. Schema của trường lỗi chưa được tài liệu hóa: có mẫu chứa `exit_code` + `stderr`, có mẫu chỉ có error message.

### P0-B. Antigravity trên Windows: có báo cáo `PostToolUse`/`Stop` không chạy
Hook của Antigravity có thật, và config path `.agents/hooks.json` / `~/.gemini/config/hooks.json` khớp với kế hoạch. Nhưng có một báo cáo trên forum rằng `Stop` và `PostToolUse` **không bao giờ chạy** trên Antigravity IDE 1.107.0 trên Windows. Đây mới là báo cáo của một người, chưa được xác nhận. Tuy vậy, cả kịch bản "Antigravity ↔ Claude Code" phụ thuộc vào nó.

Đề xuất: đưa câu hỏi "4 event của Antigravity có chạy trên máy này không" vào **cổng Go/No-Go của M0**. Kế hoạch cũng cần ghi phương án dự phòng nếu chỉ `PreToolUse` chạy:
- Dùng `PreToolUse` của lượt sau để chụp kết quả của lượt trước.
- Hoặc đọc output lệnh từ transcript.

Ngoài ra, field `injectSteps`, `continuationActive`, `lastUserInput` trong kế hoạch cần đối chiếu với payload thật. Các field này chưa được xác minh.

### P1. Các lỗi kỹ thuật khác
1. **REVERTED bỏ sót trường hợp phổ biến nhất** ([L264](k_ho_ch_tri_n_khai_chronoweave_mcp_server.md#L264)): hoàn tác về đúng trạng thái ban đầu. Trạng thái đó nằm ở `prev_blob_hash` của revision đầu tiên, không nằm ở `new_blob_hash` nào. Cần so khớp cả hai cột, và index `idx_revisions_ws_hash` phải phủ được `prev_blob_hash`.
2. **PRAGMA không tự lưu lại** ([L139-143](k_ho_ch_tri_n_khai_chronoweave_mcp_server.md#L139-L143)): `secure_delete`, `foreign_keys`, `busy_timeout`, `synchronous` đều chỉ có hiệu lực trên từng connection. Chỉ `journal_mode=WAL` được lưu vào file. Ở M1 mỗi lần gọi `cw hook` là một process mới, nên phải set lại các PRAGMA này trong hàm mở connection, nếu không `cw forget` sẽ không xóa sạch.
3. **FTS5 có cơ chế xóa riêng:** `PRAGMA secure_delete` không xóa token khỏi các segment chỉ mục FTS5. Cần bật option `secure-delete` của FTS5 (`INSERT INTO memory_fts(memory_fts, rank) VALUES('secure-delete', 1)`), và chạy `optimize` sau mỗi lần `forget`.
4. **SLO `cw hook < 60 ms` không khả thi** với cách làm hiện tại ([L309](k_ho_ch_tri_n_khai_chronoweave_mcp_server.md#L309), [L368](k_ho_ch_tri_n_khai_chronoweave_mcp_server.md#L368)): spawn `cw.exe`, rồi spawn `git.exe`, rồi chạy `git status` trên **mọi** lượt gọi tool. Bảng rủi ro ở [L422](k_ho_ch_tri_n_khai_chronoweave_mcp_server.md#L422) cũng tự ghi 30–100 ms, mâu thuẫn với chính SLO. Cách sửa:
   - Với tool Edit/Write: không cần `git status`, vì payload đã có `file_path`. Băm file đó lúc `PreToolUse` là có **baseline chính xác**, không cần đoán lazy baseline từ HEAD.
   - Chỉ chạy `git status` quanh lệnh shell.
   - Tách SLO thành hai mức: Edit < 60 ms, Bash < 200 ms.
5. **Cấp `seq` khi nhiều process ghi cùng lúc:** Antigravity và Claude Code chạy song song thì nhiều `cw hook` cùng ghi `meta_seq`. Phải tăng `seq` trong một transaction `BEGIN IMMEDIATE` chung với lệnh insert, nếu không sẽ có `seq` trùng.
6. **`cw hook install --client claude-code`** nên ghi vào `.claude/settings.local.json` hoặc settings của user. Ghi vào `.claude/settings.json` thì file đó bị commit lên repo chung.

### P2. Phạm vi và tiêu chí
- **M1 vẫn quá tải cho 2 tuần.** Nó gồm CAS, redactor, extractor cho 4 ngôn ngữ, REVERTED, 4 loại cạnh, compiler, 2 adapter và khoảng 10 lệnh CLI. Đề xuất M1 chỉ làm **adapter Claude Code** (tài liệu đầy đủ, ổn định hơn) cùng extractor cho Rust và một ngôn ngữ dùng nhiều nhất. Adapter Antigravity sang M1.5, sau khi M0 xác nhận hook của nó chạy được.
- **Cổng Go/No-Go ở M0** ([L388](k_ho_ch_tri_n_khai_chronoweave_mcp_server.md#L388)) và SLO eval ([L367](k_ho_ch_tri_n_khai_chronoweave_mcp_server.md#L367)) chưa có ngưỡng số. Ví dụ một ngưỡng: nhóm C thắng D ở ít nhất 3/5 tác vụ về số tool call cần để định vị lỗi.

## 3.3. Rủi ro của các đề xuất trên / phương án đã loại
- **Đọc lệnh fail từ transcript thay cho hook:** chạy được, nhưng phụ thuộc định dạng JSONL nội bộ, không có cam kết ổn định. Chỉ dùng làm dự phòng.
- **Bỏ hẳn `git status` ở M1:** sẽ mất các thay đổi người dùng tự sửa giữa các lượt. Giữ lại nhưng chỉ chạy quanh lệnh shell.
- **Đã cân nhắc và loại: tạm bỏ Antigravity khỏi V1.** Antigravity là một nửa kịch bản cốt lõi, nên chọn kiểm chứng nó ở M0 thay vì bỏ.

## 3.4. Cập nhật mục "Cần xác minh trong spike"
- `notify-debouncer-full` không có flush: V1.2 đã tự viết debounce, không còn phụ thuộc.
- Cursor hook: đã xác nhận Gemini đúng về `beforeShellExecution`. Còn phải kiểm tra hook chạy sau lệnh.
- **Mới:** payload `PostToolUseFailure` của Claude Code, và việc 4 event của Antigravity có chạy trên Windows không.

## Nguồn (vòng 2)
- [Antigravity Hooks docs](https://antigravity.google/docs/hooks)
- [Forum: Stop/PostToolUse không chạy trên Antigravity 1.107.0 Windows](https://discuss.ai.google.dev/t/stop-and-posttooluse-hooks-in-agents-hooks-json-never-fire-antigravity-ide-1-107-0-windows/178288)
- [Claude Code Hooks reference](https://code.claude.com/docs/en/hooks)
- [Issue: PostToolUse không chạy với Bash exit ≠ 0](https://claudeissues.com/issue/29799-bug-posttooluse-hooks-do-not-fire-on-failed-bash-commands-non-zero-exit-code)
- [Issue: PostToolUseFailure luôn báo "hook error"](https://claudeissues.com/issue/27886-bug-posttoolusefailure-hook-always-shows-hook-error-even-with-exit-0)
