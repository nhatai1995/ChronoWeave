//! Glue between the replay and planted episodes: sizing, the sink over the real store, summary.

use std::collections::BTreeMap;
use std::time::Instant;

use serde::Serialize;

use super::{Bench, CmdOrigin, WorkspaceReplay, SOURCE};
use crate::episode::{self, EpisodePlan, EpisodeRunner, EpisodeSink, EpisodeTruth, EVENTS_PER_EPISODE};
use crate::noise::SimCommand;
use crate::quality::{QualityReport, Scorer};
use crate::BenchResult;

/// Per-corpus episode counts for `results.json` (ids and tokens stay in `ground_truth.json`).
#[derive(Debug, Clone, Default, Serialize)]
pub struct EpisodeSummary {
    pub planned: u64,
    pub completed: u64,
    /// Episodes whose first write cw-core did not record (ignored/denied path): dropped, not scored.
    pub skipped_unrecorded: u64,
    pub by_variant: BTreeMap<String, u64>,
}

/// Runs episode steps against the replay's own store, clock and session.
struct PlantedSink<'a> {
    ws: &'a mut WorkspaceReplay,
    bench: &'a mut Bench,
}

impl EpisodeSink for PlantedSink<'_> {
    fn capture_planted(&mut self, rel: &str, bytes: &str) -> BenchResult<Option<i64>> {
        if !self.ws.corpus.write_file(rel, bytes.as_bytes())? {
            return Ok(None);
        }
        let root = self.ws.corpus.worktree.as_path().to_path_buf();
        let content_hash = self.bench.store.track_content(&root.join(rel));
        let agent_session = self.ws.agent_session(&self.bench.progress);
        let now = self.bench.progress.clock.now_ms();
        let started = Instant::now();
        let store = &mut self.bench.store;
        let recorded = cw_core::graph::capture_file_revision(
            &mut store.conn, &store.cas, self.ws.workspace_id, &root, Some(self.ws.session_id), SOURCE,
            Some(&agent_session), rel, None, now,
        )?;
        self.bench.record("capture_file_revision/planted", started);
        self.bench.store.record_stream(&format!("planted|{now}|{rel}|{content_hash}\n"));
        let Some(rev) = recorded else {
            return Ok(None);
        };
        self.ws.mix.planted += 1;
        self.ws.after_event(self.bench)?;
        Ok(Some(rev.id))
    }

    fn remove_planted(&mut self, rel: &str) -> BenchResult<()> {
        self.ws.corpus.delete_file(rel)
    }

    fn run_planted(&mut self, cmd: &SimCommand) -> BenchResult<i64> {
        self.ws.record_command(self.bench, cmd, CmdOrigin::Planted)
    }

    fn advance(&mut self, ms: i64) {
        self.bench.progress.clock.advance(ms);
    }

    fn break_session(&mut self) -> BenchResult<()> {
        let progress = &mut self.bench.progress;
        progress.clock.break_session(&mut progress.rng);
        self.ws.open_session(self.bench)
    }
}

impl WorkspaceReplay {
    /// Sizes and schedules the episodes; returns the D5 estimate including their events.
    pub(super) fn plan_episodes(&mut self, bench: &Bench) -> u64 {
        let real = self.estimated_real_events().max(1);
        let planned_real = bench.cfg.target_events.min(real).max(1);
        // Only the share of history the target lets us replay can host episodes.
        let scale = |n: u64| n.saturating_mul(planned_real) / real;
        let count = episode::episode_count(planned_real, scale(self.corpus.change_totals().commits_with_writes));
        let commits = scale(self.corpus.commit_count() as u64);
        self.episodes = Some(EpisodeRunner::new(bench.cfg.seed, bench.cfg.runner, EpisodePlan { count, commits }));
        real + count * EVENTS_PER_EPISODE
    }

    /// Advances planted episodes after the real commit just ingested.
    pub(super) fn run_episodes(&mut self, bench: &mut Bench, touched: Option<&str>) -> BenchResult<()> {
        let Some(mut runner) = self.episodes.take() else {
            return Ok(());
        };
        let commit = self.next_index - 1;
        let result = runner.after_commit(&mut PlantedSink { ws: self, bench }, commit, touched);
        self.episodes = Some(runner);
        result
    }

    /// Completes an episode still waiting for its fix when the replay ends.
    pub(super) fn finish_episodes(&mut self, bench: &mut Bench) -> BenchResult<()> {
        let Some(mut runner) = self.episodes.take() else {
            return Ok(());
        };
        let result = runner.finish_active(&mut PlantedSink { ws: self, bench });
        self.episodes = Some(runner);
        result
    }

    pub(super) fn episode_summary(&self) -> EpisodeSummary {
        let Some(runner) = &self.episodes else {
            return EpisodeSummary::default();
        };
        let mut by_variant = BTreeMap::new();
        for truth in &runner.truths {
            *by_variant.entry(truth.variant.name().to_string()).or_insert(0) += 1;
        }
        EpisodeSummary {
            planned: runner.planned,
            completed: runner.truths.len() as u64,
            skipped_unrecorded: runner.skipped_unrecorded,
            by_variant,
        }
    }

    /// Scores completed episodes against the store (read-only).
    pub(super) fn score_quality(&self, bench: &Bench) -> BenchResult<QualityReport> {
        let Some(runner) = &self.episodes else {
            return Ok(QualityReport::default());
        };
        let scorer = Scorer {
            conn: &bench.store.conn,
            workspace_id: self.workspace_id,
            runner: self.runner,
            now_ms: bench.progress.clock.now_ms(),
        };
        scorer.score(&runner.truths)
    }

    pub(super) fn take_ground_truth(&mut self) -> Vec<EpisodeTruth> {
        self.episodes.as_mut().map(|r| std::mem::take(&mut r.truths)).unwrap_or_default()
    }
}
