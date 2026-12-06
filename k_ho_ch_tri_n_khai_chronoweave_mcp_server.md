# Kế hoạch Triển khai ChronoWeave MCP Server (V1.3 — Design Freeze: Hook-First cho Antigravity & Claude Code, Windows-First)

**ChronoWeave** là một hệ thống quản lý ngữ cảnh nhân quả (*Causal Context Engine*) chạy cục bộ viết bằng **Rust**, kết nối trực tiếp với **Antigravity** và **Claude Code** (qua Lifecycle Hooks + chuẩn **Model Context Protocol — MCP**).

> **Kịch bản thực chiến hàng ngày:** Bạn có thể làm việc bằng **Antigravity** trên một repo Windows, gặp lỗi build hoặc bí hướng, rồi chuyển ngay sang **Claude Code** (hoặc Local SLM) trên cùng thư mục đó — toàn bộ lịch sử thử nghiệm, hướng đã sửa rồi bỏ, lỗi cốt lõi vừa gặp và trạng thái file bẩn đều được truyền sang tức thì mà không cần copy-paste lại từ đầu.

### Giá trị cốt lõi (Điều ChronoWeave làm được mà `git diff` không thể)
1. **Trí nhớ các hướng đi sai (*Negative Memory* / `REVERTED`):** Nhận diện xác định chuỗi chưa commit (*sửa A → test lỗi → hoàn tác → sửa B*), trong khi `git diff` chỉ thấy hiệu số cuối cùng so với `HEAD`.
2. **Liên thông đa Agent & đa công cụ (*Antigravity ↔ Claude Code ↔ Terminal*):** Gom chung luồng chỉnh sửa và lệnh chạy từ nhiều agent/terminal trên cùng workspace thành một dòng thời gian nhân quả thống nhất.
3. **Liên kết nhân quả xác định (*Edit → Command → Output/Error → Fix*):** Phân biệt rõ file do người/agent sửa (`EDITED_BEFORE`) với file do chính lệnh sinh ra (`PRODUCED_BY`), và chốt đúng diff nào vừa sửa xong lỗi (`FIXED_BY`).
4. **Viên nang ngữ cảnh cô đọng (*0 token khi biên dịch capsule*):** Thuật toán Rust biên dịch ngữ cảnh hoàn toàn xác định (**tốn 0 token LLM ở khâu tổng hợp**), xuất Markdown giới hạn cứng 1.000–1.500 token khi nạp vào cửa sổ ngữ cảnh của AI client — thân thiện với cả Cloud LLM lẫn Local SLM (7B–9B).

### Mục tiêu (Goals) & Phi mục tiêu (Non-Goals) cho V1
| Goals (V1) | Non-Goals (V1) |
| :--- | :--- |
| Chạy 100% cục bộ, User-space trên Windows 10/11 (không cần quyền Admin). | Không đóng gói kèm Local SLM; không gọi API đám mây hay cloud sync. |
| Giao giá trị dùng thật từ **M1 (tuần 1–2)** qua Hook của Antigravity & Claude Code trước khi viết Daemon/Watcher. | Không dùng `ConPTY`/PTY wrapper trên Windows (tránh phá hỏng PSReadLine/Ctrl+C/Unicode). |
| Bắt lỗi thực chiến từ cả `stdout` lẫn `stderr` (đầu + đuôi) cho `cargo`, `pytest`, `tsc`, `npm`. | Không dùng eBPF (`aya`) hay OverlayFS (giữ cho V2 — Linux Power Mode). |
| Bảo vệ bí mật đa tầng (lossless Private CAS ngoài denylist + redact tại ingest & egress + nonce chống prompt injection). | Không mua chứng chỉ Code Signing EV/OV cho bản cá nhân/`cargo install` (xếp vào giai đoạn Public Release). |

---

## 1. Các quyết định kiến trúc cốt lõi (ADR — V1.3 Design Freeze)

### 1.1. Model-Agnostic & 0-Token khi biên dịch Capsule
**Quyết định: KHÔNG đóng gói cứng Local SLM.**
*   **Không tranh chấp VRAM/RAM:** Dành toàn bộ tài nguyên máy cho IDE, Docker, trình biên dịch và LLM chính của người dùng.
*   **Xác định & tốc độ mili-giây:** Gom cụm sự kiện, trích xuất lỗi, phát hiện `REVERTED`, tính diff và cắt ngân sách token chạy bằng thuật toán Rust thuần (tốn **0 token** ở bước biên dịch).
*   **Tối ưu cho Local SLM:** Giao diện MCP phẳng, ít tham số, kết quả Markdown cô đọng để các mô hình 7B–9B (Qwen3.5-9B, Llama qua Ollama/llama.cpp) gọi đúng tool ngay lần đầu.
*   **Mở rộng tùy chọn (Opt-in):** Tìm kiếm ngữ nghĩa lai qua Ollama cục bộ đặt ở M4+.

### 1.2. Tiến hóa kiến trúc 2 tầng: Hook-First (M1–M2) → Daemon + Watcher (M3)
**Quyết định: Đảo thứ tự xây dựng — dùng Lifecycle Hooks + SQLite WAL trước ở M1–M2, đưa Daemon + File Watcher + PowerShell Hook về M3.**
*   **Lý do chiến lược:** Trong quy trình Vibe Coding với **Antigravity** và **Claude Code**, phần lớn lệnh build/test và chỉnh sửa file do **AI Agent thực thi** (thường qua shell không tương tác nên PowerShell prompt hook không bắt được). Xây Hook Adapter trước giúp kiểm chứng giá trị thật và dùng ngay trên repo dự án chỉ sau 1–2 tuần, giảm ~70% rủi ro kỹ thuật ban đầu.
*   **Lộ trình tiến hóa kiến trúc:**
    *   **M1 (Chưa cần Daemon/Watcher/MCP):** `cw hook <client> <event>` chạy như tiến trình ngắn đọc JSON từ `stdin`, ghi thẳng vào SQLite WAL + CAS; `cw run` bắt lệnh tay; `SessionStart` tiêm `cw capsule` trực tiếp vào ngữ cảnh agent.
    *   **M2 (MCP Server đọc thẳng SQLite WAL — vẫn chưa cần Daemon):** `chronoweave-mcp` (`rmcp`) truy vấn và ghi (`save_session_handoff` qua `BEGIN IMMEDIATE` + `busy_timeout`) trực tiếp vào `graph.db` ở chế độ WAL, phục vụ ngay Local SLM và mọi MCP client mà chưa phải gỡ lỗi Named Pipe. **Thiết kế này giữ nguyên xuyên suốt cả sang M3** (MCP không đi qua Daemon IPC, bỏ hẳn logic reconnect/protocol handshake).
    *   **M3 (Bổ sung `chronoweave-daemon` + Windows Watcher + PowerShell Hook):** Thu thập thêm các thao tác sửa tay ngoài IDE (Notepad/VS Code thủ công) và lệnh gõ trực tiếp trên PowerShell; Named Pipe chỉ phục vụ duy nhất PowerShell Hook.

