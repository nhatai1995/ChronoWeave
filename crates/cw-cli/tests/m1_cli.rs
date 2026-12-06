use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use rusqlite::Connection;
use serde_json::json;
use tempfile::TempDir;

fn cw_bin() -> &'static str {
    env!("CARGO_BIN_EXE_cw")
}

fn init_temp_git_repo(root: &Path) {
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/lib.rs"), "pub fn add(a: i32, b: i32) -> i32 { a + b }\n").unwrap();
    fs::write(root.join("src/extra.rs"), "pub fn helper() -> i32 { 1 }\n").unwrap();

    run_git(root, &["init", "-b", "main"]);
    run_git(root, &["config", "user.email", "dev@example.com"]);
    run_git(root, &["config", "user.name", "Dev"]);
    run_git(root, &["add", "."]);
    run_git(root, &["commit", "-m", "init"]);
}

fn run_git(root: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

fn run_cw(cwd: &Path, data_dir: &Path, args: &[&str], stdin_json: Option<&str>) -> Output {
    let mut cmd = Command::new(cw_bin());
    cmd.current_dir(cwd)
        .env("CW_DATA_DIR", data_dir)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    if stdin_json.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }

    let mut child = cmd.spawn().unwrap();
    if let Some(input) = stdin_json {
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
    }
    child.wait_with_output().unwrap()
}

