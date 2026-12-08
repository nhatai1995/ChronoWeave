//! Planted episodes pushed through the real cw-core (temp DB, no git replay): every variant must
//! produce exactly the edges its ground truth expects, and miss the one it breaks on purpose.

use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

use cw_bench::episode::{EpisodePlan, EpisodeRunner, EpisodeSink, EpisodeTruth, Variant};
use cw_bench::noise::{Runner, SimCommand};
use cw_bench::quality::{file_query, generic_phrase, Scorer};
use cw_bench::BenchResult;
use cw_core::cas::CasStore;
use cw_core::config::CwConfig;
use cw_core::graph::NewCommandRun;
use rusqlite::Connection;

const START_MS: i64 = 1_767_225_600_000;
const HOUR_MS: i64 = 3_600_000;

struct DbSink {
    conn: Connection,
    cas: CasStore,
    root: PathBuf,
    workspace_id: i64,
    session_id: i64,
    sessions: u32,
    now_ms: i64,
}

impl DbSink {
    fn open(base: &std::path::Path) -> Self {
        let root = base.join("ws");
        fs::create_dir_all(&root).expect("mkdir");
        let status = Command::new("git").args(["init", "-q"]).current_dir(&root).status().expect("git init");
        assert!(status.success());
        let mut conn = cw_core::db::open_db(&base.join("graph.db")).expect("open db");
        cw_core::db::init_db(&mut conn).expect("init db");
        let cas = CasStore::new(base.join("objects"), CwConfig::default().max_file_bytes);
        let workspace_id = cw_core::db::register_workspace(&mut conn, &root.display().to_string(), None, START_MS).expect("ws");
        let mut sink = Self { conn, cas, root, workspace_id, session_id: 0, sessions: 0, now_ms: START_MS };
        sink.break_session().expect("session");
        sink
    }
}

impl EpisodeSink for DbSink {
    fn capture_planted(&mut self, rel: &str, bytes: &str) -> BenchResult<Option<i64>> {
        let full = self.root.join(rel);
        fs::create_dir_all(full.parent().expect("parent"))?;
        fs::write(&full, bytes)?;
        let agent = format!("test-{}", self.sessions);
        let rev = cw_core::graph::capture_file_revision(
            &mut self.conn, &self.cas, self.workspace_id, &self.root, Some(self.session_id), "claude-code",
            Some(&agent), rel, None, self.now_ms,
        )?;
        Ok(rev.map(|r| r.id))
    }

    fn remove_planted(&mut self, rel: &str) -> BenchResult<()> {
        fs::remove_file(self.root.join(rel))?;
        Ok(())
    }

    fn run_planted(&mut self, cmd: &SimCommand) -> BenchResult<i64> {
        let agent = format!("test-{}", self.sessions);
        let cwd = self.root.display().to_string();
        let run = NewCommandRun {
            workspace_id: self.workspace_id, session_id: Some(self.session_id), source: "claude-code",
            agent_session_id: Some(&agent), shell_session_id: None, command_raw: &cmd.command, cwd: &cwd,
            exit_code: Some(cmd.exit_code), started_at: self.now_ms, ended_at: Some(self.now_ms + cmd.duration_ms),
            duration_ms: cmd.duration_ms, raw_output: &cmd.output,
        };
        let recorded = cw_core::graph::record_command_run(&mut self.conn, &run)?;
        self.now_ms += cmd.duration_ms;
        Ok(recorded.id)
    }

    fn advance(&mut self, ms: i64) {
        self.now_ms += ms;
    }

    fn break_session(&mut self) -> BenchResult<()> {
        self.now_ms += HOUR_MS;
        self.sessions += 1;
        let agent = format!("test-{}", self.sessions);
        self.session_id =
            cw_core::graph::upsert_session(&mut self.conn, self.workspace_id, Some("cw-bench"), Some(&agent), None, self.now_ms)?;
        Ok(())
    }
}

