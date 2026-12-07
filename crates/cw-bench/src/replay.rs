//! Replay driver: pushes a corpus history plus seeded command noise through `cw-core`.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

use cw_core::cas::CasStore;
use cw_core::config::CwConfig;
use cw_core::graph::NewCommandRun;
use rusqlite::Connection;
use serde::Serialize;

use crate::corpus::{AppliedCommit, Corpus, SkipCounts};
use crate::measure::{self, LatencyRecorder, OpLatency, StorageSnapshot, DECILES};
use crate::noise::{self, Runner};
use crate::rng::{SimClock, SplitMix64};
use crate::safety::{ScratchDir, ScratchPath};
use crate::{gitcmd, BenchResult};

const SOURCE: &str = "claude-code";
const CLIENT: &str = "cw-bench";
/// Stay below the checkpoint entry cap (2 000) so a later slice can checkpoint every segment.
const SEGMENT_DIRTY_CAP: usize = 1_500;
const COMMAND_PERCENT: u64 = 35;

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
    pub unchanged_noop: u64,
    pub sessions: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ReplayOutcome {
    pub corpus: String,
    pub source_head_fingerprint: String,
    pub commits_total: usize,
    pub commits_replayed: usize,
    pub segments: u64,
    pub events: u64,
    pub stopped_reason: String,
    pub mix: EventMix,
    pub skipped: SkipCounts,
    pub event_stream_hash: String,
    pub db_row_counts: BTreeMap<String, u64>,
    pub storage: Vec<StorageSnapshot>,
    pub latency: BTreeMap<String, OpLatency>,
}

struct Driver {
    cfg: ReplayConfig,
    conn: Connection,
    cas: CasStore,
    corpus: Corpus,
    workspace_id: i64,
    session_id: i64,
    rng: SplitMix64,
    clock: SimClock,
    latency: LatencyRecorder,
    mix: EventMix,
    events: u64,
    stream: blake3::Hasher,
    seen_content: HashSet<[u8; 32]>,
    logical_unique_bytes: u64,
    max_file_bytes: usize,
    dirty: HashSet<String>,
    segments: u64,
    storage: Vec<StorageSnapshot>,
    next_snapshot: usize,
}

/// Runs the whole replay inside `scratch` and returns the measurements.
pub fn run_replay(scratch: &ScratchDir, cfg: ReplayConfig) -> BenchResult<ReplayOutcome> {
    let data = scratch.subdir("data")?;
    let worktree = scratch.subdir("worktree")?;
    let mut driver = Driver::open(cfg, &data, worktree)?;
    let commits_total = driver.corpus.commit_count();
    let mut index = 1;
    let stopped_reason = loop {
        if driver.events >= driver.cfg.target_events {
            break "target_reached";
        }
        if driver.cfg.deadline.is_some_and(|d| Instant::now() >= d) {
            break "time_budget";
        }
        if driver.cfg.stop.load(Ordering::Relaxed) {
            break "interrupted";
        }
        match driver.step(index) {
            Ok(true) => {}
            Ok(false) => break "history_exhausted",
            // On Windows Ctrl+C also kills our git children; report that as an interruption.
            Err(_) if driver.cfg.stop.load(Ordering::Relaxed) => break "interrupted",
            Err(e) => return Err(e),
        }
        index += 1;
    };
    driver.finish(stopped_reason, commits_total, index - 1)
}