#[test]
fn cli_claude_hook_lifecycle_run_forget_and_install_e2e() {
    let data_tmp = TempDir::new().unwrap();
    let repo_tmp = TempDir::new().unwrap();
    let uninit_tmp = TempDir::new().unwrap();
    init_temp_git_repo(repo_tmp.path());
    init_temp_git_repo(uninit_tmp.path());

    let data_dir = data_tmp.path();
    let repo = repo_tmp.path();

    // 0. Uninitialized repo hook must fail-open with {} and NOT create workspace
    let uninit_payload = json!({
        "cwd": uninit_tmp.path().to_string_lossy(),
        "session_id": "s-uninit",
        "tool_name": "Bash",
        "tool_use_id": "tu-uninit",
        "tool_input": { "command": "cargo --version" }
    })
    .to_string();
    let out_uninit = run_cw(
        uninit_tmp.path(),
        data_dir,
        &["hook", "claude-code", "PreToolUse"],
        Some(&uninit_payload),
    );
    assert!(out_uninit.status.success());
    assert_eq!(String::from_utf8_lossy(&out_uninit.stdout).trim(), "{}");

    // 1. cw init & cw doctor
    let out_init = run_cw(repo, data_dir, &["init"], None);
    assert!(
        out_init.status.success(),
        "cw init stderr: {}",
        String::from_utf8_lossy(&out_init.stderr)
    );
    let out_doc = run_cw(repo, data_dir, &["doctor"], None);
    assert!(out_doc.status.success());
    let doc_stdout = String::from_utf8_lossy(&out_doc.stdout);
    assert!(doc_stdout.contains("[OK] sqlite: journal=wal"));

    // 2. Claude Code Edit PreToolUse -> file edit -> PostToolUse
    let lib_file = repo.join("src/lib.rs");
    let pre_edit = json!({
        "cwd": repo.to_string_lossy(),
        "session_id": "sess-e2e",
        "tool_name": "Edit",
        "tool_use_id": "tu-edit-1",
        "tool_input": { "file_path": lib_file.to_string_lossy() }
    })
    .to_string();
    let r1 = run_cw(repo, data_dir, &["hook", "claude-code", "PreToolUse"], Some(&pre_edit));
    assert_eq!(String::from_utf8_lossy(&r1.stdout).trim(), "{}");

    fs::write(
        &lib_file,
        "pub fn add(a: i32, b: i32) -> i32 {\n    let bad: i32 = \"oops\";\n    a + b\n}\n",
    )
    .unwrap();

    let post_edit = json!({
        "cwd": repo.to_string_lossy(),
        "session_id": "sess-e2e",
        "tool_name": "Edit",
        "tool_use_id": "tu-edit-1",
        "tool_input": { "file_path": lib_file.to_string_lossy() }
    })
    .to_string();
    let r2 = run_cw(repo, data_dir, &["hook", "claude-code", "PostToolUse"], Some(&post_edit));
    assert_eq!(String::from_utf8_lossy(&r2.stdout).trim(), "{}");

    // 3. Claude Code Bash PreToolUse -> PostToolUseFailure with "Exit code 2..."
    let pre_bash = json!({
        "cwd": repo.to_string_lossy(),
        "session_id": "sess-e2e",
        "tool_name": "Bash",
        "tool_use_id": "tu-bash-1",
        "tool_input": { "command": "cargo check" }
    })
    .to_string();
    assert!(run_cw(repo, data_dir, &["hook", "claude-code", "PreToolUse"], Some(&pre_bash)).status.success());

    let fail_bash = json!({
        "cwd": repo.to_string_lossy(),
        "session_id": "sess-e2e",
        "tool_name": "Bash",
        "tool_use_id": "tu-bash-1",
        "duration_ms": 180,
        "error": "Exit code 2\n\n\nerror[E0308]: mismatched types\n --> src/lib.rs:2:20\n  |\n2 |     let bad: i32 = \"oops\";\n  |                    ^^^^^^ expected `i32`, found `&str`",
        "tool_input": { "command": "cargo check" }
    })
    .to_string();
    let r3 = run_cw(
        repo,
        data_dir,
        &["hook", "claude-code", "PostToolUseFailure"],
        Some(&fail_bash),
    );
    assert!(r3.status.success());
    assert_eq!(String::from_utf8_lossy(&r3.stdout).trim(), "{}");

    // Verify exit_code == 2 and extracted_errors in graph.db
    {
        let conn = Connection::open(data_dir.join("graph.db")).unwrap();
        let (code, err_txt): (i32, String) = conn
            .query_row(
                "SELECT exit_code, extracted_errors FROM command_runs ORDER BY id DESC LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(code, 2);
        assert!(err_txt.contains("error[E0308]"));
    }

    // 4. Stop with transcript JSONL -> auto handoff with first user prompt as goal
    let transcript = repo_tmp.path().join("transcript.jsonl");
    fs::write(
        &transcript,
        format!(
            "{}\n{}\n",
            json!({"type": "user", "message": {"role": "user", "content": "Fix type error in add() function"}}),
            json!({"type": "assistant", "message": {"role": "assistant", "content": "Working on it"}})
        ),
    )
    .unwrap();
    let stop_payload = json!({
        "cwd": repo.to_string_lossy(),
        "session_id": "sess-e2e",
        "transcript_path": transcript.to_string_lossy()
    })
    .to_string();
    let r_stop = run_cw(repo, data_dir, &["hook", "claude-code", "Stop"], Some(&stop_payload));
    assert_eq!(String::from_utf8_lossy(&r_stop.stdout).trim(), "{}");

    // 5. SessionStart prints Capsule containing extracted error + auto handoff
    let start_payload = json!({
        "cwd": repo.to_string_lossy(),
        "session_id": "sess-e2e-2",
        "source": "resume"
    })
    .to_string();
    let r_start = run_cw(
        repo,
        data_dir,
        &["hook", "claude-code", "SessionStart"],
        Some(&start_payload),
    );
    assert!(r_start.status.success());
    let cap_out = String::from_utf8_lossy(&r_start.stdout);
    assert!(cap_out.contains("error[E0308]"), "capsule missing error: {cap_out}");
    assert!(
        cap_out.contains("Fix type error in add() function"),
        "capsule missing handoff goal: {cap_out}"
    );

    // 6. cw pause skips recording (fail-open {}) -> cw resume restores
    assert!(run_cw(repo, data_dir, &["pause"], None).status.success());
    let paused_bash = json!({
        "cwd": repo.to_string_lossy(),
        "session_id": "sess-e2e",
        "tool_name": "Bash",
        "tool_use_id": "tu-paused",
        "tool_input": { "command": "echo paused_cmd" },
        "tool_response": { "stdout": "paused_cmd", "stderr": "" }
    })
    .to_string();
    let r_paused = run_cw(
        repo,
        data_dir,
        &["hook", "claude-code", "PostToolUse"],
        Some(&paused_bash),
    );
    assert_eq!(String::from_utf8_lossy(&r_paused.stdout).trim(), "{}");
    {
        let conn = Connection::open(data_dir.join("graph.db")).unwrap();
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM command_runs WHERE command_redacted LIKE '%paused_cmd%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 0);
    }
    assert!(run_cw(repo, data_dir, &["resume"], None).status.success());

    // 7. cw run -- exit 0 and non-zero propagation
    #[cfg(windows)]
    let run_ok = run_cw(repo, data_dir, &["run", "--", "cmd", "/c", "echo", "cw_run_ok"], None);
    #[cfg(not(windows))]
    let run_ok = run_cw(repo, data_dir, &["run", "--", "sh", "-c", "echo cw_run_ok"], None);
    assert!(run_ok.status.success());
    assert!(String::from_utf8_lossy(&run_ok.stdout).contains("cw_run_ok"));

    #[cfg(windows)]
    let run_fail = run_cw(repo, data_dir, &["run", "--", "cmd", "/c", "exit", "7"], None);
    #[cfg(not(windows))]
    let run_fail = run_cw(repo, data_dir, &["run", "--", "sh", "-c", "exit 7"], None);
    assert_eq!(run_fail.status.code(), Some(7));

    // 8. cw forget --path and --last 15m
    let out_forget_path = run_cw(repo, data_dir, &["forget", "--path", "src/lib.rs"], None);
    assert!(out_forget_path.status.success());
    {
        let conn = Connection::open(data_dir.join("graph.db")).unwrap();
        let revs_left: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM file_revisions WHERE rel_path = 'src/lib.rs'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(revs_left, 0);
    }

    let out_forget_last = run_cw(repo, data_dir, &["forget", "--last", "15m"], None);
    assert!(out_forget_last.status.success());
    {
        let conn = Connection::open(data_dir.join("graph.db")).unwrap();
        let cmds_left: i64 = conn
            .query_row("SELECT COUNT(*) FROM command_runs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(cmds_left, 0);
    }

    // 9. cw hook install (--dry-run, real install + .bak + custom hook preserved + idempotent) & cw uninstall
    let settings_path = repo.join(".claude/settings.local.json");
    fs::create_dir_all(settings_path.parent().unwrap()).unwrap();
    fs::write(
        &settings_path,
        serde_json::to_string_pretty(&json!({
            "permissions": { "allow": ["Bash(cargo test)"] },
            "hooks": {
                "Stop": [{
                    "hooks": [{ "type": "command", "command": "echo custom-user-stop" }]
                }]
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let dry = run_cw(
        repo,
        data_dir,
        &["hook", "install", "--client", "claude-code", "--dry-run"],
        None,
    );
    assert!(dry.status.success());
    assert!(String::from_utf8_lossy(&dry.stdout).contains("hook claude-code SessionStart"));

    // Install twice to test idempotency & .bak preservation (M4)
    assert!(run_cw(repo, data_dir, &["hook", "install", "--client", "claude-code"], None).status.success());
    let bak_path = repo.join(".claude/settings.local.json.bak");
    assert!(bak_path.exists());
    let orig_bak = fs::read_to_string(&bak_path).unwrap();

    // Even if settings.local.json changes later, second install must preserve original .bak
    assert!(run_cw(repo, data_dir, &["hook", "install", "--client", "claude-code"], None).status.success());
    assert_eq!(fs::read_to_string(&bak_path).unwrap(), orig_bak);

    let installed_str = fs::read_to_string(&settings_path).unwrap();
    assert!(installed_str.contains("echo custom-user-stop"));
    assert_eq!(installed_str.matches("hook claude-code SessionStart").count(), 1);
    assert!(installed_str.contains("hook claude-code PostToolUseFailure"));

    // Uninstall preserves custom hook and removes ChronoWeave hooks
    assert!(run_cw(repo, data_dir, &["uninstall", "--client", "claude-code"], None).status.success());
    let after_uninstall = fs::read_to_string(&settings_path).unwrap();
    assert!(after_uninstall.contains("echo custom-user-stop"));
    assert!(!after_uninstall.contains("hook claude-code"));

    // 10. H5 (Post without Pre does not link dirty file as PRODUCED_BY) & H6 (is_interrupt -> interrupted)
    fs::write(repo.join("src/extra.rs"), "pub fn helper() -> i32 { 999 }\n").unwrap();
    let orphan_post = json!({
        "cwd": repo.to_string_lossy(),
        "session_id": "sess-orphan",
        "tool_name": "Bash",
        "tool_use_id": "tu-no-pre",
        "tool_input": { "command": "echo hi" },
        "tool_response": { "stdout": "hi", "stderr": "" }
    })
    .to_string();
    assert!(run_cw(repo, data_dir, &["hook", "claude-code", "PostToolUse"], Some(&orphan_post)).status.success());
    {
        let conn = Connection::open(data_dir.join("graph.db")).unwrap();
        let produced_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM causal_links WHERE relation = 'PRODUCED_BY'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(produced_count, 0, "PostToolUse without PreToolUse must not fabricate PRODUCED_BY");
    }

    let intr_fail = json!({
        "cwd": repo.to_string_lossy(),
        "session_id": "sess-intr",
        "tool_name": "Bash",
        "tool_use_id": "tu-intr",
        "is_interrupt": true,
        "error": "Exit code 2\n\n\n(Bash returned no output)",
        "tool_input": { "command": "cargo test" }
    })
    .to_string();
    assert!(run_cw(repo, data_dir, &["hook", "claude-code", "PostToolUseFailure"], Some(&intr_fail)).status.success());
    {
        let conn = Connection::open(data_dir.join("graph.db")).unwrap();
        let (st, out_ex): (String, String) = conn
            .query_row(
                "SELECT status, output_excerpt FROM command_runs ORDER BY id DESC LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(st, "interrupted");
        assert!(!out_ex.contains("(Bash returned no output)"));
    }
}
