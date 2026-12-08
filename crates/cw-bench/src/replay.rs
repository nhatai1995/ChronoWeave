//! Replay driver: pushes a corpus history plus seeded command noise through `cw-core`.
//!
//! [`Bench`] owns what outlives one workspace (store, simulated time, event count);
//! [`WorkspaceReplay`] owns one corpus clone and its session/segment state.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

use cw_core::checkpoint::CreateCheckpointReport;
use cw_core::graph::NewCommandRun;
use serde::Serialize;

use crate::corpus::{AppliedCommit, Corpus, SkipCounts};
use crate::episode::{EpisodeRunner, EpisodeTruth};
use crate::measure::{OpLatency, StorageSnapshot, DECILES};
use crate::noise::{self, Runner};
use crate::probe::{self, ProbeContext};
use crate::quality::QualityReport;
use crate::rng::{SimClock, SplitMix64};
use crate::safety::{self, ScratchDir, ScratchPath};
use crate::store::Store;
use crate::{gitcmd, BenchResult};

mod planted;

pub use planted::EpisodeSummary;

const SOURCE: &str = "claude-code";
const CLIENT: &str = "cw-bench";
/// Stay below the checkpoint entry cap (2 000) so every segment can be checkpointed.
const SEGMENT_DIRTY_CAP: usize = 1_500;
/// Also close a segment after this many commits, so real runs get several checkpoints.
const SEGMENT_MAX_COMMITS: usize = 100;
const COMMAND_PERCENT: u64 = 35;
/// Commands per noisy commit are uniform in 1..=2 (mean 1.5 = 3/2).
const COMMANDS_PER_NOISY_COMMIT_X2: u64 = 3;

#[derive(Debug, Clone)]
pub struct ReplayConfig {
    pub corpus_name: String,
    pub source: PathBuf,
    pub runner: Runner,
    pub seed: u64,
    pub target_events: u64,
    pub deadline: Option<Instant>,
    /// Raised by the Ctrl+C handler; the loop stops and partial results are still written.
    pub stop: Arc<AtomicBool>,
}

/// How many events of each origin were ingested (all `real_*` come from git history).
#[derive(Debug, Default, Clone, Serialize)]
pub struct EventMix {
    pub real_edit: u64,
    pub real_delete: u64,
    pub cmd_noise: u64,
    /// Revisions and commands of planted episodes (`planted`).
    pub planted: u64,
    pub unchanged_noop: u64,
    pub sessions: u64,
}

/// One run of commits between two simulated `git commit`s, closed by a checkpoint.
/// Commits are identified by index only: SHAs of a private corpus must not leave the run.
#[derive(Debug, Clone, Serialize)]
pub struct SegmentOutcome {
    pub first_commit: usize,
    pub last_commit: usize,
    pub checkpoint_id: i64,
    pub checkpoint_files: usize,
    pub checkpoint_skipped_files: usize,
    pub checkpoint_cap_exceeded: bool,
}

/// Per-corpus part of the results (`corpora[]`).
#[derive(Debug, Clone, Serialize)]
pub struct CorpusOutcome {
    pub corpus: String,
    pub source_head_fingerprint: String,
    pub commits_total: usize,
    pub commits_replayed: usize,
    pub events: u64,
    pub mix: EventMix,
    pub skipped: SkipCounts,
    pub segments: Vec<SegmentOutcome>,
    pub episodes: EpisodeSummary,
    pub quality: QualityReport,
}

/// Whole-store results; deciles are tenths of `planned_events` (D5).
#[derive(Debug, Clone, Serialize)]
pub struct ReplayOutcome {
    pub events: u64,
    pub estimated_events: u64,
    pub planned_events: u64,
    pub stopped_reason: String,
    pub event_stream_hash: String,
    pub db_row_counts: BTreeMap<String, u64>,
    pub storage: Vec<StorageSnapshot>,
    pub latency: BTreeMap<String, OpLatency>,
    pub corpora: Vec<CorpusOutcome>,
    /// Written to `ground_truth.json`, never into `results.json`.
    #[serde(skip)]
    pub ground_truth: Vec<EpisodeTruth>,
}

