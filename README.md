# ChronoWeave

[![Release](https://img.shields.io/github/v/release/nhatai1995/ChronoWeave?sort=semver)](https://github.com/nhatai1995/ChronoWeave/releases)
[![CI](https://github.com/nhatai1995/ChronoWeave/actions/workflows/ci.yml/badge.svg)](https://github.com/nhatai1995/ChronoWeave/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](NOTICE)
[![Rust 1.89+](https://img.shields.io/badge/rust-1.89%2B-orange.svg)](https://www.rust-lang.org/)
[![Platforms](https://img.shields.io/badge/platforms-Windows%20%7C%20Linux%20%7C%20macOS-lightgrey.svg)](#install)

**Local-first causal context engine, lossless checkpoint/rollback system, and MCP server for AI coding agents — 100% offline in Rust.**

Coding agents break things in two predictable ways:

1. **They overwrite dirty work and break builds** — `git` only saves what you manually committed, not intermediate edits across uncommitted experiments.
2. **They forget what failed two minutes ago** — re-reading files and terminal logs from scratch burns context tokens and repeats already-reverted dead ends.

ChronoWeave runs locally in the background, linking file edits, build/test runs, errors, and reverted paths into a **SQLite causal graph** paired with a **private zstd content-addressed store (CAS)** — giving you byte-exact rollback and giving **Claude Code**, **Cursor**, **Antigravity**, and **Claude Desktop** a compact `~1,200`-token **Work Capsule** via MCP.

![ChronoWeave Demo](assets/demo.gif)

## Why ChronoWeave?

| Problem | Plain `git` | Generic Vector RAG | ChronoWeave |
|---|---|---|---|
| Uncommitted AI edits | Requires manual stash/commit | Not tracked | **Lossless pre-run checkpoints & byte/CRLF-exact rollback** |
| Knowing what broke a build | `git diff` only (no command link) | Unstructured text chunks | **Causal links** (`edited_before`, `produced_by`, `fixed`, `flaky`, `reverted`) |
| Resuming an interrupted session | Re-read files + logs | Top-k similarity guess | **Budgeted `Work Capsule` (~1,200 tokens) + session handoffs** |
| Privacy & secret hygiene | Plain workspace | Often sends snippets to cloud APIs | **100% local + `SecretRedactor` before storage & egress** |
| Semantic search (optional) | None | Always external/heavy | **Opt-in loopback Ollama + RRF**, fail-open to SQLite FTS5 |

## How It Works

```text
  Claude Code / Cursor / Antigravity / Shell (PowerShell, Bash, Zsh, Fish)
                 │                                       ▲
   lifecycle     │                                       │  MCP (stdio)
   hooks + fs    ▼                                       │  Work Capsules & history
        ┌────────────────────────────────────────────────┴────────────┐
        │   cw CLI  +  chronoweave-daemon  +  chronoweave-mcp         │
        │                                                             │
        │   • Private zstd CAS (byte/CRLF-exact snapshots, sensitive  │
        │     path denylist, safe checkpoints & rollback)             │
        │   • SQLite WAL + FTS5 trigram + optional loopback Ollama    │
        │   • SecretRedactor (scrubs tokens/keys/PEM before storage)  │
        └─────────────────────────────────────────────────────────────┘
```

### What It Looks Like in Practice

```text
$ cw run -- cargo test --workspace
[chronoweave] pre-run checkpoint #14 (auto:pre-run:cargo test --workspace)
...
error[E0425]: cannot find value `user_id` in this scope
[chronoweave] command failed (exit=101); linked 2 recent edits -> run `cw capsule` or `cw rollback --dry-run`

$ cw capsule
## Work Capsule: my-app (branch: main, ~418 / 1200 tokens)
- Recent failure: `cargo test --workspace` (exit 101) — error[E0425]: cannot find value `user_id`
- Edited before failure: src/auth/session.rs (+12/-4) [claude-code]
- Already-reverted dead ends: src/auth/session.rs (#rev 41 -> #rev 42)

$ cw rollback --dry-run
[dry-run] Rollback target: checkpoint #14 (auto:pre-run:cargo test --workspace) | restored=1 reset_to_head=0 deleted=0 untouched_untracked=0 untouched_skipped=0 safety_backup=none
  restore: src/auth/session.rs
```

## Architecture

- **`crates/cw-core`** — SQLite schema & causal graph (`graph.db`), FTS5 search, lossless Private CAS, secret redaction, `.gitignore`/`.gitattributes` handling, opt-in loopback Ollama hybrid RRF search, and Work Capsule compiler.
- **`crates/cw-cli` (`cw`)** — CLI for workspace init, hook adapters (`claude-code`, `antigravity`, `cursor`), shell setup (`powershell`, `bash`, `zsh`, `fish`), `cw run`, `cw checkpoint` / `cw rollback`, `cw log` / `cw search` / `cw stats` / `cw index`, `cw capsule`, `cw doctor`, `cw forget`, and daemon control.
- **`crates/cw-daemon` (`chronoweave-daemon`)** — Singleton background file watcher and local IPC server (User-Only SDDL Named Pipe on Windows; `0600` Unix domain socket with `SO_PEERCRED`/`getpeereid` UID verification and automatic `/tmp` `sun_path` fallback on Linux/macOS).
- **`crates/cw-mcp` (`chronoweave-mcp`)** — Stdio MCP server exposing `get_work_capsule`, `get_recent_failures`, `trace_file_history`, `search_causal_memory`, and `save_session_handoff`.

## Install

### Prebuilt Binaries (Recommended — SHA256 Verified)

**Windows (PowerShell):**

```powershell
irm https://github.com/nhatai1995/ChronoWeave/releases/latest/download/install.ps1 | iex
```

**Linux & macOS (`x86_64` / Apple Silicon `arm64`):**

```sh
curl -fsSL https://github.com/nhatai1995/ChronoWeave/releases/latest/download/install.sh | sh
```

Both installers download the platform archive plus `SHA256SUMS.txt`, verify the SHA256 checksum before extracting, and cleanly handle daemon stop/restart during upgrades. Prebuilt Linux `x86_64` binaries target **glibc >= 2.35** (Ubuntu 22.04+, Debian 12+, RHEL 9+); older distros can build from source below. You can also download archives directly from [GitHub Releases](https://github.com/nhatai1995/ChronoWeave/releases).

### Build from Source

Requires **Rust `>= 1.89`** and **`git`** (SQLite is bundled via `rusqlite`).

```bash
cargo build --release --workspace
```

Or install all binaries (`cw`, `chronoweave-daemon`, `chronoweave-mcp`) into `~/.cargo/bin`:

```bash
cargo install --path crates/cw-cli
cargo install --path crates/cw-daemon
cargo install --path crates/cw-mcp
```

Verify installation:

```bash
cw version
cw doctor
```

## Quick Start

### 1. Initialize a workspace

```bash
cd /path/to/your/repo
cw init
```

### 2. Install shell hooks & start the daemon

Auto-detect your shell (`powershell` on Windows, `bash`/`zsh`/`fish` on Unix):

```bash
cw setup
```

Or specify a shell explicitly (supports `--dry-run` and `--profile <path>`):

```bash
# PowerShell (Windows) — optionally add --wrap-build
cw setup --shell powershell --wrap-build

# Bash / Zsh / Fish (Linux & macOS)
cw setup --shell bash
cw setup --shell zsh
cw setup --shell fish
```

Manage the daemon manually at any time:

```bash
cw daemon start
cw daemon status
cw daemon gc
cw daemon stop
```

### 3. Install editor / agent hooks & MCP server

```bash
# Lifecycle hooks (supports --dry-run, --global, --workspace <path>)
cw hook install --client claude-code
cw hook install --client antigravity
cw hook install --client cursor

# MCP server configuration (antigravity, claude-code, codex, cursor, generic-json)
cw mcp install --client claude-code
cw mcp install --client codex
cw mcp install --client cursor
cw mcp install --client generic-json --dry-run

# Antigravity plugin bundle
cw plugin install
```

All setup and installer writes are atomic with `.bak` backups and preserve symlink targets and existing file permissions.

## Daily Usage

```bash
# Run a build/test command with lossless pre-run checkpoint + failure linking
cw run -- cargo test --workspace

# Manage checkpoints and rollbacks safely
cw checkpoint "before-refactor"
cw checkpoint --list
cw rollback --dry-run
cw rollback <checkpoint-id-or-label>

# Inspect timeline, search memory, view stats, capsule & health
cw log --limit 20
cw log --kind failures --json
cw search "E0425" --since-hours 48
cw stats
cw capsule
cw doctor

# Opt-in local semantic search (loopback Ollama only, 100% offline, fail-open to FTS5)
cw index --model nomic-embed-text
cw search "sqlite write contention" --semantic
```

To enable hybrid FTS5 + semantic RRF search automatically in both `cw search` and MCP `search_causal_memory`, add to `<data_dir>/config.toml` (or set `CW_SEMANTIC_ENABLED=true`):

```toml
[semantic]
enabled = true
ollama_url = "http://127.0.0.1:11434"
model = "nomic-embed-text"
timeout_ms = 1500
```

*(Only loopback `http://127.0.0.1`, `localhost`, or `[::1]` URLs are accepted; all text is redacted before embedding. Semantic results require cosine similarity `>= 0.20`. Note: `[semantic]` in `config.toml` requires ChronoWeave `v0.5.0+` — older `v0.4.x` releases enforce strict config validation and reject unknown sections.)*

```bash
# Pause, resume, or purge history
cw pause
cw resume
cw forget --last 1h
cw forget --path src/secrets_test.rs
```

To remove hooks (and optionally purge workspace data):

```bash
cw uninstall --client bash       # or powershell, zsh, fish, claude-code, antigravity, cursor
cw uninstall --client cursor --purge-data
```

## Security & Privacy

- **Local-only:** No network calls or telemetry; everything stays inside your local data directory (`CW_DATA_DIR` or platform user data dir).
- **Redaction before persistence:** Built-in `SecretRedactor` scrubs API keys, tokens, auth headers, and PEM blocks **before** storing command excerpts, error lines, prompts, or capsules (never truncating before redacting).
- **IPC isolation:**
  - **Windows:** Named Pipes enforce a User-Only SDDL (`reject_remote_clients(true)` + owner check).
  - **Linux/macOS:** Data directory and socket enforce `0700`/`0600` (without modifying `$HOME` itself), reject symlinks, and verify connecting client UID via `SO_PEERCRED`/`getpeereid`.
- **Safe config writes:** Atomic writes create temp and `.bak` files at mode `0600` using `O_CREAT | O_EXCL` (refusing dangling `.bak` symlinks) and preserve existing permissions and symlinks.

## Known Shell & Platform Notes

- **Bash (`set +o history` or subshells):** When shell history is disabled (`set +o history`), Bash cannot recover full pipelines/compound lines from `history 1`, so `$BASH_COMMAND` is recorded instead (the first simple command, e.g., `true` in `true | false`). Commands run inside subshells `( ... )` do not fire the parent shell's interactive `DEBUG` trap.
- **Bash `trap DEBUG` chaining & `PIPESTATUS`:** ChronoWeave chains pre-existing `DEBUG` traps automatically at prompt time, but replacing `trap ... DEBUG` manually *after* sourcing the ChronoWeave snippet disables capture until re-sourced. Downstream `PROMPT_COMMAND` hooks that inspect `$PIPESTATUS` may observe `__cw_precmd`'s status rather than the pipeline array.
- **Linux `inotify` watch limit:** Repositories exceeding `4096` watched subdirectories or the kernel `fs.inotify.max_user_watches` limit log a warning and automatically fall back to a 60-second periodic workspace rescan (`sudo sysctl -w fs.inotify.max_user_watches=524288` raises the kernel limit).

## License

MIT — see [NOTICE](NOTICE).
