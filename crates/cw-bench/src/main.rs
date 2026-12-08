//! `cw-bench run`: deterministic engine benchmark. Exit 0 ok, 1 failure, 2 bad usage.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use clap::{Parser, Subcommand};
use cw_bench::noise::Runner;
use cw_bench::replay::{run_replay, ReplayConfig};
use cw_bench::report::{write_report, RunMeta, RunReport};
use cw_bench::safety::{self, Guard, ScratchDir};
use cw_bench::{gitcmd, BenchError, BenchResult, Tier};

#[derive(Parser)]
#[command(name = "cw-bench", about = "Deterministic, LLM-free ChronoWeave engine benchmark")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Replays a corpus history into a temp data dir and writes results.json + summary.md.
    Run(RunArgs),
}

#[derive(clap::Args)]
struct RunArgs {
    /// smoke (~1e4 events) | quick (~1e5) | full (~1e6)
    #[arg(long, default_value = "smoke")]
    tier: String,
    /// Corpus to replay (slice 1 supports `rydex`).
    #[arg(long, default_value = "rydex")]
    corpus: String,
    /// Local Rydex repo (read-only; cloned without hardlinks).
    #[arg(long)]
    rydex_path: PathBuf,
    #[arg(long, default_value_t = 1)]
    seed: u64,
    /// New or empty output dir; inside this repo it must be git-ignored.
    #[arg(long)]
    out: PathBuf,
    /// Override the tier's target event count.
    #[arg(long)]
    target_events: Option<u64>,
    /// Stop early (partial results are still written) after this many minutes.
    #[arg(long)]
    max_minutes: Option<u64>,
    /// Parent dir for the scratch data (default: OS temp dir).
    #[arg(long)]
    temp_base: Option<PathBuf>,
    /// Keep the scratch dir for debugging instead of deleting it.
    #[arg(long)]
    keep_temp: bool,
}

fn main() -> ExitCode {
    // Before anything spawns git (including the guard's check-ignore): drop inherited GIT_*.
    safety::apply_git_environment(&[]);
    let Cli { command: Command::Run(args) } = Cli::parse();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(BenchError::Usage(msg)) => {
            eprintln!("cw-bench: {msg}");
            ExitCode::from(2)
        }
        Err(e) => {
            eprintln!("cw-bench: {e}");
            ExitCode::FAILURE
        }
    }
}

fn chronoweave_root() -> BenchResult<PathBuf> {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    manifest
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .ok_or_else(|| BenchError::Unsafe("cannot locate the ChronoWeave repo root".into()))
}

fn run(args: &RunArgs) -> BenchResult<()> {
    let tier = Tier::parse(&args.tier)?;
    if args.corpus != "rydex" {
        return Err(BenchError::Usage(format!("corpus `{}` is not available yet (slice 1 supports rydex)", args.corpus)));
    }
    // A plain `.git` dir only: worktrees/submodules (`.git` file) would leave the main checkout unguarded.
    if !args.rydex_path.join(".git").is_dir() {
        return Err(BenchError::Usage(format!("{} is not a git repo with a .git directory", args.rydex_path.display())));
    }
    // Check and use the same canonical path (the clone runs with a different cwd).
    let source = safety::canonicalize_lenient(&args.rydex_path)?;
    let roots = safety::protected_roots(std::slice::from_ref(&source), &chronoweave_root()?)?;
    let guard = Guard::new(roots);
    let out = guard.check_out(&args.out, &|repo, path| gitcmd::is_ignored(repo, path))?;
    safety::prepare_out_dir(&out)?;
    let result = run_claimed(&RunContext { args, tier, source: &source, out: &out }, &guard);
    if result.is_err() {
        // A failed run wrote no results: drop our claim so the same --out can be reused.
        safety::release_out_claim(&out);
    }
    result
}

/// Everything a run needs once the output dir is claimed.
struct RunContext<'a> {
    args: &'a RunArgs,
    tier: Tier,
    source: &'a Path,
    out: &'a Path,
}

fn run_claimed(ctx: &RunContext<'_>, guard: &Guard) -> BenchResult<()> {
    let base = ctx.args.temp_base.clone().unwrap_or_else(std::env::temp_dir);
    let scratch = ScratchDir::create(&base, guard)?;
    eprintln!("cw-bench: scratch dir {}", scratch.root().display());
    let result = run_in_scratch(ctx, &scratch);
    if let Err(cleanup_err) = finish_scratch(scratch, ctx.args.keep_temp) {
        eprintln!("cw-bench: cleanup failed: {cleanup_err}");
        // Keep the run's own error if it failed; otherwise surface the cleanup failure.
        return result.and(Err(cleanup_err));
    }
    result
}

fn run_in_scratch(ctx: &RunContext<'_>, scratch: &ScratchDir) -> BenchResult<()> {
    let hooks = scratch.subdir("no-hooks")?;
    safety::apply_git_environment(&safety::git_environment(scratch.root(), hooks.as_path()));
    // Registered only after the environment is final: the handler runs on its own thread.
    let stop = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stop);
    ctrlc::set_handler(move || flag.store(true, Ordering::Relaxed))
        .map_err(|e| BenchError::Usage(format!("cannot install Ctrl+C handler: {e}")))?;
    let args = ctx.args;
    let target_events = args.target_events.unwrap_or_else(|| ctx.tier.target_events());
    let started = Instant::now();
    let cfg = ReplayConfig {
        corpus_name: args.corpus.clone(),
        source: ctx.source.to_path_buf(),
        runner: Runner::Npm,
        seed: args.seed,
        target_events,
        deadline: args.max_minutes.map(|m| started + Duration::from_secs(m * 60)),
        stop,
    };
    let outcome = run_replay(scratch, cfg)?;
    let meta = RunMeta { tier: ctx.tier, seed: args.seed, target_events, wall_seconds: started.elapsed().as_secs_f64() };
    let report = RunReport::new(meta, outcome);
    write_report(ctx.out, &report)?;
    eprintln!("cw-bench: {} events ({}) -> {}", report.replay.events, report.replay.stopped_reason, ctx.out.display());
    Ok(())
}

fn finish_scratch(scratch: ScratchDir, keep: bool) -> BenchResult<()> {
    if keep {
        eprintln!("cw-bench: kept scratch dir {}", scratch.keep().display());
        return Ok(());
    }
    scratch.cleanup()
}