/// Simulated time, event count and decile boundaries for the whole run.
struct Progress {
    rng: SplitMix64,
    clock: SimClock,
    events: u64,
    planned: u64,
    next_snapshot: usize,
}

impl Progress {
    fn new(seed: u64) -> Self {
        let mut rng = SplitMix64::new(seed);
        let clock = SimClock::new(&mut rng);
        Self { rng, clock, events: 0, planned: 1, next_snapshot: 1 }
    }

    fn decile(&self) -> usize {
        usize::try_from(self.events * DECILES as u64 / self.planned.max(1)).map_or(DECILES - 1, |d| d.min(DECILES - 1))
    }

    /// Counts one event; returns the decile just completed when a boundary is crossed.
    fn count_event(&mut self) -> Option<usize> {
        self.events += 1;
        let threshold = self.planned * self.next_snapshot as u64 / DECILES as u64;
        if self.next_snapshot > DECILES || self.events < threshold {
            return None;
        }
        self.next_snapshot += 1;
        Some(self.next_snapshot - 2)
    }
}

/// State shared by every workspace replayed into one store.
pub struct Bench {
    cfg: ReplayConfig,
    store: Store,
    progress: Progress,
}

impl Bench {
    fn stopped(&self) -> bool {
        self.cfg.stop.load(Ordering::Relaxed)
    }

    fn record(&mut self, op: &str, started: Instant) {
        let decile = self.progress.decile();
        self.store.latency.record(op, decile, started.elapsed());
    }
}

/// Runs the whole replay inside `scratch` and returns the measurements.
pub fn run_replay(scratch: &ScratchDir, cfg: ReplayConfig) -> BenchResult<ReplayOutcome> {
    let data = scratch.subdir("data")?;
    let worktree = scratch.subdir("worktree")?;
    let progress = Progress::new(cfg.seed);
    let mut bench = Bench { store: Store::open(&data)?, progress, cfg };
    let mut ws = WorkspaceReplay::open(&mut bench, worktree, scratch.root())?;
    let estimated_events = ws.plan_episodes(&bench);
    bench.progress.planned = bench.cfg.target_events.min(estimated_events).max(1);
    let mut reason = drive(&mut bench, &mut ws)?;
    if reason != "interrupted" {
        match ws.finish_episodes(&mut bench) {
            Ok(()) => {}
            Err(_) if bench.stopped() => reason = "interrupted",
            Err(e) => return Err(e),
        }
    }
    // After Ctrl+C our git children are gone: skip the final checkpoint (it runs `git status`),
    // and a Ctrl+C that lands during it still ends as `interrupted` with partial results.
    if reason != "interrupted" {
        match ws.close_segment(&mut bench, None) {
            Ok(()) => {}
            Err(_) if bench.stopped() => reason = "interrupted",
            Err(e) => return Err(e),
        }
    }
    ws.final_snapshot(&mut bench)?;
    let mut corpus = ws.outcome();
    corpus.quality = ws.score_quality(&bench)?;
    let store = &bench.store;
    Ok(ReplayOutcome {
        events: bench.progress.events,
        estimated_events,
        planned_events: bench.progress.planned,
        stopped_reason: reason.to_string(),
        event_stream_hash: store.stream_hash(),
        db_row_counts: store.row_counts()?,
        storage: store.snapshots.clone(),
        latency: store.latency.summarize(),
        corpora: vec![corpus],
        ground_truth: ws.take_ground_truth(),
    })
}

