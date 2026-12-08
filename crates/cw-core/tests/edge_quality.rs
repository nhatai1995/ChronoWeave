//! Which revisions become `FIXED_BY` / `EDITED_BEFORE` sources, and with what confidence.

use cw_core::db::{init_db, open_db, record_file_revision, register_workspace, NewFileRevision};
use cw_core::extractor::extract_mentioned_paths;
use cw_core::graph::{record_command_run, upsert_session, NewCommandRun, RecordedCommand};
use cw_core::query::linked_files_for_cmd;
use rusqlite::{params, Connection};
use tempfile::TempDir;

const T0: i64 = 5_000_000;

struct Fx {
    _dir: TempDir,
    conn: Connection,
    ws: i64,
    session: i64,
}

impl Fx {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let mut conn = open_db(&dir.path().join("graph.db")).unwrap();
        init_db(&mut conn).unwrap();
        let ws = register_workspace(&mut conn, "d:/repo/edges", Some("main"), 1000).unwrap();
        let session = upsert_session(&mut conn, ws, Some("claude-code"), Some("s1"), Some("main"), 1000).unwrap();
        Self { _dir: dir, conn, ws, session }
    }

    /// Records `path` going from `prev` to `new` content hashes at `T0 + at`.
    fn rev(&mut self, path: &str, hashes: (Option<&str>, Option<&str>), at: i64) -> i64 {
        self.rev_in(Some(self.session), path, hashes, at)
    }

    /// Like `rev`, but by a writer outside the agent session (`None` = daemon / external edit).
    fn rev_in(&mut self, session: Option<i64>, path: &str, hashes: (Option<&str>, Option<&str>), at: i64) -> i64 {
        let rev = NewFileRevision {
            workspace_id: self.ws,
            session_id: session,
            source: "claude-code",
            agent_session_id: Some("s1"),
            rel_path: path,
            prev_blob_hash: hashes.0,
            new_blob_hash: hashes.1,
            lines_added: 1,
            lines_removed: 1,
            event_kind: "modify",
            created_at: T0 + at,
        };
        record_file_revision(&mut self.conn, &rev).unwrap().id
    }

    /// Runs `npm test` at `T0 + at` (10 ms long) with the given exit code and output.
    fn cmd(&mut self, exit_code: i32, output: &str, at: i64) -> RecordedCommand {
        let run = NewCommandRun {
            workspace_id: self.ws,
            session_id: Some(self.session),
            source: "claude-code",
            agent_session_id: Some("s1"),
            shell_session_id: None,
            command_raw: "npm test",
            cwd: "d:/repo/edges",
            exit_code: Some(exit_code),
            started_at: T0 + at,
            ended_at: Some(T0 + at + 10),
            duration_ms: 10,
            raw_output: output,
        };
        record_command_run(&mut self.conn, &run).unwrap()
    }

    /// Revision ids linked to `fail_cmd` by `relation`, ascending.
    fn rev_sources(&self, fail_cmd: i64, relation: &str) -> Vec<i64> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT source_id FROM causal_links
                 WHERE workspace_id = ?1 AND source_type = 'file_rev' AND target_type = 'cmd'
                   AND target_id = ?2 AND relation = ?3 ORDER BY source_id",
            )
            .unwrap();
        let rows = stmt.query_map(params![self.ws, fail_cmd, relation], |r| r.get(0)).unwrap();
        rows.collect::<Result<_, _>>().unwrap()
    }

    fn confidence(&self, rev: i64, fail_cmd: i64, relation: &str) -> f64 {
        self.conn
            .query_row(
                "SELECT confidence FROM causal_links
                 WHERE source_type = 'file_rev' AND source_id = ?1 AND target_type = 'cmd'
                   AND target_id = ?2 AND relation = ?3",
                params![rev, fail_cmd, relation],
                |r| r.get(0),
            )
            .unwrap()
    }

    fn status(&self, cmd: i64) -> String {
        self.conn.query_row("SELECT status FROM command_runs WHERE id = ?1", params![cmd], |r| r.get(0)).unwrap()
    }
}

const FAIL_OUT: &str = "FAIL src/app.test.js\nAssertionError: expected 1 to equal 2\n    at src/app.test.js:3:5\n";

#[test]
fn revert_to_baseline_then_fix_links_only_the_fix() {
    let mut fx = Fx::new();
    let fail = fx.cmd(1, FAIL_OUT, 0);
    let _attempt = fx.rev("src/app.js", (Some("h0"), Some("h1")), 100);
    let _revert = fx.rev("src/app.js", (Some("h1"), Some("h0")), 200);
    let fix = fx.rev("src/app.js", (Some("h0"), Some("h2")), 300);
    fx.cmd(0, "ok\n", 400);
    assert_eq!(fx.rev_sources(fail.id, "FIXED_BY"), vec![fix]);
    assert_eq!(fx.status(fail.id), "resolved");
}

#[test]
fn edits_that_cancel_out_mark_the_failure_flaky() {
    let mut fx = Fx::new();
    let fail = fx.cmd(1, FAIL_OUT, 0);
    fx.rev("src/app.js", (Some("h0"), Some("h1")), 100);
    fx.rev("src/app.js", (Some("h1"), Some("h0")), 200);
    let pass = fx.cmd(0, "ok\n", 300);
    assert!(fx.rev_sources(fail.id, "FIXED_BY").is_empty());
    // Decision Q9 (revised): the code is back where it failed, so the pass is flaky.
    assert_eq!(pass.marked_flaky_id, Some(fail.id));
    assert!(pass.fixed_command_ids.is_empty());
    assert_eq!(fx.status(fail.id), "resolved_flaky");
}