#[test]
fn every_variant_builds_exactly_its_expected_edges() {
    let tmp = tempfile::tempdir().expect("tmp");
    let mut sink = DbSink::open(tmp.path());
    let mut runner = EpisodeRunner::new(42, Runner::Cargo, EpisodePlan { count: 40, commits: 120 });
    for commit in 1..=120 {
        sink.advance(60_000);
        runner.after_commit(&mut sink, commit, Some("src/main.rs")).expect("episode");
    }
    runner.finish_active(&mut sink).expect("finish");

    assert_eq!(runner.truths.len(), 40, "all scheduled episodes complete");
    assert_eq!(runner.skipped_unrecorded, 0);
    let variants: HashSet<_> = runner.truths.iter().map(|t| format!("{:?}", t.variant)).collect();
    assert_eq!(variants.len(), 5, "seed 42 covers all variants: {variants:?}");

    // Finished episodes leave no file behind, so later checkpoints do not grow with them.
    let leftovers: Vec<_> = fs::read_dir(sink.root.join("src")).map(|d| d.flatten().map(|e| e.file_name()).collect()).unwrap_or_default();
    assert!(leftovers.is_empty(), "planted files left behind: {leftovers:?}");

    let ws = sink.workspace_id;
    let scorer = Scorer { conn: &sink.conn, workspace_id: ws, runner: Runner::Cargo, now_ms: sink.now_ms };
    for t in &runner.truths {
        let reverted = scorer.has_edge(("file_rev", t.h1_rev), ("file_rev", t.revert_rev), "REVERTED").expect("q");
        let fixed_cmd = scorer.has_edge(("cmd", t.fail_cmd), ("cmd", t.pass_cmd), "FIXED_BY").expect("q");
        let fixed_rev = scorer.has_edge(("file_rev", t.h2_rev), ("cmd", t.fail_cmd), "FIXED_BY").expect("q");
        let edited = scorer.has_edge(("file_rev", t.h0_rev), ("cmd", t.fail_cmd), "EDITED_BEFORE").expect("q");
        let label = format!("episode {} {:?}", t.id, t.variant);
        assert_eq!(reverted, t.expected.reverted, "{label}: REVERTED");
        assert_eq!(fixed_cmd, t.expected.fixed_by, "{label}: FIXED_BY cmd");
        assert_eq!(fixed_rev, t.expected.fixed_by, "{label}: FIXED_BY rev");
        assert_eq!(edited, t.expected.edited_before, "{label}: EDITED_BEFORE");
        if t.variant == Variant::ExpectedHit {
            assert!(reverted && fixed_cmd && fixed_rev && edited, "{label}");
        }
    }

    // Without noise the scorer must see perfect recall and no surprises.
    let q = scorer.score(&runner.truths).expect("score");
    assert_eq!(q.episodes, 40);
    assert_eq!(q.unique.recall_at_1, 1.0, "unique tokens rank first");
    for (relation, e) in &q.edges {
        assert_eq!(e.recall, 1.0, "{relation}");
        assert_eq!(e.correctly_missed, e.miss_by_design, "{relation}");
        assert_eq!(e.unexpected_hit, 0, "{relation}");
        // The planted failure names its file, so the ideal link is always in the top tier.
        assert_eq!(e.top_tier_hit, 1.0, "{relation}");
        assert!(e.top_tier_precision >= e.mean_precision, "{relation}");
    }
    // Real edits before a failure rank below the planted file the failure names.
    assert_eq!(q.edges["EDITED_BEFORE"].top_tier_precision, 1.0);
    let fixed_rev = &q.edges["FIXED_BY_rev"];
    // Net diff: a true revert brings the file back to its pre-failure content, so it is no fixer.
    // A near revert (one byte off H0) is a real change and stays linked.
    let near_reverts = runner.truths.iter().filter(|t| t.variant == Variant::NearRevert && t.expected.fixed_by).count() as u64;
    assert!(near_reverts > 0, "fixture must cover near reverts");
    assert_eq!(fixed_rev.extras.get("revert_rev").copied().unwrap_or(0), near_reverts, "only near reverts stay linked as fixers");
    // Generic phrase is shared by every planted failure: recency ranking keeps only the newest 10.
    assert_eq!(q.generic.recall_at_10, 10.0 / 40.0);
    assert!(q.fail_resolved_by_other.is_empty());

    // Context probes only make sense if every term is indexed for the failing command.
    for t in &runner.truths {
        let content: String = sink
            .conn
            .query_row(
                "SELECT content FROM memory_fts WHERE workspace_id = ?1 AND entity_type = 'cmd' AND entity_id = ?2",
                rusqlite::params![ws, t.fail_cmd],
                |r| r.get(0),
            )
            .expect("fail cmd indexed");
        let file_name = t.rel_path.rsplit('/').next().expect("file name");
        for term in [generic_phrase(Runner::Cargo), file_name, t.scope.as_str()] {
            assert!(content.contains(term), "episode {}: {term:?} not indexed", t.id);
        }
    }
    // cw-core ANDs the query terms (they need not be contiguous). Each file name belongs to one
    // episode, so "phrase + file" finds every failure. All episodes here share scope "src", so
    // "phrase + scope" is no sharper than the bare phrase: same 10-slot ceiling, newest first.
    // (Trigram MATCH ignores terms shorter than 3 chars, e.g. a 2-char scope.)
    assert_eq!(q.generic_file.recall_at_10, 1.0);
    assert_eq!(q.generic_scope.recall_at_10, 10.0 / 40.0);
    for relation in ["FIXED_BY_cmd", "FIXED_BY_rev"] {
        let s = &q.fixed_by_excl_noise[relation];
        assert_eq!((s.excluded, s.recall), (0, 1.0), "{relation}: no noise, nothing excluded");
        assert_eq!(s.expected, q.edges[relation].expected, "{relation}");
    }
    assert_eq!(file_query(Runner::Cargo, "src/__cwb_ep1.rs"), "mismatched types __cwb_ep1.rs");
}