fn drive(bench: &mut Bench, ws: &mut WorkspaceReplay) -> BenchResult<&'static str> {
    loop {
        if bench.progress.events >= bench.cfg.target_events {
            return Ok("target_reached");
        }
        if bench.cfg.deadline.is_some_and(|d| Instant::now() >= d) {
            return Ok("time_budget");
        }
        if bench.stopped() {
            return Ok("interrupted");
        }
        match ws.step(bench) {
            Ok(true) => {}
            Ok(false) => return Ok("history_exhausted"),
            // On Windows Ctrl+C also kills our git children; report that as an interruption.
            Err(_) if bench.stopped() => return Ok("interrupted"),
            Err(e) => return Err(e),
        }
    }
}

/// One corpus clone replayed as one ChronoWeave workspace.
pub struct WorkspaceReplay {
    corpus: Corpus,
    runner: Runner,
    scratch_root: PathBuf,
    workspace_id: i64,
    session_id: i64,
    next_index: usize,
    events: u64,
    mix: EventMix,
    dirty: HashSet<String>,
    /// Paths with a recorded revision: their next capture no longer spawns git for a baseline.
    recorded_paths: HashSet<String>,
    last_path: Option<String>,
    segment_first: usize,
    segments: Vec<SegmentOutcome>,
    /// Set by `plan_episodes` once the run size is known.
    episodes: Option<EpisodeRunner>,
}

/// Where a simulated command comes from (event mix and stream line).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CmdOrigin {
    Noise,
    Planted,
}

impl WorkspaceReplay {
    fn open(bench: &mut Bench, worktree: ScratchPath, scratch_root: &Path) -> BenchResult<Self> {
        let corpus = Corpus::open(&bench.cfg.corpus_name, &bench.cfg.source, worktree)?;
        let root = corpus.worktree.as_path().display().to_string();
        let now = bench.progress.clock.now_ms();
        let workspace_id = cw_core::db::register_workspace(&mut bench.store.conn, &root, None, now)?;
        let mut ws = Self {
            corpus, runner: bench.cfg.runner, scratch_root: scratch_root.to_path_buf(), workspace_id,
            session_id: 0, next_index: 1, events: 0, mix: EventMix::default(), dirty: HashSet::new(),
            recorded_paths: HashSet::new(), last_path: None, segment_first: 1, segments: Vec::new(), episodes: None,
        };
        ws.open_session(bench)?;
        Ok(ws)
    }

    /// D5: file changes in history plus the expected number of noise commands.
    fn estimated_real_events(&self) -> u64 {
        let totals = self.corpus.change_totals();
        totals.file_changes + totals.commits_with_writes * COMMAND_PERCENT * COMMANDS_PER_NOISY_COMMIT_X2 / 200
    }

    /// Applies and ingests the next commit; false once history is exhausted.
    fn step(&mut self, bench: &mut Bench) -> BenchResult<bool> {
        let started = Instant::now();
        let Some(applied) = self.corpus.materialize(self.next_index)? else {
            return Ok(false);
        };
        bench.record("git_apply_commit", started);
        self.next_index += 1;
        self.ingest_commit(bench, &applied)?;
        Ok(true)
    }

    fn agent_session(&self, progress: &Progress) -> String {
        format!("bench-{}-{}", self.corpus.name, progress.clock.session_index())
    }

    fn open_session(&mut self, bench: &mut Bench) -> BenchResult<()> {
        let agent_session = self.agent_session(&bench.progress);
        let now = bench.progress.clock.now_ms();
        let started = Instant::now();
        self.session_id = cw_core::graph::upsert_session(
            &mut bench.store.conn, self.workspace_id, Some(CLIENT), Some(&agent_session), None, now,
        )?;
        bench.record("upsert_session", started);
        self.mix.sessions += 1;
        Ok(())
    }

    fn tick(&mut self, bench: &mut Bench) -> BenchResult<()> {
        let progress = &mut bench.progress;
        if progress.clock.tick(&mut progress.rng) {
            self.open_session(bench)?;
        }
        Ok(())
    }