### 1.3. Thu thập lệnh & lỗi 3 nấc + Bắt cả `stdout` lẫn `stderr`
**Quyết định: Phối hợp 3 nấc thu thập theo ngữ cảnh thực thi; luôn bắt cả `stdout` và `stderr` xen kẽ.**
*   **Khắc phục điểm mù `stderr`:** Chi tiết test fail của `cargo test` và toàn bộ output của `pytest` đều in ra **`stdout`**, còn lỗi gốc của `rustc`/`tsc` lại nằm ở **đầu output** (đuôi chỉ là *"could not compile"*). Vì vậy hệ thống bắt **cả `stdout` + `stderr`**, lưu **đầu 16 KB + đuôi 16 KB** và chạy **Error Extractor xác định** trước khi rút gọn xuống DB.
*   **3 nấc thu thập:**
    1. **Nấc 0 (M1–M1.5 — Nguồn chính Vibe Coding):** Agent Lifecycle Hooks của **Claude Code** (`SessionStart` matcher `startup|resume|compact`, `PreToolUse`, `PostToolUse`, `PostToolUseFailure`, `PreCompact`, `Stop`/`SessionEnd`) và **Antigravity** (`SessionStart`, `PreToolUse`, `PostToolUse`, `Stop`), tách lớp Adapter riêng cho từng client.
    2. **Nấc 1 (M1 — Lệnh chạy tay):** `cw run -- <cmd>` thực thi qua `std::process::Command`, tee real-time giữ màu (`CARGO_TERM_COLOR=always`, `FORCE_COLOR=1`), lọc ANSI khi lưu, chuyển tiếp `Ctrl+C` chuẩn cho tiến trình con và chờ lấy đúng `exit_code`.
    3. **Nấc 2 (M3 — Terminal người dùng):** PowerShell Hook nhẹ dùng **`.NET NamedPipeClientStream` ngay trong tiến trình PowerShell** (timeout `< 10 ms`, tuyệt đối không spawn `.exe` mỗi lần gõ Enter vì Windows + Defender tốn 20–50 ms). Hook **nối chuỗi** vào hàm `prompt` sẵn có (không ghi đè oh-my-posh/starship/VS Code shell integration), kiểm tra `ExecutionPolicy`, hỗ trợ cả PS 5.1 và PS 7 (kể cả Documents bị OneDrive chuyển hướng), dùng `Get-History -Count 1` + `$?` + `$LASTEXITCODE`. Cờ `--wrap-build` **chỉ bọc subcommand cụ thể** (`cargo build|test|check|clippy`, `npm test`, `npm run build`, `pytest`, `go test`, `dotnet test`) — tuyệt đối không bọc `npm init`, `npm login`, `cargo run`, `git`, `ssh`.

### 1.4. Tách biệt 2 Vùng Tin Cậy (Private Lossless CAS vs Redacted DB/Egress)
**Quyết định: Lưu CAS nguyên vẹn (ngoài denylist) để phục vụ diff & rollback lossless; Redact ở 2 chốt SQLite Ingest & MCP Egress.**
*   **Vùng 1 — Private Local CAS (`objects/`):** Nén `zstd`, băm `BLAKE3`, lưu nguyên vẹn để tính diff chính xác và phục vụ `cw rollback` (M4) không làm hỏng code bằng chuỗi `[REDACTED]`. Tuyệt đối từ chối mọi file trong Denylist (`.env*`, `*.pem`, `*.key`, `id_rsa*`, `secrets.*`...). Lưu tại `%LOCALAPPDATA%\ChronoWeave` (kế thừa NTFS ACL riêng của User).
*   **Vùng 2 — Indexed & AI-Exposed (`graph.db` & Output):** Redact trước khi ghi vào SQLite và **Redact lần 2 tại Egress** trong `Context Compiler`. Khi người dùng chạy `cw forget --last <dur>` hoặc `cw forget --path <file>`, bật `PRAGMA secure_delete = ON` + FTS5 `'secure-delete'` + `optimize` + `wal_checkpoint(TRUNCATE)` để xóa sạch dữ liệu vật lý trong SQLite/FTS5 lẫn blob tương ứng trong CAS.

### 1.5. An toàn & Chủ động nạp ngữ cảnh cho AI
*   MCP chỉ cấp quyền đọc ngữ cảnh + ghi chú bàn giao phiên (`save_session_handoff`); không giao checkpoint/rollback cho AI tự quyết.
*   Kết hợp **5 MCP Tools + Resource theo workspace URI + 2 MCP Prompts + Client Lifecycle Hooks + Auto-Handoff 0-token** (chạy khi nhận `Stop` / `PreCompact`, trích prompt đầu tiên của người dùng làm `goal` để không mất ngữ cảnh ngay cả khi người dùng đóng phiên đột ngột).

---

## 2. Kiến trúc Hệ thống, Bộ Crate & Quy tắc Windows/OS

```text
╔══════════════════════════════════════════════════════════════════════════╗
║  LỚP M1–M2 (Chạy ngay từ Tuần 1–3, KHÔNG cần Daemon / Named Pipe)       ║
╠══════════════════════════════════════════════════════════════════════════╣
║  [Antigravity: hooks.json]       [Claude Code: settings.json]            ║
║            │ (stdin JSON)                   │ (stdin JSON)               ║
║            └──────────────┬─────────────────┘                            ║
║                           ▼                                              ║
║            [ cw hook <client> <event> ]  ◄── [ cw run / cw capsule ]     ║
║                           │                                              ║
║                           ▼  (Ghi trực tiếp SQLite WAL + CAS)            ║
║   ┌─────────────────────────────────────────────────────────────────┐    ║
║   │  %LOCALAPPDATA%\ChronoWeave\                                    │    ║
║   │  ├─ graph.db (SQLite WAL + FTS5 trigram + secure_delete=ON)     │    ║
║   │  └─ objects/ (Private Lossless BLAKE3 + zstd CAS, ngoài deny)   │    ║
║   └───────────────────────────────▲─────────────────────────────────┘    ║
║                                   │  (Đọc/ghi trực tiếp SQLite WAL M2–M3)║
║                      [ chronoweave-mcp (rmcp stdio) ]                    ║
║                                   ▲                                      ║
║           [ Antigravity MCP / Claude Code MCP / Local SLM ]              ║
╚══════════════════════════════════════════════════════════════════════════╝
                                    │
╔═══════════════════════════════════▼══════════════════════════════════════╗
║  LỚP M3 (Mở rộng ở Tuần 4–6 — Chạy ngầm bắt sửa tay & PowerShell)       ║
╠══════════════════════════════════════════════════════════════════════════╣
║  [ PowerShell Hook (.NET NamedPipeClientStream) ]                        ║
║            │  (Named Pipe chỉ phục vụ PowerShell Hook, SDDL ACL)         ║
║            ▼                                                             ║
║  [ chronoweave-daemon (1 Writer Actor Thread + Debounce Force-Flush) ]   ║
║            ▲                                                             ║
║  [ Windows File Watcher (1 watch đệ quy ở gốc + ignore + Rescan) ]       ║
╚══════════════════════════════════════════════════════════════════════════╝
```