#[test]
fn noise_pass_with_a_prefix_fingerprint_steals_the_planted_failure() {
    let tmp = tempfile::tempdir().expect("tmp");
    let mut sink = DbSink::open(tmp.path());
    let cmd = |command: &str, exit_code: i32| SimCommand { command: command.into(), exit_code, duration_ms: 1_000, output: String::new() };
    let rel = "src/__cwb_ep0.rs";
    // Every step 30 s apart: a capture sharing a command's `started_at` would become PRODUCED_BY.
    let capture = |sink: &mut DbSink, bytes: &str| {
        sink.advance(30_000);
        sink.capture_planted(rel, bytes).expect("capture").expect("recorded")
    };
    let run = |sink: &mut DbSink, command: &str, exit_code: i32| {
        sink.advance(30_000);
        sink.run_planted(&cmd(command, exit_code)).expect("run")
    };
    let h0_rev = capture(&mut sink, "a\n");
    let fail_cmd = run(&mut sink, "cargo test -p src ep0", 1);
    let h1_rev = capture(&mut sink, "b\n");
    let revert_rev = capture(&mut sink, "a\n");
    run(&mut sink, "cargo test -p src", 0);
    let h2_rev = capture(&mut sink, "c\n");
    let pass_cmd = run(&mut sink, "cargo test -p src ep0", 0);
    let truth = EpisodeTruth {
        id: 0, variant: Variant::ExpectedHit, start_commit: 1, expected: Variant::ExpectedHit.expected(),
        rel_path: rel.into(), scope: "src".into(),
        file_stem: "__cwb_ep0".into(), unique_token: "cwbtokdeadbeef".into(),
        h0_rev, h1_rev, revert_rev, h2_rev, fail_cmd, pass_cmd,
    };

    let scorer = Scorer { conn: &sink.conn, workspace_id: sink.workspace_id, runner: Runner::Cargo, now_ms: sink.now_ms };
    let q = scorer.score(&[truth]).expect("score");

    assert_eq!(q.fail_resolved_by_other.get("noise").copied(), Some(1));
    assert_eq!(q.edges["FIXED_BY_cmd"].found, 0, "the real pass finds nothing left to fix");
    assert_eq!(q.edges["FIXED_BY_rev"].found, 0, "h2 came after the noise pass resolved the failure");
    assert_eq!(q.edges["REVERTED"].found, 1);
    for relation in ["FIXED_BY_cmd", "FIXED_BY_rev"] {
        let s = &q.fixed_by_excl_noise[relation];
        assert_eq!((s.expected, s.excluded, s.found), (0, 1, 0), "{relation}: the stolen episode is left out");
    }
}