    fn ingest_commit(&mut self, bench: &mut Bench, applied: &AppliedCommit) -> BenchResult<()> {
        for path in &applied.written {
            self.capture(bench, path, false)?;
        }
        for path in &applied.deleted {
            self.capture(bench, path, true)?;
        }
        if let Some(touched) = applied.written.first() {
            self.maybe_run_commands(bench, touched)?;
        }
        self.run_episodes(bench, applied.written.first().map(String::as_str))?;
        let segment_commits = self.next_index - self.segment_first;
        if self.dirty.len() >= SEGMENT_DIRTY_CAP || segment_commits >= SEGMENT_MAX_COMMITS {
            self.close_segment(bench, Some(&applied.sha))?;
        }
        Ok(())
    }

    fn capture(&mut self, bench: &mut Bench, rel: &str, deleted: bool) -> BenchResult<()> {
        self.tick(bench)?;
        let root = self.corpus.worktree.as_path().to_path_buf();
        let content_hash = bench.store.track_content(&root.join(rel));
        let agent_session = self.agent_session(&bench.progress);
        let now = bench.progress.clock.now_ms();
        let first_touch = !self.recorded_paths.contains(rel);
        let started = Instant::now();
        let recorded = cw_core::graph::capture_file_revision(
            &mut bench.store.conn, &bench.store.cas, self.workspace_id, &root, Some(self.session_id), SOURCE,
            Some(&agent_session), rel, None, now,
        )?;
        let op = if first_touch { "capture_file_revision/first_touch" } else { "capture_file_revision/repeat" };
        bench.record(op, started);
        match (recorded.is_some(), deleted) {
            (false, _) => self.mix.unchanged_noop += 1,
            (true, false) => self.mix.real_edit += 1,
            (true, true) => self.mix.real_delete += 1,
        }
        if recorded.is_some() {
            self.recorded_paths.insert(rel.to_string());
        }
        let kind = if deleted { "delete" } else { "write" };
        bench.store.record_stream(&format!("{kind}|{now}|{rel}|{content_hash}\n"));
        self.dirty.insert(rel.to_string());
        self.last_path = Some(rel.to_string());
        self.after_event(bench)
    }

    fn maybe_run_commands(&mut self, bench: &mut Bench, touched: &str) -> BenchResult<()> {
        if !bench.progress.rng.chance(COMMAND_PERCENT) {
            return Ok(());
        }
        let count = bench.progress.rng.range(1, 2);
        for _ in 0..count {
            self.tick(bench)?;
            let cmd = noise::make_command(&mut bench.progress.rng, self.runner, touched);
            self.record_command(bench, &cmd, CmdOrigin::Noise)?;
        }
        Ok(())
    }

    fn record_command(&mut self, bench: &mut Bench, cmd: &noise::SimCommand, origin: CmdOrigin) -> BenchResult<i64> {
        let agent_session = self.agent_session(&bench.progress);
        let cwd = self.corpus.worktree.as_path().display().to_string();
        let started_at = bench.progress.clock.now_ms();
        let run = NewCommandRun {
            workspace_id: self.workspace_id, session_id: Some(self.session_id), source: SOURCE,
            agent_session_id: Some(&agent_session), shell_session_id: None, command_raw: &cmd.command,
            cwd: &cwd, exit_code: Some(cmd.exit_code), started_at, ended_at: Some(started_at + cmd.duration_ms),
            duration_ms: cmd.duration_ms, raw_output: &cmd.output,
        };
        let started = Instant::now();
        let recorded = cw_core::graph::record_command_run(&mut bench.store.conn, &run)?;
        bench.record("record_command_run", started);
        bench.progress.clock.advance(cmd.duration_ms);
        let tag = match origin {
            CmdOrigin::Noise => {
                self.mix.cmd_noise += 1;
                "cmd"
            }
            CmdOrigin::Planted => {
                self.mix.planted += 1;
                "pcmd"
            }
        };
        bench.store.record_stream(&format!("{tag}|{started_at}|{}|{}\n", cmd.command, cmd.exit_code));
        self.after_event(bench)?;
        Ok(recorded.id)
    }

