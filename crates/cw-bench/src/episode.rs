//! Planted failure episodes with known ground truth (`planted` events, plan slice 3).
//!
//! An episode is: write H0 → failing command → attempt H1 → revert to H0 (burst A, one session),
//! then after 0–2 real commits: real fix H2 → same command passes (burst B). Variants break exactly
//! one heuristic on purpose (`expected_miss_by_design`). Nothing here touches disk or the DB:
//! the replay supplies an [`EpisodeSink`].

use std::collections::VecDeque;

use serde::Serialize;

use crate::noise::{Runner, SimCommand};
use crate::rng::SplitMix64;
use crate::{BenchError, BenchResult};

/// Separates the episode RNG stream from the replay stream for the same `--seed`.
const EPISODE_SALT: u64 = 0xC0DE_E915_0DE5_A17E;
/// One episode per this many planned events, within the bounds below.
const EVENTS_PER_EPISODE_SLOT: u64 = 150;
const MIN_EPISODES: u64 = 20;
const MAX_EPISODES: u64 = 2_000;
/// Events one episode adds: four revisions and two commands.
pub const EVENTS_PER_EPISODE: u64 = 6;
const SECOND_MS: i64 = 1_000;
/// Past cw-core's 15-minute `EDITED_BEFORE` window.
const LONG_GAP_MS: i64 = 20 * 60 * SECOND_MS;
const MAX_INTERLEAVED_COMMITS: u64 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Variant {
    ExpectedHit,
    /// Revert lands in a new session: `REVERTED` is session-scoped.
    CrossSession,
    /// Revert differs from H0 by one byte: `REVERTED` needs an exact hash.
    NearRevert,
    /// Passing command adds a flag: `FIXED_BY` needs the same fingerprint.
    FingerprintDrift,
    /// Failing command runs > 15 min after H0: outside the `EDITED_BEFORE` window.
    LongGap,
}

impl Variant {
    fn pick(rng: &mut SplitMix64) -> Self {
        match rng.range(0, 99) {
            0..=59 => Self::ExpectedHit,
            60..=69 => Self::CrossSession,
            70..=79 => Self::NearRevert,
            80..=89 => Self::FingerprintDrift,
            _ => Self::LongGap,
        }
    }

    /// Same text as the serialized form.
    pub fn name(self) -> &'static str {
        match self {
            Self::ExpectedHit => "expected_hit",
            Self::CrossSession => "cross_session",
            Self::NearRevert => "near_revert",
            Self::FingerprintDrift => "fingerprint_drift",
            Self::LongGap => "long_gap",
        }
    }

    /// Which edges cw-core is expected to build (true) or to miss by design (false).
    pub fn expected(self) -> ExpectedEdges {
        ExpectedEdges {
            reverted: !matches!(self, Self::CrossSession | Self::NearRevert),
            fixed_by: self != Self::FingerprintDrift,
            edited_before: self != Self::LongGap,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ExpectedEdges {
    pub reverted: bool,
    pub fixed_by: bool,
    pub edited_before: bool,
}

/// Everything an episode writes and runs, fixed before it starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EpisodeSpec {
    pub id: u32,
    pub variant: Variant,
    pub rel_path: String,
    /// Top-level dir of `rel_path` (`"root"` at the repo root); also part of the test command.
    pub scope: String,
    pub file_stem: String,
    pub unique_token: String,
    pub h0: String,
    pub h1: String,
    pub revert: String,
    pub h2: String,
    pub fail: SimCommand,
    pub pass: SimCommand,
    /// Gaps (ms) before each step: h0, fail, h1, revert, h2, pass. A capture must never share the
    /// next command's `started_at`: cw-core would link it as `PRODUCED_BY` and drop it from
    /// `EDITED_BEFORE`/`FIXED_BY`.
    pub gaps_ms: [i64; 6],
    pub interleaved_commits: u64,
}

/// Who and where an episode is: its id, the corpus runner, and a path a real commit just wrote.
#[derive(Debug, Clone, Copy)]
pub struct SpecInput<'a> {
    pub id: u32,
    pub runner: Runner,
    pub touched: &'a str,
}