### Cấu trúc Cargo Workspace & Bộ Crate chuẩn (Zero `unsafe`)
| Crate trong Workspace | Mốc triển khai | Nhiệm vụ duy nhất (Single Responsibility) |
| :--- | :---: | :--- |
| **`cw-core`** (lib) | **M1** | Data model, SQLite WAL/FTS5 + migrations, BLAKE3+zstd CAS, Diff engine, Secret Redactor (`gitleaks`), Error Extractor, phát hiện `REVERTED`, Causal Scoring, Context Compiler, Config (`config.toml`). *(100% unit-testable).* |
| **`cw-cli`** (bin: `cw`) | **M1** | `cw hook` (adapters Claude Code & Antigravity), `cw run`, `cw capsule`, `cw init`, `cw doctor`, `cw pause`/`resume`, `cw forget`, `cw mcp install`, `cw uninstall`; M3 thêm `cw setup`, `cw daemon`. |
| **`cw-mcp`** (bin: `chronoweave-mcp`) | **M2** | MCP Server chạy qua `stdio` (`rmcp`), đọc/ghi trực tiếp `graph.db` (SQLite WAL + `BEGIN IMMEDIATE` + `busy_timeout = 3000`) xuyên suốt M2 và M3, không đi qua Daemon IPC. |
| **`cw-daemon`** (bin: `chronoweave-daemon`) | **M3** | Windows File Watcher (`notify` raw + debounce tự viết hỗ trợ Force-Flush), Named Pipe server chỉ cho PowerShell Hook (`interprocess` + SDDL DACL), 1 SQLite Writer Actor thread, Mark-and-Sweep GC. |