    /// Counts the event; at each decile boundary measures storage and runs the read probes.
    fn after_event(&mut self, bench: &mut Bench) -> BenchResult<()> {
        self.events += 1;
        let Some(decile) = bench.progress.count_event() else {
            return Ok(());
        };
        bench.store.snapshot(bench.progress.events)?;
        self.probe(bench, decile)
    }

    fn probe(&self, bench: &mut Bench, decile: usize) -> BenchResult<()> {
        let Some(recent_path) = self.last_path.clone() else {
            return Ok(());
        };
        let ctx = ProbeContext { workspace_id: self.workspace_id, now_ms: bench.progress.clock.now_ms(), decile, recent_path };
        probe::run_probes(&mut bench.store, &ctx)
    }

    /// Storage + probes once more unless the last decile boundary already measured this state.
    fn final_snapshot(&self, bench: &mut Bench) -> BenchResult<()> {
        if bench.store.last_snapshot_events() == Some(bench.progress.events) {
            return Ok(());
        }
        bench.store.snapshot(bench.progress.events)?;
        self.probe(bench, bench.progress.decile())
    }

    /// Checkpoints the open segment, then (if `reset_to`) simulates its commit: HEAD/index jump there.
    fn close_segment(&mut self, bench: &mut Bench, reset_to: Option<&str>) -> BenchResult<()> {
        let Some(last_commit) = self.next_index.checked_sub(1).filter(|last| *last >= self.segment_first) else {
            return Ok(());
        };
        self.corpus.assert_clone()?;
        let report = self.checkpoint(bench)?;
        self.segments.push(SegmentOutcome {
            first_commit: self.segment_first,
            last_commit,
            checkpoint_id: report.id,
            checkpoint_files: report.file_count,
            checkpoint_skipped_files: report.skipped_files,
            checkpoint_cap_exceeded: report.cap_exceeded,
        });
        if let Some(sha) = reset_to {
            gitcmd::reset_mixed(&self.corpus.worktree, sha)?;
            self.dirty.clear();
        }
        self.segment_first = self.next_index;
        Ok(())
    }

    fn checkpoint(&self, bench: &mut Bench) -> BenchResult<CreateCheckpointReport> {
        let root = self.corpus.worktree.as_path();
        safety::check_checkpoint_root(&self.scratch_root, root, &bench.store.workspace_root(self.workspace_id)?)?;
        let now = bench.progress.clock.now_ms();
        let label = format!("bench-segment-{}", self.segments.len() + 1);
        let started = Instant::now();
        let store = &mut bench.store;
        let report = cw_core::checkpoint::create_checkpoint(&mut store.conn, &store.cas, self.workspace_id, root, &label, now)?;
        bench.record("create_checkpoint", started);
        bench.store.record_stream(&format!("ckpt|{now}|{}|{}\n", report.file_count, report.skipped_files));
        Ok(report)
    }

    fn outcome(&self) -> CorpusOutcome {
        CorpusOutcome {
            corpus: self.corpus.name.clone(),
            // A private repo's SHA identifies it; keep only a short one-way fingerprint.
            source_head_fingerprint: blake3::hash(self.corpus.source_head.as_bytes()).to_hex()[..16].to_string(),
            commits_total: self.corpus.commit_count(),
            commits_replayed: self.next_index - 1,
            events: self.events,
            mix: self.mix.clone(),
            skipped: self.corpus.skipped.clone(),
            segments: self.segments.clone(),
            episodes: self.episode_summary(),
            quality: QualityReport::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deciles_follow_planned_events() {
        let mut progress = Progress::new(1);
        progress.planned = 20;
        let crossed: Vec<usize> = (0..20).filter_map(|_| progress.count_event()).collect();
        assert_eq!(crossed, (0..DECILES).collect::<Vec<_>>());
        assert_eq!(progress.decile(), DECILES - 1);
        assert_eq!(progress.count_event(), None, "events past the plan stay in the last decile");
    }
}