/// Builds an episode next to `touched`, in its top-level dir.
pub fn make_spec(rng: &mut SplitMix64, input: &SpecInput<'_>) -> EpisodeSpec {
    let variant = Variant::pick(rng);
    let (scope, dir_prefix) = match input.touched.split_once('/') {
        Some((top, _)) => (top.to_string(), format!("{top}/")),
        None => ("root".to_string(), String::new()),
    };
    let ext = match input.runner {
        Runner::Cargo => "rs",
        Runner::Npm => "ts",
    };
    let file_stem = format!("__cwb_ep{}", input.id);
    let rel_path = format!("{dir_prefix}{file_stem}.{ext}");
    let unique_token = format!("cwbtok{:012x}", rng.next_u64() & 0xFFFF_FFFF_FFFF);
    let [h0, h1, revert, h2] = make_texts(rng, input.id, variant);
    let (fail, pass) = make_commands(rng, &CommandInput { input, variant, scope: &scope, rel_path: &rel_path, token: &unique_token });
    let mut gaps_ms = [0i64; 6];
    for gap in &mut gaps_ms {
        *gap = rng.range(5, 120) as i64 * SECOND_MS;
    }
    if variant == Variant::LongGap {
        gaps_ms[1] += LONG_GAP_MS;
    }
    EpisodeSpec {
        id: input.id,
        variant,
        rel_path,
        scope,
        file_stem,
        unique_token,
        h0,
        h1,
        revert,
        h2,
        fail,
        pass,
        gaps_ms,
        interleaved_commits: rng.range(0, MAX_INTERLEAVED_COMMITS),
    }
}

/// H0, H1 (attempt), the revert (H0, or H0 plus one byte for `NearRevert`) and H2 (fix).
fn make_texts(rng: &mut SplitMix64, id: u32, variant: Variant) -> [String; 4] {
    let body = |value: u64, note: &str| format!("// cw-bench planted episode {id}: {note}\nconst EP{id}_VALUE: u32 = {value};\n");
    let h0 = body(rng.range(1, 999), "base");
    let h1 = body(rng.range(1_000, 1_999), "attempt");
    let h2 = body(rng.range(2_000, 2_999), "fix");
    let revert = if variant == Variant::NearRevert { format!("{h0} ") } else { h0.clone() };
    [h0, h1, revert, h2]
}

struct CommandInput<'a> {
    input: &'a SpecInput<'a>,
    variant: Variant,
    scope: &'a str,
    rel_path: &'a str,
    token: &'a str,
}

/// The failing command and its pass (with an extra flag for `FingerprintDrift`).
fn make_commands(rng: &mut SplitMix64, c: &CommandInput<'_>) -> (SimCommand, SimCommand) {
    let (id, runner, scope) = (c.input.id, c.input.runner, c.scope);
    let command = match runner {
        Runner::Cargo => format!("cargo test -p {scope} ep{id}"),
        Runner::Npm => format!("npm test -- {scope} ep{id}"),
    };
    let pass_command = if c.variant == Variant::FingerprintDrift { format!("{command} --release") } else { command.clone() };
    let line = rng.range(1, 400);
    let fail = SimCommand {
        command,
        exit_code: 1,
        duration_ms: rng.range(300, 60_000) as i64,
        output: failing_output(runner, c.rel_path, line, c.token),
    };
    let pass = SimCommand {
        command: pass_command,
        exit_code: 0,
        duration_ms: rng.range(300, 60_000) as i64,
        output: passing_output(runner, c.rel_path),
    };
    (fail, pass)
}

/// Same error shapes as `cmd_noise`, so generic queries compete with noise failures.
fn failing_output(runner: Runner, path: &str, line: u64, token: &str) -> String {
    match runner {
        Runner::Cargo => format!(
            "error[E0308]: mismatched types\n --> {path}:{line}:9\nnote: {token}\ntest result: FAILED. 1 failed\n"
        ),
        Runner::Npm => format!(
            "FAIL {path}\n  AssertionError: expected true to be false ({token})\n    at {path}:{line}:5\n"
        ),
    }
}

fn passing_output(runner: Runner, path: &str) -> String {
    match runner {
        Runner::Cargo => "test result: ok. 1 passed; 0 failed\n".to_string(),
        Runner::Npm => format!("PASS {path}\n"),
    }
}

/// What the replay must do for an episode; implemented over the real store and in tests.
pub trait EpisodeSink {
    /// Writes `bytes` at `rel` and captures it; `None` when cw-core records nothing.
    fn capture_planted(&mut self, rel: &str, bytes: &str) -> BenchResult<Option<i64>>;
    /// Deletes a finished episode's file without capturing it, so later checkpoints stay bounded.
    fn remove_planted(&mut self, rel: &str) -> BenchResult<()>;
    fn run_planted(&mut self, cmd: &SimCommand) -> BenchResult<i64>;
    fn advance(&mut self, ms: i64);
    fn break_session(&mut self) -> BenchResult<()>;
}

