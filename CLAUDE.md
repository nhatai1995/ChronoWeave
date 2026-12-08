# ChronoWeave

Rust workspace (`crates/cw-core`, `cw-cli`, `cw-mcp`, `cw-bench`): local causal-memory engine for coding agents.

## Commands
- install: n/a (cargo fetches on build)
- lint: `cargo clippy --workspace --all-targets -- -D warnings`
- typecheck: covered by lint (`cargo clippy` type-checks every target)
- test: `cargo test --workspace --no-fail-fast`
- build: `cargo build --workspace --bins` and `cargo build --release --workspace`
- msrv: `cargo check --workspace --all-targets` on toolchain 1.89.0 (CI job `msrv`)
- bench (smoke): `cargo run -p cw-bench --release -- run --tier smoke --rydex-path <path> --seed 1 --out eval/engine_bench/runs/<name>`
- deploy-preview / deploy-production / smoke-test / rollback / migrate: n/a — a desktop CLI, not a hosted service. A user-facing release is a `v*` tag (`.github/workflows/release.yml`) and only on the user's request.

## Notes
- Default branch `master`; CI = `.github/workflows/ci.yml` (Windows, Ubuntu, macOS + MSRV).
- Engine-bench plan and decision ledger: `docs/changes/engine-bench/`.