**Thư viện Rust chốt sẵn (tránh phân mảnh khi Vibe Code):**
*   **Core & Đường dẫn:** `tokio`, `serde`, `serde_json`, `toml`, `directories`, **`dunce`** (chuẩn hóa path Windows bỏ tiền tố `\\?\`), `clap` (derive), `regex`, `tracing`, `tracing-appender`.
*   **Lưu trữ & Diff:** `rusqlite` (`features = ["bundled"]` — tích hợp sẵn SQLite + FTS5 + `trigram`), `rusqlite_migration`, `blake3`, `zstd`, `similar`.
*   **MCP:** `rmcp` (`modelcontextprotocol/rust-sdk`, bật features `server`, `macros`, `transport-io`; thêm `client`, `transport-child-process` trong `dev-dependencies` cho integration test).
*   **Watcher & IPC (M3):** `notify` (raw + lớp debounce mỏng ~60–80 dòng có `.flush()` công khai — **không dùng** `notify-debouncer-full` vì không có API flush), `ignore`, `interprocess` (2.x hỗ trợ `ListenerOptionsExt::security_descriptor` SDDL).
*   **Kiểm thử:** `insta` (snapshot testing đầu ra Markdown), `tempfile`.

### Quy tắc kỹ thuật bắt buộc tầng Windows & Lưu trữ
1. **File Watcher trên Windows (M3):** Dùng **1 watch đệ quy ở gốc repo** (`ReadDirectoryChangesW` native chỉ tốn 1 handle và tránh lỗi giữ khóa thư mục khiến `cargo clean` hoặc xóa/đổi tên folder bị `Access Denied` như `NonRecursive`). Lọc `target/`, `node_modules/`, `.git/objects/` ở user-space bằng `ignore`. Khi kernel buffer tràn phát sự kiện `Rescan`, chạy **Reconciliation có cooldown/throttle 1–2 giây** (chỉ đối chiếu `mtime + size` trước khi băm BLAKE3); nếu `Rescan` xảy ra trong lúc đang có lệnh chạy (`[started_at, ended_at]` mở), đợi lệnh kết thúc rồi mới reconcile một lần. *(Khi port sang Linux ở M4 mới dùng `NonRecursive` để tránh giới hạn `inotify`).*
2. **Git Baseline chống CRLF & Hỗ trợ Worktree:**
   *   Với repo dùng `core.autocrlf=true` (mặc định của Git for Windows), `git show HEAD:<path>` trả về LF khiến diff với working tree CRLF báo sai toàn bộ file. Phải dùng **`git cat-file --filters HEAD:<rel_path>`** hoặc chuẩn hóa EOL trước khi diff.
   *   Hỗ trợ `git worktree` (chú ý `.git` có thể là file trỏ đường dẫn gitdir, không chỉ là thư mục) và theo dõi `HEAD`, `ORIG_HEAD`, `rebase-merge/` để phát hiện chuyển nhánh/rebase.
3. **Snapshot ở M1 & Reconciliation ở M3:**
   *   Ở **M1** (chưa có watcher), quanh mỗi mốc lệnh `cw hook` / `cw run`, chụp danh sách file bẩn bằng `git status --porcelain=v2 -z` (chỉ băm & lưu CAS những file có `mtime`/`size` đổi) để bắt trọn cả file người dùng tự sửa xen kẽ.
   *   Ở **M3**, khi daemon khởi động, chạy `cw resume`, hoặc gặp `Rescan`, chạy reconciliation so sánh manifest lần cuối để ghi nhận `offline_change`, tránh đổ lỗi sửa cũ cho lần edit tiếp theo.
4. **Chuẩn hóa đường dẫn & Phát hiện file nhị phân:**
   *   Dùng `dunce::canonicalize` + case-fold toàn bộ đường dẫn trên Windows (NTFS không phân biệt hoa/thường trên *toàn* đường dẫn, không chỉ ký tự ổ đĩa). Matcher đường dẫn trong output khớp hậu tố với `rel_path` đã biết, chấp nhận cả `/` lẫn `\`.
   *   Phát hiện file nhị phân bằng **sniff byte NUL (`0x00`) và kiểm tra UTF-8 hợp lệ** ở 8 KB đầu (tránh nhị phân/UTF-16 lọt vào diff dù nhỏ hơn 2 MB).
   *   Retry đọc file tối đa 3 lần (backoff 50 ms → 150 ms) khi gặp `ERROR_SHARING_VIOLATION` trên Windows.
5. **SQLite Writer Actor, Singleton Pipe & Nâng cấp `.exe` trên Windows (M3):**
   *   `rusqlite` là synchronous — trong `chronoweave-daemon`, toàn bộ thao tác ghi DB đi qua **1 writer thread duy nhất kiểu actor** nhận message qua channel (không bao giờ block `tokio` worker).
   *   Không dùng PID lockfile mong manh: dùng chính hành vi bind Named Pipe với cờ **`FILE_FLAG_FIRST_PIPE_INSTANCE`** làm khóa singleton, kèm **`PIPE_REJECT_REMOTE_CLIENTS`** và chuỗi **SDDL DACL** chỉ cấp quyền cho SID người dùng hiện tại.
   *   Khi auto-spawn daemon trên Windows, tách tiến trình ẩn sạch (`CREATE_NO_WINDOW`, không kế thừa `stdio` pipes — rút kinh nghiệm từ `atuinsh/atuin`).
   *   Vì Windows khóa file `.exe` đang chạy (cả daemon lẫn MCP shim), hỗ trợ lệnh `cw daemon stop` trước khi nâng cấp (hoặc cơ chế rename-then-replace); do MCP truy cập thẳng `graph.db` (WAL) nên không phụ thuộc vòng đời daemon.
6. **GC Mark-and-Sweep + Disk Quota an toàn:**
   *   Đặt hạn mức mặc định **500 MB / workspace**, **2 GB toàn cục**.
   *   Mỗi khi GC hoặc `cw forget` xóa revision/blob, bắt buộc **dọn tường minh `causal_links` mồ côi và `memory_fts`**; Diff engine phải xử lý êm ái (*graceful fallback*) nếu blob gốc đã bị LRU eviction thu hồi.

---

## 3. Mô hình Dữ liệu Đồ thị Nhân quả (`graph.db`) & Thuật toán 0-Token

### 3.1. Schema SQLite lõi (WAL + FTS5 `trigram` + `secure_delete`)
> **Quy ước & Connection Guard:** Mọi trường thời gian (`*_at`) lưu **epoch milliseconds UTC (`INTEGER`)**. Lưu ý chỉ `journal_mode = WAL` được lưu vào file DB; các PRAGMA còn lại (`secure_delete`, `foreign_keys`, `busy_timeout`, `synchronous`) chỉ có hiệu lực trên **từng connection** nên bắt buộc phải đặt lại trong hàm `open_db()` dùng chung ở mọi binary (`cw`, `chronoweave-mcp`, `chronoweave-daemon`). Cột `seq` tăng đơn điệu phải được cấp trong cùng transaction **`BEGIN IMMEDIATE`** với lệnh `INSERT` để tránh trùng `seq` khi nhiều `cw hook` ghi đồng thời.

```sql
-- Chạy một lần khi khởi tạo DB:
PRAGMA journal_mode = WAL;

-- Chạy trên MỌI connection trong open_db():
PRAGMA synchronous = NORMAL;
PRAGMA foreign_keys = ON;
PRAGMA busy_timeout = 3000;
PRAGMA secure_delete = ON; -- Đảm bảo cw forget xóa sạch dữ liệu vật lý trên page

CREATE TABLE meta_seq (
    id      INTEGER PRIMARY KEY CHECK (id = 1),
    next_seq INTEGER NOT NULL DEFAULT 1
);

CREATE TABLE workspaces (
    id              INTEGER PRIMARY KEY,
    root_path       TEXT NOT NULL UNIQUE, -- chuẩn hóa qua dunce + case-folded
    current_branch  TEXT,
    paused          INTEGER NOT NULL DEFAULT 0,
    created_at      INTEGER NOT NULL
);

CREATE TABLE work_sessions (
    id               INTEGER PRIMARY KEY,
    workspace_id     INTEGER NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    client           TEXT,                -- 'antigravity' | 'claude-code' | 'mixed'
    agent_session_id TEXT,
    branch           TEXT,
    started_at       INTEGER NOT NULL,
    last_active_at   INTEGER NOT NULL,
    auto_summary     TEXT
);

CREATE TABLE file_revisions (
    id                 INTEGER PRIMARY KEY,
    workspace_id       INTEGER NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    session_id         INTEGER REFERENCES work_sessions(id),
    seq                INTEGER NOT NULL,
    source             TEXT NOT NULL,     -- 'antigravity' | 'claude-code' | 'git-snap' | 'watcher'
    agent_session_id   TEXT,
    rel_path           TEXT NOT NULL,
    prev_blob_hash     TEXT,
    new_blob_hash      TEXT,
    lines_added        INTEGER NOT NULL DEFAULT 0,
    lines_removed      INTEGER NOT NULL DEFAULT 0,
    event_kind         TEXT NOT NULL,     -- 'edit' | 'create' | 'delete' | 'bulk_change' | 'offline_change'
    reverted_by_rev_id INTEGER,           -- khác NULL nếu đoạn sửa này đã bị hoàn tác về sau
    created_at         INTEGER NOT NULL
);

CREATE TABLE command_runs (
    id                  INTEGER PRIMARY KEY,
    workspace_id        INTEGER NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    session_id          INTEGER REFERENCES work_sessions(id),
    seq                 INTEGER NOT NULL,
    source              TEXT NOT NULL,    -- 'antigravity' | 'claude-code' | 'cursor' | 'cw-run' | 'pwsh'
    agent_session_id    TEXT,
    shell_session_id    TEXT,
    command_redacted    TEXT NOT NULL,
    command_fingerprint TEXT NOT NULL,    -- lệnh đã chuẩn hóa để FIXED_BY nhận diện "cùng 1 lệnh"
    cwd                 TEXT NOT NULL,
    exit_code           INTEGER,          -- NULL nếu hook chỉ báo trước lúc chạy
    started_at          INTEGER NOT NULL,
    ended_at            INTEGER,
    duration_ms         INTEGER NOT NULL DEFAULT 0,
    output_excerpt      TEXT,             -- đầu 16KB + đuôi 16KB (stdout+stderr), đã lọc ANSI & redact
    extracted_errors    TEXT,             -- lỗi cốt lõi trích bằng Error Extractor xác định
    status              TEXT NOT NULL,    -- 'ok' | 'failed' | 'resolved' | 'resolved_flaky'
    created_at          INTEGER NOT NULL
);

CREATE TABLE causal_links (
    id              INTEGER PRIMARY KEY,
    workspace_id    INTEGER NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    source_type     TEXT NOT NULL,        -- 'file_rev' | 'cmd'
    source_id       INTEGER NOT NULL,
    target_type     TEXT NOT NULL,        -- 'cmd' | 'file_rev'
    target_id       INTEGER NOT NULL,
    relation        TEXT NOT NULL,        -- 'EDITED_BEFORE' | 'PRODUCED_BY' | 'MENTIONED_IN_OUTPUT' | 'FIXED_BY' | 'REVERTED'
    confidence      REAL NOT NULL DEFAULT 1.0,
    created_at      INTEGER NOT NULL
);

CREATE TABLE handoffs (
    id              INTEGER PRIMARY KEY,
    workspace_id    INTEGER NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    branch          TEXT,
    authored_by     TEXT NOT NULL,        -- 'agent' | 'user' | 'auto'
    goal            TEXT NOT NULL,
    status          TEXT NOT NULL,
    next_steps      TEXT NOT NULL,
    created_at      INTEGER NOT NULL
);

CREATE TABLE checkpoints (                -- Dành cho M4
    id              INTEGER PRIMARY KEY,
    workspace_id    INTEGER NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    label           TEXT NOT NULL,
    manifest_hash   TEXT NOT NULL,
    created_at      INTEGER NOT NULL
);

CREATE INDEX idx_revisions_ws_time      ON file_revisions(workspace_id, created_at DESC);
CREATE INDEX idx_revisions_ws_path      ON file_revisions(workspace_id, rel_path, created_at DESC);
CREATE INDEX idx_revisions_ws_hash      ON file_revisions(workspace_id, rel_path, new_blob_hash);
CREATE INDEX idx_revisions_ws_prev_hash ON file_revisions(workspace_id, rel_path, prev_blob_hash);
CREATE INDEX idx_commands_ws_time       ON command_runs(workspace_id, created_at DESC);
CREATE INDEX idx_commands_ws_fp         ON command_runs(workspace_id, command_fingerprint, created_at DESC);
CREATE INDEX idx_links_source           ON causal_links(workspace_id, source_type, source_id);
CREATE INDEX idx_links_target           ON causal_links(workspace_id, target_type, target_id);

-- FTS5 trigram hỗ trợ tìm chuỗi con (vd: "Capsule" khớp "WorkCapsule").
-- Chỉ index extracted_errors, rel_path, command_redacted và handoffs (KHÔNG index 32 KB output_excerpt để tránh phình chỉ mục).
-- Bật FTS5 secure-delete khi khởi tạo: INSERT INTO memory_fts(memory_fts, rank) VALUES('secure-delete', 1);
-- Lưu ý truy vấn: bắt buộc quote toàn bộ keyword; fallback sang LIKE khi keyword < 3 ký tự!
CREATE VIRTUAL TABLE memory_fts USING fts5(
    workspace_id UNINDEXED,
    entity_type UNINDEXED,
    entity_id UNINDEXED,
    content,
    tokenize = 'trigram'
);
```

### 3.2. Thuật toán 0-Token & Context Compiler (Waterfall Token Budget)
*   **Error Extractor xác định theo công cụ:** Trích xuất dòng lỗi cốt lõi từ `output_excerpt` trước khi đưa vào Capsule:
    *   *Rust:* `error[E...]` + dòng `--> file:line:col` + 2 dòng ngữ cảnh; hoặc khối `---- test_name stdout ----` của `cargo test`.
    *   *TypeScript / Node:* `file(line,col): error TS...` và dòng `FAIL ...` / `AssertionError`.
    *   *Python (`pytest`):* Khối `FAILED ...`, frame cuối cùng của Traceback + dòng thông báo Exception.
    *   *Go / Chung:* `FAIL\t...`, `panic:`, hoặc các dòng chứa `error:` / `fatal:`.
*   **Thuật toán phát hiện Negative Memory (`REVERTED`):**
    *   Mỗi khi lưu `file_revisions` mới cho `rel_path`, truy vấn chỉ mục `idx_revisions_ws_hash` và `idx_revisions_ws_prev_hash` xem `new_blob_hash` có trùng với **bất kỳ `prev_blob_hash` hay `new_blob_hash` cũ hơn** của chính file đó trong phiên hiện tại hay không (bắt được cả trường hợp hoàn tác về đúng trạng thái gốc ban đầu trước khi sửa).
    *   Nếu trùng: gắn `reverted_by_rev_id` cho các revision nằm ở giữa, tạo cạnh `REVERTED`, và tóm tắt thành mục **"Đã thử và bỏ"** trong Capsule (kèm tên lệnh đã fail ở giữa chuỗi đó).
*   **Quy tắc gán cạnh nhân quả còn lại:**
    1. `PRODUCED_BY` (`1.0`): File thay đổi nằm trong khoảng `[started_at, ended_at]` của lệnh (ví dụ `cargo fmt`, `prettier`, `npm install` cập nhật lockfile) — không bị gán nhầm thành edit trước của lệnh sau.
    2. `MENTIONED_IN_OUTPUT`: Gán **`1.0`** nếu file vừa được nhắc trong `extracted_errors`/`output_excerpt` **vừa mới được sửa** trong phiên; chỉ gán **`0.4`** nếu là file thư viện/bên ngoài chưa từng bị sửa.
    3. `EDITED_BEFORE` (`0.8`): Các `file_revisions` sửa trước `started_at` kể từ lần chạy thành công gần nhất (tối đa 15 phút).
    4. `FIXED_BY` vs **Test Flaky:** Khi cùng `command_fingerprint` chuyển từ `exit != 0` sang `exit == 0`: nếu có diff code ở giữa → gắn `status = 'resolved'` + cạnh `FIXED_BY`; nếu **không có diff nào** → đánh dấu `status = 'resolved_flaky'` để cảnh báo test chập chờn.
*   **Phân bổ ngân sách Token (Waterfall Budget):**
    *   Ước lượng theo **`utf8_bytes / 3`** (chính xác hơn `chars / 3.5` đối với tiếng Việt có dấu; kèm test hiệu chỉnh với tokenizer mẫu). Lockfiles (`Cargo.lock`, `package-lock.json`, `pnpm-lock.yaml`, `*.pb.*`, `*.min.js`) bị giáng cấp thành 1 dòng thống kê (`+N/-M`).
    *   Với `max_tokens = 1200` (phần dư ở mục trên tự động nhường cho mục dưới):
        1. **10% (~120 token):** Metadata workspace, nhánh Git, các agent gần đây (`antigravity`, `claude-code`).
        2. **12% (~145 token):** Handoff gần nhất (ưu tiên `user`/`agent`, fallback sang `auto_summary`).
        3. **28% (~335 token):** Lỗi chưa `resolved` kèm `extracted_errors`.
        4. **15% (~180 token):** **Đã thử và bỏ (`REVERTED`)** — tóm tắt các hướng vừa thử nhưng đã hoàn tác.
        5. **27% (~325 token):** Top 3–4 file quan trọng kèm diff rút gọn (`similar`).
        6. **8% (~95 token):** Timeline ngắn các lệnh gần nhất.

---

## 4. Bảo mật, Quyền riêng tư & Cấu hình

*   **Allowlist & Denylist nghiêm ngặt:** Chỉ theo dõi dự án đã `cw init`. Bỏ qua mặc định `.git/`, `node_modules/`, `target/`, `dist/`, `build/`, file nhị phân (sniff NUL / non-UTF-8), file quá lớn `> 2 MB`, và nhóm file nhạy cảm (`.env*`, `*.pem`, `*.key`, `id_rsa*`, `*.pfx`, `secrets.*`, `.npmrc`, `credentials*`). Hỗ trợ `.cwignore` tại gốc repo.
*   **Secret Redactor thông minh (giảm False Positive):**
    *   Trích chọn 30–50 luật phổ biến từ `gitleaks.toml` của `gitleaks/gitleaks` (**MIT License** — kèm file `NOTICE` ghi công trong repo), kết hợp pre-filter `keywords` + `secretGroup` + `entropy`.
    *   Ưu tiên prefix đặc trưng (`sk-`, `ghp_`, `gho_`, `AKIA`, `xoxb-`, `eyJ`) và ngữ cảnh khóa-giá trị (`TOKEN=`, `API_KEY=`, `Authorization: Bearer ...`, DB URI); có allowlist loại trừ Git SHA 40 hex, UUID, BLAKE3 hash.
*   **Chống Prompt Injection 2 lớp (kể cả Second-Order Injection):**
    *   Mọi nội dung từ diff, `output_excerpt` **và cả ghi chú `handoff` do AI viết** đều được bọc trong thẻ biên chứa **nonce ngẫu nhiên theo từng phản hồi** (hỗ trợ inject `Clock` & RNG có seed để snapshot test `insta` ổn định):
        `<cw_untrusted_data nonce="a9f3c1" source="output_excerpt"> ... </cw_untrusted_data>`
    *   Tự động escape chuỗi `</cw_untrusted_data>` bên trong dữ liệu.
*   **Bảo vệ Path Traversal & Cách ly Workspace:** Tham chiếu mẫu sandbox của `modelcontextprotocol/servers` (`src/filesystem`): `dunce::canonicalize` + case-fold mọi `file_path`, từ chối mọi đường dẫn nằm ngoài workspace đã `cw init`.
*   **An toàn `stdio`:** `chronoweave-mcp` tuyệt đối không ghi bất kỳ byte nào ngoài JSON-RPC ra `stdout`; toàn bộ log đẩy ra file xoay vòng (`tracing-appender`, tối đa `20 MB`).
*   **Cấu hình & Xóa nóng (`config.toml` & `cw forget`):**
    *   Thứ tự ưu tiên: `CLI flag > Biến môi trường (CW_*) > %LOCALAPPDATA%\ChronoWeave\config.toml > Mặc định`.
    *   `cw forget --last <dur>` và `cw forget --path <file>` xóa đồng bộ trong SQLite (`PRAGMA secure_delete = ON` + `wal_checkpoint(TRUNCATE)`), `memory_fts` (đã bật `INSERT INTO memory_fts(memory_fts, rank) VALUES('secure-delete', 1)` + chạy `INSERT INTO memory_fts(memory_fts) VALUES('optimize')` sau khi xóa), `causal_links` và blob tương ứng trong CAS.

---

## 5. Đặc tả Giao diện Tích hợp: Agent Hooks (M1) & MCP Server (M2)

### 5.1. Bảng Mapping Lifecycle Hooks cho Claude Code (M1) & Antigravity (M1.5)
> **Nguyên tắc chung:** Mọi command hook đều chạy **fail-open** với timeout ngắn (`<= 5s`). Nếu có lỗi nội bộ, hook ghi log ra file và thoát `0` với `{}` để **không bao giờ làm đơ hay chặn Agent**.

| Điểm vòng đời | Claude Code (`.claude/settings.local.json` hoặc `~/.claude/settings.json`) | Antigravity (`~/.gemini/config/hooks.json` hoặc `.agents/hooks.json`) | Hành động của `cw hook` |
| :--- | :--- | :--- | :--- |
| **Đầu phiên / Sau nén ngữ cảnh** | `SessionStart` với matcher `"startup\|resume\|compact"` *(lưu ý: `PreCompact` chỉ dùng để chụp snapshot trước khi nén, muốn tiêm lại phải dùng `SessionStart` matcher `compact`)* | `SessionStart` | Trả capsule ~1.000 token: Claude Code xuất ra `stdout`; Antigravity trả JSON `{"injectSteps":[{"systemMessage":{"systemMessage":"..."}}]}`. |
| **Trước khi chạy lệnh / sửa file** | `PreToolUse` (matcher `"Bash\|Edit\|Write\|MultiEdit"`) | `PreToolUse` (matcher `"run_command\|edit_file\|write_file\|replace_file_content\|multi_replace_file_content"`) | **Tách 2 nhánh:** với `Edit`/`Write`, băm trực tiếp `file_path` từ payload làm exact baseline (không gọi `git status`). Với `Bash`/`run_command`, ghi `started_at` và chụp file bẩn bằng `git status --porcelain=v2 -z`. Trả `{}`. |
| **Sau khi chạy lệnh / sửa file (kể cả lệnh fail)** | `PostToolUse` (cùng matcher) **VÀ `PostToolUseFailure`** (bắt buộc cho lệnh `Bash` có `exit_code != 0`; đọc `tool_input`, `tool_response`, `session_id`, `transcript_path`) | `PostToolUse` (cùng matcher; đọc `error`, `toolCall`, và `transcriptPath` nếu cần trích output) | Lưu revision CAS (hoặc command + `output_excerpt` + `extracted_errors`), tính cạnh `PRODUCED_BY` / `EDITED_BEFORE` / `REVERTED` / `FIXED_BY`. *(Dự phòng cho Antigravity nếu M0 thấy `PostToolUse` không bắn trên bản IDE Windows: đọc kết quả lượt trước tại `PreToolUse` kế tiếp hoặc từ `transcriptPath`).* |
| **Trước khi nén / Kết thúc lượt** | `PreCompact` & `Stop` / `SessionEnd` | `Stop` (chỉ tạo auto-handoff nếu chưa cập nhật gần đây; kiểm tra `continuationActive`) | Đọc prompt đầu tiên trong `transcript_path` (hoặc `lastUserInput`) để sinh `auto_handoff` 0-token và tóm tắt phiên. *(Dự phòng cho Antigravity nếu `Stop` không bắn: tổng hợp từ `PreToolUse` / `transcriptPath`).* |

### 5.2. Đặc tả Giao diện MCP (`chronoweave-mcp` — M2)
*   **5 MCP Tools lõi (Tham số phẳng, thân thiện Local SLM 7B–9B; `workspace_path` optional tự suy luận từ MCP `roots`, `--workspace`, hoặc `cwd`):**
    1. `get_work_capsule(workspace_path?, max_tokens = 1200)` — Trả Capsule theo Waterfall Budget (bao gồm cả mục *Đã thử và bỏ*).
    2. `get_recent_failures(workspace_path?, limit = 5)` — Trả **Negative Memory** (`status = 'failed'`, `extracted_errors`, file liên quan).
    3. `trace_file_history(file_path, workspace_path?, limit = 3)` — Lịch sử sửa file, trạng thái `REVERTED` (nếu có) và lệnh gần nhất.
    4. `search_causal_memory(keyword, workspace_path?, since_hours = 48)` — Tìm kiếm qua FTS5 `trigram` (tự động quote keyword, fallback `LIKE` nếu `< 3` ký tự).
    5. `save_session_handoff(goal, status, next_steps, workspace_path?)` — Lưu ghi chú bàn giao phiên (`authored_by = 'agent'`).
*   **MCP Resource (phân biệt theo workspace):** `chronoweave://capsule/{workspace_id}` (kèm `chronoweave://capsule/current` khi server được khởi chạy với `--workspace`).
*   **MCP Prompts:** `resume_work` và `handoff_session`.
*   **Cài đặt an toàn (`cw mcp install`):** Hỗ trợ `--client antigravity` (`~/.gemini/config/mcp_config.json`), `--client claude-code` (`.mcp.json` / `~/.claude.json`), `cursor`, `generic-json` (cho Local SLM). Luôn tạo bản sao lưu `.bak`, ghi atomic, hỗ trợ `--dry-run`.

---

## 6. Trải nghiệm người dùng (CLI trên Windows)

```powershell
# --- Giai đoạn M1 (Dùng ngay với Antigravity & Claude Code, chưa cần daemon) ---
cd D:\Projects\my-app
cw init

# Tự động cài Lifecycle Hooks (tạo .bak, ghi atomic, hỗ trợ --dry-run)
cw hook install --client antigravity
cw hook install --client claude-code

# Xem trước Viên nang ngữ cảnh hoặc chạy lệnh thủ công cần bắt trọn stdout+stderr
cw capsule --tokens 1200
cw run -- cargo test

# Kiểm tra hệ thống & quyền riêng tư tức thì
cw doctor
cw pause
cw resume
cw forget --last 15m
cw forget --path src/config.rs      # Xóa triệt để cả trong SQLite lẫn CAS

# --- Giai đoạn M2 (Mở rộng cho Local SLM & MCP Clients) ---
cw mcp install --client antigravity
cw mcp install --client claude-code

# --- Giai đoạn M3 (Bổ sung Daemon + Watcher + PowerShell Hook) ---
cw setup                            # hoặc: cw setup --wrap-build (chỉ bọc subcommand build/test)
cw daemon stop                      # Dừng êm để nâng cấp binary trên Windows

# --- Gỡ cài đặt sạch sẽ ---
cw uninstall
```

---

## 7. Chỉ số chất lượng (SLOs), Kiểm thử, Rủi ro & Lộ trình M0 → M4

### 7.1. Ngưỡng mục tiêu bắt buộc (NFRs / SLOs)
| Loại chỉ số | Chỉ số | Ngưỡng mục tiêu V1 |
| :--- | :--- | :--- |
| **Sản phẩm (Eval)** | Hiệu quả giải quyết & định vị lỗi | Vượt cả Baseline `git diff` lẫn Baseline `CLAUDE.md/GEMINI.md + handoff tay` về tỷ lệ thành công, số lượt tool call định vị lỗi và tổng token. |
| **Kỹ thuật (M1)** | Thời gian thực thi `cw hook` | **Edit/Write `< 60 ms` (p95)**; **Shell/Bash `< 200 ms` (p95)** trên Windows (bao gồm `git status`). |
| **Kỹ thuật (M2)** | Độ trễ `get_work_capsule` | `< 50 ms` (p95). |
| **Kỹ thuật (M3)** | Idle CPU / RAM của daemon | `< 0.5% CPU`, `< 40 MB RAM`. |
| **Kỹ thuật (M3)** | Độ trễ PowerShell Hook | `< 10 ms` (p99) qua `.NET NamedPipeClientStream`, fail-open nếu daemon tắt. |
| **Lưu trữ** | Hạn mức đĩa CAS & Log | CAS mặc định `500 MB / workspace`, `2 GB` toàn cục; log xoay vòng tối đa `20 MB`. |

### 7.2. Chiến lược kiểm thử tối ưu cho Vibe Coding
1. **Redactor Security Corpus:** Mẫu secret giả định (OpenAI, GitHub, AWS, JWT, DB URI) bắt buộc bị che + mẫu vô hại (Git SHA, UUID, BLAKE3, code Rust) không bị che nhầm.
2. **Deterministic Snapshot Tests (`insta`):** Inject `Clock` và RNG có seed cố định; khóa chặt đầu ra Markdown của `Context Compiler` (gồm chuỗi `edit → fail → revert → edit → pass`).
3. **FTS5 & Edge-Case Tests:** Kiểm thử từ khóa `< 3` ký tự (fallback `LIKE`) và ký tự đặc biệt `"`, `*`, `-`, `AND`, `OR` (không vỡ cú pháp SQLite).
4. **Windows Integration Tests:** Test trên `tempfile` với `core.autocrlf=true` (`git cat-file --filters`), đường dẫn `dunce` + case-insensitive, `secure_delete` + `wal_checkpoint(TRUNCATE)`, và Named Pipe SDDL DACL (ở M3).
5. **MCP Protocol Testing (`@modelcontextprotocol/inspector` — M2):** Yêu cầu Node.js >= 22.19; kiểm tra trực quan qua Web UI và chạy smoke test tự động trong CI/CLI:
   `npx @modelcontextprotocol/inspector --cli target\debug\chronoweave-mcp.exe --method tools/list --strict --format json`
6. **AI Benchmark (M0 & M2):** Chạy trên **5 tác vụ debug/nối phiên thật** (chuyển giữa Antigravity ↔ Claude Code, mỗi tác vụ chạy **≥ 3 lần** để khử tính ngẫu nhiên của LLM) so sánh 4 nhóm: *(A) Không ngữ cảnh bổ sung* vs *(B) `git status + git diff`* vs *(C) ChronoWeave Capsule* vs *(D) `CLAUDE.md`/`GEMINI.md` + handoff viết tay*. Với Local SLM (Qwen3.5-9B qua Ollama), kết nối MCP thông qua client trung gian hỗ trợ MCP (như **LM Studio** hoặc **Continue**, vì bản thân Ollama không phải MCP client).

---

### 7.3. Lộ trình Triển khai (6 Chặng thực tế cho 1 người Vibe Code)

#### M0: Eval Sớm & Architecture Spike trên Windows (3–4 ngày)
*   [ ] **Eval bán thủ công trước khi code nặng:** Tự tay lắp mẫu Context Capsule (dưới 1.200 token) cho 5 tác vụ thật và đo đối đầu với Baseline (D) (`CLAUDE.md`/`GEMINI.md` + handoff tay), mỗi tác vụ chạy ≥ 3 lần.
*   [ ] **Kiểm chứng thực tế Hook trên Windows:**
    *   Chụp mẫu JSON `stdin` thật của Claude Code cho cả **`PostToolUse`** lẫn **`PostToolUseFailure`** (kiểm tra xem `PostToolUseFailure` có bị lỗi UI `"hook error"` khi thoát `0` hay không).
    *   Kiểm tra xem **4 event của Antigravity (`SessionStart`, `PreToolUse`, `PostToolUse`, `Stop`) có bắn đủ** trên phiên bản Windows hiện tại hay không và lưu mẫu JSON thật.
*   [ ] **Windows Spike:** Dựng Cargo workspace (`cw-core`, `cw-cli`, `cw-mcp`, `cw-daemon`) và xác minh `rusqlite` bundled (WAL + FTS5 `trigram` + `secure-delete`) + `git cat-file --filters`.
*   [ ] **Cổng Go/No-Go (chốt trước khi sang M1):**
    1. Nhóm (C) thắng hoặc hòa Nhóm (D) ở **tối thiểu 3/5 tác vụ** về số lượt tool call định vị lỗi và giảm tổng token đầu vào trung bình (nếu chưa đạt → tinh chỉnh định dạng Capsule trước khi code M1).
    2. Xác nhận được luồng lấy kết quả lệnh fail cho cả Claude Code (`PostToolUseFailure`) và Antigravity (4 event hoặc phương án dự phòng `PreToolUse`/`transcriptPath`).
*   **Nghiệm thu:** `cargo test` xanh, có bộ fixture payload hook thật cho Claude Code & Antigravity, đạt cả 2 điều kiện Go/No-Go.

#### M1: Core Engine + Claude Code Hook-First (Tuần 1–2 — Chưa cần Daemon)
*   [ ] Xây dựng `cw-core`: Private Lossless CAS (`blake3` + `zstd` + Denylist + sniff nhị phân), `open_db()` chuẩn hóa PRAGMA per-connection (WAL + FTS5 `trigram` + `secure-delete` + `BEGIN IMMEDIATE` cấp `seq`), `dunce` path normalizer.
*   [ ] Xây dựng **Secret Redactor lõi** (trích 30–50 luật `gitleaks.toml` MIT + file `NOTICE` + bộ test Corpus).
*   [ ] Xây dựng **Error Extractor** cho **Rust + 1 ngôn ngữ phụ** (`stdout+stderr` đầu/đuôi), thuật toán **`REVERTED`** (so cả `prev_blob_hash` & `new_blob_hash`), `PRODUCED_BY` / `FIXED_BY` / `resolved_flaky`, và **Context Compiler** (Waterfall Budget `utf8_bytes / 3` + Nonce boundary + `insta` snapshot tests).
*   [ ] Xây dựng `cw hook` (**adapter Claude Code**: `SessionStart`, `PreToolUse`, `PostToolUse`, `PostToolUseFailure`, `PreCompact`, `Stop`/`SessionEnd`, cài vào `.claude/settings.local.json`), `cw run`, `cw init`, `cw capsule`, `cw doctor`, `cw pause`/`resume`, `cw forget` (`--last`, `--path` kèm FTS5 `optimize`), `cw hook install`, `cw uninstall`.
*   **Nghiệm thu:** Dùng thật hàng ngày khi vibe code bằng Claude Code trên chính repo này; `cw doctor` xanh, `cargo test` xanh 100%.

#### M1.5: Antigravity Adapter & Mở rộng Error Extractor (3–4 ngày sau M1)
*   [ ] Bổ sung **adapter Antigravity** (theo đúng payload thực tế hoặc phương án dự phòng đã chốt ở M0) và `cw hook install --client antigravity`.
*   [ ] Mở rộng **Error Extractor** cho TypeScript/Node, Python (`pytest`) và Go.
*   **Nghiệm thu:** Chuyển qua lại giữa **Claude Code ↔ Antigravity** trên cùng repo Windows giữ nguyên mạch ngữ cảnh nhân quả và `REVERTED`.

#### M2: MCP Server đọc thẳng SQLite WAL & Eval chính thức (Tuần 3 — Chưa cần Daemon)
*   [ ] Xây dựng `chronoweave-mcp` (`rmcp` qua `stdio`, không ghi gì ra `stdout`, đọc/ghi trực tiếp `graph.db` ở chế độ WAL với `open_db()` + `BEGIN IMMEDIATE`).
*   [ ] Triển khai 5 Tools (`workspace_path` optional, `since_hours`, chống Path Traversal tham chiếu `modelcontextprotocol/servers`), Resource theo `workspace_id` và 2 Prompts (`resume_work`, `handoff_session`).
*   [ ] Hoàn thiện `cw mcp install` (Antigravity `mcp_config.json`, Claude Code, generic JSON).
*   [ ] Kiểm thử giao thức bằng `@modelcontextprotocol/inspector` (Web UI & CLI `--strict`), sau đó chạy Eval chính thức trên Antigravity, Claude Code và Local SLM (Qwen3.5-9B qua Ollama + **LM Studio / Continue**).

#### M3: Daemon nền, Windows File Watcher & PowerShell Hook (Tuần 4–6)
*   [ ] Xây dựng `chronoweave-daemon`: 1 SQLite Writer Actor thread, Named Pipe **chỉ phục vụ PowerShell Hook** (`interprocess` 2.x + `FILE_FLAG_FIRST_PIPE_INSTANCE` + `PIPE_REJECT_REMOTE_CLIENTS` + SDDL DACL chỉ cho user hiện tại), auto-spawn ẩn trên Windows (`CREATE_NO_WINDOW`), lệnh `cw daemon stop`, và Mark-and-Sweep GC + Disk Quota. (`chronoweave-mcp` giữ nguyên đọc/ghi thẳng `graph.db` WAL).
*   [ ] Xây dựng **Windows File Watcher**: 1 watch đệ quy ở gốc + lọc user-space bằng `ignore` + lớp debounce mỏng tự viết (~60–80 dòng) hỗ trợ Force-Flush + `Rescan` reconciliation có throttle (đợi lệnh đang chạy kết thúc mới reconcile) + retry `ERROR_SHARING_VIOLATION`.
*   [ ] Viết **PowerShell Hook** dùng `.NET NamedPipeClientStream` (nối chuỗi `prompt`, hỗ trợ PS 5.1 & PS 7 / OneDrive `$PROFILE`, kiểm tra `ExecutionPolicy`) + `cw setup --wrap-build` (chỉ bọc subcommand build/test).

#### M4: Rollback, Đa nền tảng, Plugin & Mở rộng (Sau Tuần 6)
*   [ ] **Checkpoint & Rollback cục bộ:** `cw checkpoint`, `cw rollback` khôi phục từ Private Lossless CAS (tự động chụp trước `cw run`).
*   [ ] **Mở rộng đa nền tảng & Client:** Port sang Linux (`NonRecursive` watcher + `zsh`/`bash`/`fish`) & macOS; bổ sung Cursor hook adapter; thiết lập CI matrix 3 OS.
*   [ ] **Đóng gói Antigravity Plugin:** Gom skills, `hooks.json` và `mcp_config.json` thành một plugin hoàn chỉnh (`plugin.json`) để cài một chạm.
*   [ ] **Trải nghiệm nâng cao & Phát hành:** TUI (`ratatui`), Opt-in Linux eBPF (`aya`), Opt-in Ollama vector search, và Code Signing `.exe` nếu phát hành bản dựng công khai rộng rãi.

---

### 7.4. Quản trị Rủi ro chính
| Rủi ro | Mức độ | Biện pháp giảm thiểu |
| :--- | :---: | :--- |
| Format Hook JSON của Antigravity / Claude Code thay đổi giữa các phiên bản | Cao | Tách riêng module `adapter::antigravity` và `adapter::claude_code`; giữ hợp đồng fail-open (`{}` khi lỗi parse) để không bao giờ làm gián đoạn agent. |
| Spawn `cw.exe` trong mỗi hook ở M1 tốn 30–100 ms trên Windows | Trung bình | Hook agent chỉ chạy quanh mỗi lượt gọi tool (vài giây/lần), khác với terminal gõ Enter liên tục; sang M3 chuyển sang Named Pipe `< 10 ms`. |
| Bị Windows Defender / SmartScreen cảnh báo khi phân phối `.exe` | Trung bình | Ở V1 ưu tiên `cargo install` cục bộ; trước khi phát hành nhị phân công khai ở M4 mới bổ sung Code Signing. |