/// Ground truth for one completed episode: ids are deterministic for a seed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EpisodeTruth {
    pub id: u32,
    pub variant: Variant,
    pub start_commit: usize,
    pub expected: ExpectedEdges,
    pub rel_path: String,
    pub scope: String,
    pub file_stem: String,
    pub unique_token: String,
    pub h0_rev: i64,
    pub h1_rev: i64,
    pub revert_rev: i64,
    pub h2_rev: i64,
    pub fail_cmd: i64,
    pub pass_cmd: i64,
}

/// Burst A done, waiting for `wait_commits` real commits before burst B.
#[derive(Debug, Clone)]
struct Active {
    spec: EpisodeSpec,
    start_commit: usize,
    wait_commits: u64,
    h0_rev: i64,
    h1_rev: i64,
    revert_rev: i64,
    fail_cmd: i64,
}

/// How many episodes to run and over how many commits to spread their starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EpisodePlan {
    pub count: u64,
    pub commits: u64,
}

/// Schedules episodes over the replayed commits and runs at most one at a time.
#[derive(Debug)]
pub struct EpisodeRunner {
    rng: SplitMix64,
    runner: Runner,
    pending: VecDeque<usize>,
    active: Option<Active>,
    next_id: u32,
    pub planned: u64,
    pub truths: Vec<EpisodeTruth>,
    pub skipped_unrecorded: u64,
}

/// How many episodes fit: one per 150 planned events, bounded, and at most one per three writing commits
/// (an episode spans its start commit plus up to two interleaved ones).
pub fn episode_count(planned_real_events: u64, writing_commits: u64) -> u64 {
    (planned_real_events / EVENTS_PER_EPISODE_SLOT).clamp(MIN_EPISODES, MAX_EPISODES).min(writing_commits / 3)
}

impl EpisodeRunner {
    /// Spreads `plan.count` episode starts evenly over commits `1..=plan.commits`.
    pub fn new(seed: u64, runner: Runner, plan: EpisodePlan) -> Self {
        let (count, span) = (plan.count, plan.commits.max(1));
        let pending = (0..count).map(|i| (1 + i * span / count.max(1)) as usize).collect();
        Self {
            rng: SplitMix64::new(seed ^ EPISODE_SALT),
            runner,
            pending,
            active: None,
            next_id: 0,
            planned: count,
            truths: Vec::new(),
            skipped_unrecorded: 0,
        }
    }

    /// Called after real commit `commit` was ingested; `touched` is a path it wrote, if any.
    pub fn after_commit(&mut self, sink: &mut dyn EpisodeSink, commit: usize, touched: Option<&str>) -> BenchResult<()> {
        if let Some(active) = self.active.as_mut() {
            active.wait_commits = active.wait_commits.saturating_sub(1);
            if active.wait_commits > 0 {
                return Ok(());
            }
            return self.finish(sink);
        }
        let (Some(&due), Some(touched)) = (self.pending.front(), touched) else {
            return Ok(());
        };
        if due > commit {
            return Ok(());
        }
        self.pending.pop_front();
        self.start(sink, commit, touched)
    }

    /// Completes an episode still waiting for burst B (end of history or target reached).
    pub fn finish_active(&mut self, sink: &mut dyn EpisodeSink) -> BenchResult<()> {
        if self.active.is_some() {
            self.finish(sink)?;
        }
        Ok(())
    }

    fn start(&mut self, sink: &mut dyn EpisodeSink, commit: usize, touched: &str) -> BenchResult<()> {
        let spec = make_spec(&mut self.rng, &SpecInput { id: self.next_id, runner: self.runner, touched });
        self.next_id += 1;
        sink.advance(spec.gaps_ms[0]);
        let Some(h0_rev) = sink.capture_planted(&spec.rel_path, &spec.h0)? else {
            self.skipped_unrecorded += 1;
            return sink.remove_planted(&spec.rel_path);
        };
        sink.advance(spec.gaps_ms[1]);
        let fail_cmd = sink.run_planted(&spec.fail)?;
        sink.advance(spec.gaps_ms[2]);
        let h1_rev = recorded(sink.capture_planted(&spec.rel_path, &spec.h1)?, &spec, "h1")?;
        sink.advance(spec.gaps_ms[3]);
        if spec.variant == Variant::CrossSession {
            sink.break_session()?;
        }
        let revert_rev = recorded(sink.capture_planted(&spec.rel_path, &spec.revert)?, &spec, "revert")?;
        let wait_commits = spec.interleaved_commits;
        self.active = Some(Active { spec, start_commit: commit, wait_commits, h0_rev, h1_rev, revert_rev, fail_cmd });
        if wait_commits == 0 {
            self.finish(sink)?;
        }
        Ok(())
    }

