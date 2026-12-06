use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use serde_json::Value;
use tempfile::TempDir;

fn cw_bin() -> &'static str {
    env!("CARGO_BIN_EXE_cw")
}

fn init_temp_git_repo(root: &Path) {
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src").join("app.rs"), "pub fn run() -> i32 { 1 }\n").unwrap();
    for args in [
        &["init"][..],
        &["config", "user.email", "test@example.com"][..],
        &["config", "user.name", "Test User"][..],
        &["add", "."][..],
        &["commit", "-m", "init"][..],
    ] {
        let st = Command::new("git")
            .current_dir(root)
            .args(args)
            .status()
            .expect("git command failed");
        assert!(st.success(), "git {:?} failed", args);
    }
}

fn run_cw(repo: &Path, data_dir: &Path, args: &[&str]) -> Output {
    Command::new(cw_bin())
        .current_dir(repo)
        .env("CW_DATA_DIR", data_dir)
        .args(args)
        .output()
        .expect("failed to execute cw")
}

fn run_cw_stdin(repo: &Path, data_dir: &Path, args: &[&str], stdin_data: &str) -> Output {
    let mut child = Command::new(cw_bin())
        .current_dir(repo)
        .env("CW_DATA_DIR", data_dir)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn cw");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin_data.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

fn run_shell_cmd(repo: &Path, data_dir: &Path, script: &str) -> Output {
    let mut args = vec!["run", "--"];
    if cfg!(windows) {
        args.extend(["cmd", "/c", script]);
    } else {
        args.extend(["sh", "-c", script]);
    }
    run_cw(repo, data_dir, &args)
}

#[test]
fn cli_log_search_and_stats_e2e_json_text_redaction_and_readonly() {
    let data = TempDir::new().unwrap();
    let repo = TempDir::new().unwrap();
    init_temp_git_repo(repo.path());

    // 1. Read-only commands on uninitialized workspace must fail cleanly without creating graph.db.
    for args in [
        &["log"][..],
        &["search", "anything"][..],
        &["stats"][..],
    ] {
        let out = run_cw(repo.path(), data.path(), args);
        assert!(
            !out.status.success(),
            "expected {:?} to fail before cw init",
            args
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("cw init"),
            "expected helpful cw init hint in stderr for {:?}: {stderr}",
            args
        );
    }
    assert!(
        !data.path().join("graph.db").exists(),
        "read-only observability commands must never create graph.db"
    );

    // 2. Initialize workspace and record edits (including a REVERTED dead end), failing & passing runs,
    // a manual checkpoint, and a secret-bearing handoff.
    let init = run_cw(repo.path(), data.path(), &["init"]);
    assert!(init.status.success(), "init failed: {}", String::from_utf8_lossy(&init.stderr));

    let app_file = repo.path().join("src").join("app.rs");
    let app_path_str = app_file.to_string_lossy().into_owned();
    let edit_payload = serde_json::json!({
        "session_id": "m5-sess-1",
        "tool_name": "Edit",
        "tool_input": { "file_path": app_path_str }
    })
    .to_string();

    // Edit #1 (clean base revision v1 recorded in CAS)
    fs::write(&app_file, "pub fn run() -> i32 { 2 }\n").unwrap();
    let hook0 = run_cw_stdin(
        repo.path(),
        data.path(),
        &["hook", "claude-code", "PostToolUse"],
        &edit_payload,
    );
    assert!(hook0.status.success());

    // Edit #2 (broken change)
    fs::write(&app_file, "pub fn run() -> i32 { broken_fn() }\n").unwrap();
    let hook1 = run_cw_stdin(
        repo.path(),
        data.path(),
        &["hook", "claude-code", "PostToolUse"],
        &edit_payload,
    );
    assert!(hook1.status.success());

    // Failing command with a secret token and compiler-style error
    let fail_out = run_shell_cmd(
        repo.path(),
        data.path(),
        "echo error[E0425]: cannot find function broken_fn in src/app.rs token=ghp_0123456789abcdefghijklmnopqrstuvwxyz & exit 1",
    );
    assert!(!fail_out.status.success());

    // Edit #3 (reverts src/app.rs back to v1 exact bytes -> marks Edit #2 as REVERTED)
    fs::write(&app_file, "pub fn run() -> i32 { 2 }\n").unwrap();
    let hook2 = run_cw_stdin(
        repo.path(),
        data.path(),
        &["hook", "claude-code", "PostToolUse"],
        &edit_payload,
    );
    assert!(hook2.status.success());

    // Passing command + manual checkpoint + handoff containing a secret
    let pass_out = run_shell_cmd(repo.path(), data.path(), "echo all_tests_ok");
    assert!(pass_out.status.success());

    let cp_out = run_cw(repo.path(), data.path(), &["checkpoint", "m5-baseline"]);
    assert!(cp_out.status.success());

    let ho_out = run_cw(
        repo.path(),
        data.path(),
        &[
            "handoff",
            "--goal",
            "Fix E0425 auth leak sk-ant-api03-1234567890abcdefghijklmnopqrstuvwxyz1234567890",
            "--status",
            "reverted broken_fn attempt",
            "--next-steps",
            "add unit tests",
        ],
    );
    assert!(ho_out.status.success());

    // 3. Verify `cw log` (text + --json + --kind + --file + traversal refusal).
    let log_text = run_cw(repo.path(), data.path(), &["log", "--limit", "30"]);
    assert!(log_text.status.success(), "cw log failed: {}", String::from_utf8_lossy(&log_text.stderr));
    let log_stdout = String::from_utf8_lossy(&log_text.stdout);
    assert!(log_stdout.contains("REVERTED by rev #"), "expected REVERTED badge in cw log:\n{log_stdout}");
    assert!(log_stdout.contains("m5-baseline"), "expected checkpoint in cw log:\n{log_stdout}");
    assert!(!log_stdout.contains("ghp_012345"), "secret leaked in cw log:\n{log_stdout}");
    assert!(!log_stdout.contains("sk-ant-api03"), "secret leaked in cw log:\n{log_stdout}");

    let log_json_out = run_cw(repo.path(), data.path(), &["log", "--limit", "30", "--json"]);
    assert!(log_json_out.status.success());
    let log_json: Value = serde_json::from_slice(&log_json_out.stdout).expect("valid cw log --json");
    let entries = log_json["entries"].as_array().expect("entries array");
    assert!(entries.len() >= 5, "expected edits + cmds + checkpoint + handoff, got {}", entries.len());
    assert!(entries.iter().any(|e| e["kind"] == "edit" && e["reverted_by_rev_id"].is_i64()));
    assert!(entries.iter().any(|e| e["kind"] == "cmd" && e["status"] == "failed"));
    assert!(entries.iter().any(|e| e["kind"] == "checkpoint"));
    assert!(entries.iter().any(|e| e["kind"] == "handoff"));

    let fail_log = run_cw(repo.path(), data.path(), &["log", "--kind", "failures", "--json"]);
    assert!(fail_log.status.success());
    let fail_json: Value = serde_json::from_slice(&fail_log.stdout).unwrap();
    let fail_entries = fail_json["entries"].as_array().unwrap();
    assert!(!fail_entries.is_empty());
    assert!(fail_entries.iter().all(|e| e["kind"] == "cmd" && e["status"] == "failed"));

    let file_log = run_cw(
        repo.path(),
        data.path(),
        &["log", "--file", "src/app.rs", "--json"],
    );
    assert!(file_log.status.success());
    let file_json: Value = serde_json::from_slice(&file_log.stdout).unwrap();
    let file_entries = file_json["entries"].as_array().unwrap();
    assert!(file_entries.iter().any(|e| e["kind"] == "edit" && e["rel_path"] == "src/app.rs"));

    let bad_file = run_cw(repo.path(), data.path(), &["log", "--file", "../outside.txt"]);
    assert!(!bad_file.status.success(), "path traversal in --file must be rejected");

    // 4. Verify `cw search` (FTS5 >= 3 chars, < 3 chars LIKE, special chars, --kind, --json, redaction).
    let search_out = run_cw(repo.path(), data.path(), &["search", "E0425", "--json"]);
    assert!(search_out.status.success(), "cw search failed: {}", String::from_utf8_lossy(&search_out.stderr));
    let search_stdout = String::from_utf8_lossy(&search_out.stdout);
    assert!(!search_stdout.contains("ghp_012345"), "secret leaked in cw search");
    assert!(!search_stdout.contains("sk-ant-api03"), "secret leaked in cw search");
    let search_json: Value = serde_json::from_str(&search_stdout).expect("valid cw search --json");
    assert!(search_json["count"].as_u64().unwrap() >= 1);
    assert_eq!(search_json["hits"][0]["score_source"], "fts5");

    let short_search = run_cw(
        repo.path(),
        data.path(),
        &["search", "rs", "--kind", "file_rev", "--json"],
    );
    assert!(short_search.status.success());
    let short_json: Value = serde_json::from_slice(&short_search.stdout).unwrap();
    assert!(short_json["count"].as_u64().unwrap() >= 1);

    let special_search = run_cw(repo.path(), data.path(), &["search", "\"E0425\" * - OR"]);
    assert!(special_search.status.success(), "special FTS5 chars must not crash cw search");

    // 5. Verify `cw stats` (text + --since-hours 24 --json).
    let stats_text = run_cw(repo.path(), data.path(), &["stats"]);
    assert!(stats_text.status.success(), "cw stats failed: {}", String::from_utf8_lossy(&stats_text.stderr));
    let stats_stdout = String::from_utf8_lossy(&stats_text.stdout);
    assert!(stats_stdout.contains("REVERTED dead ends"), "missing REVERTED summary:\n{stats_stdout}");
    assert!(stats_stdout.contains("src/app.rs"), "missing top file:\n{stats_stdout}");

    let stats_json_out = run_cw(
        repo.path(),
        data.path(),
        &["stats", "--since-hours", "24", "--json"],
    );
    assert!(stats_json_out.status.success());
    let stats_json: Value = serde_json::from_slice(&stats_json_out.stdout).expect("valid cw stats --json");
    assert!(stats_json["revisions_total"].as_i64().unwrap() >= 2);
    assert!(stats_json["reverted_revisions"].as_i64().unwrap() >= 1);
    assert!(stats_json["commands_total"].as_i64().unwrap() >= 2);
    assert!(stats_json["commands_passed"].as_i64().unwrap() >= 1);
    assert!(stats_json["commands_failed"].as_i64().unwrap() >= 1);
    assert!(stats_json["checkpoints_total"].as_i64().unwrap() >= 1);
    assert!(stats_json["handoffs_total"].as_i64().unwrap() >= 1);
    assert!(stats_json["cas_bytes"].as_u64().unwrap() > 0);
    assert!(stats_json["db_bytes"].as_u64().unwrap() > 0);
    assert!(stats_json["capsule_estimated_tokens"].as_u64().unwrap() > 0);
}