impl Driver {
    fn open(cfg: ReplayConfig, data: &ScratchPath, worktree: ScratchPath) -> BenchResult<Self> {
        let corpus = Corpus::open(&cfg.corpus_name, &cfg.source, worktree)?;
        let mut conn = cw_core::db::open_db(&data.as_path().join("graph.db"))?;
        cw_core::db::init_db(&mut conn)?;
        let max_file_bytes = CwConfig::default().max_file_bytes;
        let cas = CasStore::new(data.as_path().join("objects"), max_file_bytes);
        let mut rng = SplitMix64::new(cfg.seed);
        let clock = SimClock::new(&mut rng);
        let root = corpus.worktree.as_path().display().to_string();
        let workspace_id = cw_core::db::register_workspace(&mut conn, &root, None, clock.now_ms())?;
        let mut driver = Self {
            cfg, conn, cas, corpus, workspace_id, session_id: 0, rng, clock,
            latency: LatencyRecorder::default(), mix: EventMix::default(), events: 0,
            stream: blake3::Hasher::new(), seen_content: HashSet::new(), logical_unique_bytes: 0,
            max_file_bytes, dirty: HashSet::new(), segments: 1, storage: Vec::new(), next_snapshot: 1,
        };
        driver.open_session()?;
        Ok(driver)
    }

    /// Applies and ingests commit `index`; false once history is exhausted.
    fn step(&mut self, index: usize) -> BenchResult<bool> {
        match self.corpus.apply(index)? {
            Some(applied) => self.ingest_commit(&applied).map(|()| true),
            None => Ok(false),
        }
    }

    fn decile(&self) -> usize {
        let target = self.cfg.target_events.max(1);
        usize::try_from(self.events * DECILES as u64 / target).unwrap_or(DECILES - 1)
    }

    fn open_session(&mut self) -> BenchResult<()> {
        let agent_session = format!("bench-{}-{}", self.cfg.corpus_name, self.clock.session_index());
        let started = Instant::now();
        self.session_id = cw_core::graph::upsert_session(
            &mut self.conn, self.workspace_id, Some(CLIENT), Some(&agent_session), None, self.clock.now_ms(),
        )?;
        self.latency.record("upsert_session", self.decile(), started.elapsed());
        self.mix.sessions += 1;
        Ok(())
    }

    fn tick(&mut self) -> BenchResult<()> {
        if self.clock.tick(&mut self.rng) {
            self.open_session()?;
        }
        Ok(())
    }

    fn ingest_commit(&mut self, applied: &AppliedCommit) -> BenchResult<()> {
        for path in &applied.written {
            self.capture(path, false)?;
        }
        for path in &applied.deleted {
            self.capture(path, true)?;
        }
        if let Some(touched) = applied.written.first().cloned() {
            self.maybe_run_commands(&touched)?;
        }
        self.maybe_close_segment(&applied.sha)
    }

    fn capture(&mut self, rel: &str, deleted: bool) -> BenchResult<()> {
        self.tick()?;
        let content_hash = self.track_content(rel)?;
        let agent_session = format!("bench-{}-{}", self.cfg.corpus_name, self.clock.session_index());
        let root = self.corpus.worktree.as_path().to_path_buf();
        let started = Instant::now();
        let recorded = cw_core::graph::capture_file_revision(
            &mut self.conn, &self.cas, self.workspace_id, &root, Some(self.session_id), SOURCE,
            Some(&agent_session), rel, None, self.clock.now_ms(),
        )?;
        self.latency.record("capture_file_revision", self.decile(), started.elapsed());
        match (recorded.is_some(), deleted) {
            (false, _) => self.mix.unchanged_noop += 1,
            (true, false) => self.mix.real_edit += 1,
            (true, true) => self.mix.real_delete += 1,
        }
        let kind = if deleted { "delete" } else { "write" };
        self.stream.update(format!("{kind}|{}|{rel}|{content_hash}\n", self.clock.now_ms()).as_bytes());
        self.dirty.insert(rel.to_string());
        self.count_event()
    }

    /// Hashes the file as written (or `-` if absent) and tracks unique logical bytes for CAS ratios.
    fn track_content(&mut self, rel: &str) -> BenchResult<String> {
        let path = self.corpus.worktree.as_path().join(rel);
        let Ok(bytes) = fs::read(&path) else {
            return Ok("-".to_string());
        };
        let hash = blake3::hash(&bytes);
        if bytes.len() <= self.max_file_bytes && self.seen_content.insert(*hash.as_bytes()) {
            self.logical_unique_bytes += bytes.len() as u64;
        }
        Ok(hash.to_hex().to_string())
    }