    fn finish(&mut self, sink: &mut dyn EpisodeSink) -> BenchResult<()> {
        let Some(a) = self.active.take() else {
            return Ok(());
        };
        sink.advance(a.spec.gaps_ms[4]);
        let h2_rev = recorded(sink.capture_planted(&a.spec.rel_path, &a.spec.h2)?, &a.spec, "h2")?;
        sink.advance(a.spec.gaps_ms[5]);
        let pass_cmd = sink.run_planted(&a.spec.pass)?;
        sink.remove_planted(&a.spec.rel_path)?;
        self.truths.push(EpisodeTruth {
            id: a.spec.id,
            variant: a.spec.variant,
            start_commit: a.start_commit,
            expected: a.spec.variant.expected(),
            rel_path: a.spec.rel_path,
            scope: a.spec.scope,
            file_stem: a.spec.file_stem,
            unique_token: a.spec.unique_token,
            h0_rev: a.h0_rev,
            h1_rev: a.h1_rev,
            revert_rev: a.revert_rev,
            h2_rev,
            fail_cmd: a.fail_cmd,
            pass_cmd,
        });
        Ok(())
    }
}

/// After H0 was recorded every later step on the same path must be too.
fn recorded(rev: Option<i64>, spec: &EpisodeSpec, step: &str) -> BenchResult<i64> {
    rev.ok_or_else(|| BenchError::Invariant(format!("planted episode {} step {step} was not recorded", spec.id)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_seed_same_spec() {
        let input = SpecInput { id: 3, runner: Runner::Npm, touched: "src/app.ts" };
        let a = make_spec(&mut SplitMix64::new(5), &input);
        let b = make_spec(&mut SplitMix64::new(5), &input);
        assert_eq!(a, b);
    }

    #[test]
    fn spec_contents_follow_the_variant() {
        let mut rng = SplitMix64::new(11);
        let specs: Vec<EpisodeSpec> = (0..400).map(|id| make_spec(&mut rng, &SpecInput { id, runner: Runner::Cargo, touched: "crates/x/lib.rs" })).collect();
        for s in &specs {
            assert!(s.h0 != s.h1 && s.h1 != s.h2 && s.h0 != s.h2, "episode {}", s.id);
            assert_eq!(s.rel_path, format!("crates/__cwb_ep{}.rs", s.id));
            assert_eq!(s.scope, "crates");
            assert!(s.fail.output.contains(&s.unique_token) && s.fail.output.contains(&s.rel_path));
            match s.variant {
                Variant::NearRevert => assert_eq!(s.revert.len(), s.h0.len() + 1),
                _ => assert_eq!(s.revert, s.h0),
            }
            assert_eq!(s.pass.command == s.fail.command, s.variant != Variant::FingerprintDrift);
            assert_eq!(s.gaps_ms[1] > LONG_GAP_MS, s.variant == Variant::LongGap);
        }
        let hits = specs.iter().filter(|s| s.variant == Variant::ExpectedHit).count();
        assert!((200..280).contains(&hits), "about 60% expected_hit, got {hits}");
    }

    #[test]
    fn root_level_touch_plants_at_root() {
        let s = make_spec(&mut SplitMix64::new(1), &SpecInput { id: 0, runner: Runner::Npm, touched: "package.json" });
        assert_eq!(s.rel_path, "__cwb_ep0.ts");
        assert_eq!(s.scope, "root");
        assert!(s.fail.command.starts_with("npm test -- root ep0"));
    }

    #[test]
    fn episode_count_is_bounded_by_writing_commits() {
        assert_eq!(episode_count(5_000, 500), 33);
        assert_eq!(episode_count(100, 500), MIN_EPISODES);
        assert_eq!(episode_count(5_000, 7), 2);
        assert_eq!(episode_count(10_000_000, 1_000_000), MAX_EPISODES);
    }

    #[test]
    fn starts_are_spread_over_commits() {
        let runner = EpisodeRunner::new(1, Runner::Cargo, EpisodePlan { count: 4, commits: 100 });
        assert_eq!(runner.pending.iter().copied().collect::<Vec<_>>(), vec![1, 26, 51, 76]);
    }
}