#[test]
fn an_edit_to_unknown_content_still_counts_as_a_fix() {
    let mut fx = Fx::new();
    let fail = fx.cmd(1, FAIL_OUT, 0);
    // e.g. the file became binary or oversized: its new content has no hash to compare.
    let edit = fx.rev("src/app.js", (Some("h0"), None), 100);
    let pass = fx.cmd(0, "ok\n", 300);
    assert_eq!(pass.marked_flaky_id, None);
    assert_eq!(fx.rev_sources(fail.id, "FIXED_BY"), vec![edit]);
    assert_eq!(fx.status(fail.id), "resolved");
}

#[test]
fn fix_links_are_tiered_but_never_dropped_for_an_unnamed_path() {
    let mut fx = Fx::new();
    // The error names src/app.test.js; the fix lands in src/app.js (a different file).
    let fail = fx.cmd(1, FAIL_OUT, 0);
    let named = fx.rev("src/app.test.js", (Some("t0"), Some("t1")), 100);
    let fix = fx.rev("src/app.js", (Some("h0"), Some("h1")), 200);
    let external = fx.rev_in(None, "README.md", (Some("r0"), Some("r1")), 300);
    fx.cmd(0, "ok\n", 400);
    assert_eq!(fx.rev_sources(fail.id, "FIXED_BY"), vec![named, fix, external]);
    assert_eq!(fx.confidence(named, fail.id, "FIXED_BY"), 1.0);
    assert_eq!(fx.confidence(fix, fail.id, "FIXED_BY"), 0.6);
    assert_eq!(fx.confidence(external, fail.id, "FIXED_BY"), 0.3);
}

#[test]
fn edited_before_links_are_tiered_by_the_failing_output() {
    let mut fx = Fx::new();
    let named = fx.rev("src/app.test.js", (Some("t0"), Some("t1")), 100);
    let same_session = fx.rev("src/util.js", (Some("u0"), Some("u1")), 200);
    let external = fx.rev_in(None, "README.md", (Some("r0"), Some("r1")), 300);
    let fail = fx.cmd(1, FAIL_OUT, 400);
    assert_eq!(fx.rev_sources(fail.id, "EDITED_BEFORE"), vec![named, same_session, external]);
    assert_eq!(fx.confidence(named, fail.id, "EDITED_BEFORE"), 1.0);
    assert_eq!(fx.confidence(same_session, fail.id, "EDITED_BEFORE"), 0.6);
    assert_eq!(fx.confidence(external, fail.id, "EDITED_BEFORE"), 0.3);
}

#[test]
fn runner_fail_lines_without_a_line_number_name_the_file() {
    let outputs = [
        ("src/app.test.js", "FAIL src/app.test.js (5.1 s)\n  ● math › adds\n\n    expect(received).toBe(expected)\n"),
        ("src/app.test.ts", " FAIL  src/app.test.ts > math > adds\nAssertionError: expected 1 to be 2\n"),
        ("tests/test_app.py", "FAILED tests/test_app.py::test_add - assert 1 == 2\n"),
    ];
    for (path, output) in outputs {
        let mut fx = Fx::new();
        let named = fx.rev_in(None, path, (Some("t0"), Some("t1")), 100);
        let fail = fx.cmd(1, output, 400);
        assert_eq!(fx.confidence(named, fail.id, "EDITED_BEFORE"), 1.0, "{output}");
    }
}

#[test]
fn go_fail_lines_name_a_package_not_a_file() {
    let output = "--- FAIL: TestAdd (0.00s)\nFAIL\tgithub.com/acme/app/pkg\t0.012s\nFAIL\n";
    assert!(extract_mentioned_paths(output).is_empty());
    // A bare `FAIL` line must not reach into the next line for a path.
    assert!(extract_mentioned_paths("FAIL\n  notes.txt\n").is_empty());
}

#[test]
fn linked_files_rank_named_then_session_then_recent_and_cut_the_rest() {
    let mut fx = Fx::new();
    // Eight edits before the failure, more than any reader's limit.
    let writers: [(Option<i64>, &str); 8] = [
        (None, "ext0.md"),
        (Some(fx.session), "src/a.js"),
        (Some(fx.session), "src/s2.js"),
        (None, "ext3.md"),
        (Some(fx.session), "src/s4.js"),
        (Some(fx.session), "src/b.js"),
        (Some(fx.session), "src/s6.js"),
        (None, "ext7.md"),
    ];
    for (i, (session, path)) in writers.iter().enumerate() {
        fx.rev_in(*session, path, (Some("x0"), Some("x1")), 10 * (i as i64 + 1));
    }
    let fail = fx.cmd(1, "Error: boom\n    at src/a.js:1:1\n    at src/b.js:2:2\n", 100);
    let files = linked_files_for_cmd(&fx.conn, fx.ws, (fail.id, 5)).unwrap();
    assert_eq!(files, ["src/b.js", "src/a.js", "src/s6.js", "src/s4.js", "src/s2.js"]);
}