    fn maybe_run_commands(&mut self, touched: &str) -> BenchResult<()> {
        if !self.rng.chance(COMMAND_PERCENT) {
            return Ok(());
        }
        let count = self.rng.range(1, 2);
        for _ in 0..count {
            self.tick()?;
            let cmd = noise::make_command(&mut self.rng, self.cfg.runner, touched);
            self.record_command(&cmd)?;
        }
        Ok(())
    }

    fn record_command(&mut self, cmd: &noise::NoiseCommand) -> BenchResult<()> {
        let agent_session = format!("bench-{}-{}", self.cfg.corpus_name, self.clock.session_index());
        let cwd = self.corpus.worktree.as_path().display().to_string();
        let started_at = self.clock.now_ms();
        let run = NewCommandRun {
            workspace_id: self.workspace_id, session_id: Some(self.session_id), source: SOURCE,
            agent_session_id: Some(&agent_session), shell_session_id: None, command_raw: &cmd.command,
            cwd: &cwd, exit_code: Some(cmd.exit_code), started_at, ended_at: Some(started_at + cmd.duration_ms),
            duration_ms: cmd.duration_ms, raw_output: &cmd.output,
        };
        let started = Instant::now();
        cw_core::graph::record_command_run(&mut self.conn, &run)?;
        self.latency.record("record_command_run", self.decile(), started.elapsed());
        self.clock.advance(cmd.duration_ms);
        self.mix.cmd_noise += 1;
        self.stream.update(format!("cmd|{started_at}|{}|{}\n", cmd.command, cmd.exit_code).as_bytes());
        self.count_event()
    }

    fn count_event(&mut self) -> BenchResult<()> {
        self.events += 1;
        let threshold = self.cfg.target_events * self.next_snapshot as u64 / DECILES as u64;
        if self.next_snapshot <= DECILES && self.events >= threshold {
            self.take_snapshot()?;
            self.next_snapshot += 1;
        }
        Ok(())
    }

    fn take_snapshot(&mut self) -> BenchResult<()> {
        let counts = measure::DriverCounts { events: self.events, logical_unique_bytes: self.logical_unique_bytes };
        let snap = measure::snapshot(&self.conn, &self.cas, counts)?;
        self.storage.push(snap);
        Ok(())
    }

    /// Simulates a commit once the dirty set nears the checkpoint cap: HEAD/index jump to `sha`.
    fn maybe_close_segment(&mut self, sha: &str) -> BenchResult<()> {
        if self.dirty.len() < SEGMENT_DIRTY_CAP {
            return Ok(());
        }
        gitcmd::reset_mixed(&self.corpus.worktree, sha)?;
        self.dirty.clear();
        self.segments += 1;
        Ok(())
    }

    fn finish(mut self, reason: &str, commits_total: usize, commits_replayed: usize) -> BenchResult<ReplayOutcome> {
        if self.storage.last().map(|s| s.events) != Some(self.events) {
            self.take_snapshot()?;
        }
        Ok(ReplayOutcome {
            corpus: self.cfg.corpus_name.clone(),
            // A private repo's SHA identifies it; keep only a short one-way fingerprint.
            source_head_fingerprint: blake3::hash(self.corpus.source_head.as_bytes()).to_hex()[..16].to_string(),
            commits_total,
            commits_replayed,
            segments: self.segments,
            events: self.events,
            stopped_reason: reason.to_string(),
            mix: self.mix.clone(),
            skipped: self.corpus.skipped.clone(),
            event_stream_hash: self.stream.finalize().to_hex().to_string(),
            db_row_counts: measure::db_row_counts(&self.conn)?,
            storage: self.storage.clone(),
            latency: self.latency.summarize(),
        })
    }
}
