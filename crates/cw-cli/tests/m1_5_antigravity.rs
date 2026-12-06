use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use rusqlite::Connection;
use serde_json::{json, Value};
use tempfile::TempDir;

fn cw_bin() -> &'static str {
    env!("CARGO_BIN_EXE_cw")
}

fn init_temp_git_repo(root: &Path) {
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join(".agents")).unwrap();
    fs::write(root.join("src/lib.rs"), "pub fn add(a: i32, b: i32) -> i32 { a + b }\n").unwrap();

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
fn antigravity_fail_open_transcript_fallback_and_installer_e2e() {
    let data_tmp = TempDir::new().unwrap();
    let repo_tmp = TempDir::new().unwrap();
    let uninit_tmp = TempDir::new().unwrap();
    init_temp_git_repo(repo_tmp.path());
    init_temp_git_repo(uninit_tmp.path());

    let data_dir = data_tmp.path();
    let repo = repo_tmp.path();
    let agents_cwd = repo.join(".agents");
    let uninit_agents = uninit_tmp.path().join(".agents");

    // 1. Uninitialized workspace and malformed JSON on PreToolUse BOTH return exact {"decision":"allow"}
    let uninit_pre = json!({
        "cwd": uninit_tmp.path().to_string_lossy(),
        "workspacePaths": [uninit_tmp.path().to_string_lossy()],
        "conversationId": "conv-uninit",
        "hookEventName": "PreToolUse",
        "toolCall": { "id": "c1", "name": "run_command", "args": { "CommandLine": "cargo --version" } }
    })
    .to_string();
    let out_u = run_cw(
        &uninit_agents,
        data_dir,
        &["hook", "antigravity", "PreToolUse"],
        Some(&uninit_pre),
    );
    assert!(out_u.status.success());
    assert_eq!(String::from_utf8_lossy(&out_u.stdout).trim(), r#"{"decision":"allow"}"#);

    let out_bad = run_cw(
        &agents_cwd,
        data_dir,
        &["hook", "antigravity", "PreToolUse"],
        Some("{not valid json"),
    );
    assert!(out_bad.status.success());
    assert_eq!(String::from_utf8_lossy(&out_bad.stdout).trim(), r#"{"decision":"allow"}"#);

    // 2. Initialize workspace, then replay full Antigravity flow WITHOUT PostToolUse firing
    assert!(run_cw(repo, data_dir, &["init"], None).status.success());

    let transcript_path = repo_tmp.path().join("transcript_full.jsonl");
    fs::write(&transcript_path, "").unwrap();

    let lib_file = repo.join("src/lib.rs");
    let pre_edit = json!({
        "cwd": repo.to_string_lossy(),
        "workspacePaths": [repo.to_string_lossy()],
        "conversationId": "conv-agy-1",
        "hookEventName": "PreToolUse",
        "stepIdx": 1,
        "transcriptPath": transcript_path.to_string_lossy(),
        "toolCall": {
            "id": "call_edit_1",
            "name": "edit_file",
            "args": { "Path": lib_file.to_string_lossy() }
        }
    })
    .to_string();
    let r_edit = run_cw(
        &agents_cwd,
        data_dir,
        &["hook", "antigravity", "PreToolUse"],
        Some(&pre_edit),
    );
    assert!(r_edit.status.success());
    assert_eq!(String::from_utf8_lossy(&r_edit.stdout).trim(), r#"{"decision":"allow"}"#);

    // Edit src/lib.rs on disk (PostToolUse does NOT fire!)
    fs::write(
        &lib_file,
        "pub fn add(a: i32, b: i32) -> i32 {\n    let x: i32 = \"bad\";\n    a + b\n}\n",
    )
    .unwrap();

    // Next PreToolUse (run_command) flushes the pending edit_file revision and allows command
    let pre_cmd = json!({
        "cwd": repo.to_string_lossy(),
        "workspacePaths": [repo.to_string_lossy()],
        "conversationId": "conv-agy-1",
        "hookEventName": "PreToolUse",
        "stepIdx": 2,
        "transcriptPath": transcript_path.to_string_lossy(),
        "toolCall": {
            "id": "call_cmd_2",
            "name": "run_command",
            "args": { "CommandLine": "cargo check" }
        }
    })
    .to_string();
    let r_cmd = run_cw(
        &agents_cwd,
        data_dir,
        &["hook", "antigravity", "PreToolUse"],
        Some(&pre_cmd),
    );
    assert!(r_cmd.status.success());
    assert_eq!(String::from_utf8_lossy(&r_cmd.stdout).trim(), r#"{"decision":"allow"}"#);

    {
        let conn = Connection::open(data_dir.join("graph.db")).unwrap();
        let rev_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM file_revisions WHERE source = 'antigravity' AND rel_path = 'src/lib.rs'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(rev_count, 1, "PreToolUse should flush prior pending file edit");
    }

    // Write transcript step 2 DONE result
    let step2_line = json!({
        "step_index": 2,
        "status": "DONE",
        "content": "Created At: 2026-12-06T17:50:00+07:00\nCompleted At: 2026-12-06T17:50:02+07:00\nCommand exited with code 101.\n\nCommand output:\nerror[E0308]: mismatched types\n --> src/lib.rs:2:18\n  |\n2 |     let x: i32 = \"bad\";\n  |                  ^^^^^ expected `i32`, found `&str`\n"
    })
    .to_string();
    fs::write(&transcript_path, format!("{step2_line}\n")).unwrap();

    // Stop flushes pending run_command using transcriptPath + saves auto handoff
    let stop_payload = json!({
        "cwd": repo.to_string_lossy(),
        "workspacePaths": [repo.to_string_lossy()],
        "conversationId": "conv-agy-1",
        "hookEventName": "Stop",
        "continuationActive": false,
        "lastUserInput": "Fix E0308 in lib.rs",
        "transcriptPath": transcript_path.to_string_lossy()
    })
    .to_string();
    let r_stop = run_cw(
        &agents_cwd,
        data_dir,
        &["hook", "antigravity", "Stop"],
        Some(&stop_payload),
    );
    assert!(r_stop.status.success());
    assert_eq!(String::from_utf8_lossy(&r_stop.stdout).trim(), "{}");

    {
        let conn = Connection::open(data_dir.join("graph.db")).unwrap();
        let (exit_code, errs): (i32, String) = conn
            .query_row(
                "SELECT exit_code, extracted_errors FROM command_runs WHERE source = 'antigravity' ORDER BY id DESC LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(exit_code, 101);
        assert!(errs.contains("error[E0308]"));
    }

    // SessionStart emits Antigravity injectSteps JSON with Capsule
    let start_payload = json!({
        "cwd": repo.to_string_lossy(),
        "workspacePaths": [repo.to_string_lossy()],
        "conversationId": "conv-agy-2",
        "hookEventName": "SessionStart",
        "transcriptPath": transcript_path.to_string_lossy()
    })
    .to_string();
    let r_start = run_cw(
        &agents_cwd,
        data_dir,
        &["hook", "antigravity", "SessionStart"],
        Some(&start_payload),
    );
    assert!(r_start.status.success());
    let start_json: Value =
        serde_json::from_slice(&r_start.stdout).expect("SessionStart must emit valid JSON");
    let sys_msg = start_json["injectSteps"][0]["systemMessage"]["systemMessage"]
        .as_str()
        .expect("missing injectSteps[0].systemMessage.systemMessage");
    assert!(sys_msg.contains("error[E0308]"));
    assert!(sys_msg.contains("Fix E0308 in lib.rs"));

    // 3. Installer & uninstaller (--dry-run, real install + .bak + preserves existing named hooks)
    let hooks_path = agents_cwd.join("hooks.json");
    fs::write(
        &hooks_path,
        serde_json::to_string_pretty(&json!({
            "my-lint": {
                "Stop": [{ "type": "command", "command": "echo my-lint-stop" }]
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let dry = run_cw(
        repo,
        data_dir,
        &["hook", "install", "--client", "antigravity", "--dry-run"],
        None,
    );
    assert!(dry.status.success());
    assert!(String::from_utf8_lossy(&dry.stdout).contains("hook antigravity PreToolUse"));

    assert!(run_cw(repo, data_dir, &["hook", "install", "--client", "antigravity"], None).status.success());
    assert!(agents_cwd.join("hooks.json.bak").exists());
    assert!(run_cw(repo, data_dir, &["hook", "install", "--client", "antigravity"], None).status.success());

    let hooks_str = fs::read_to_string(&hooks_path).unwrap();
    let parsed_hooks: Value = serde_json::from_str(&hooks_str).unwrap();
    assert!(parsed_hooks.get("my-lint").is_some());
    assert!(parsed_hooks.get("chronoweave").is_some());
    assert_eq!(hooks_str.matches("hook antigravity PreToolUse").count(), 1);

    assert!(run_cw(repo, data_dir, &["uninstall", "--client", "antigravity"], None).status.success());
    let after_str = fs::read_to_string(&hooks_path).unwrap();
    let after_val: Value = serde_json::from_str(&after_str).unwrap();
    assert!(after_val.get("my-lint").is_some());
    assert!(after_val.get("chronoweave").is_none());

    // 4. H3: 12 concurrent PreToolUse calls preserve all 12 state files (zero lost calls)
    let handles: Vec<_> = (0..12)
        .map(|i| {
            let agents_dir = agents_cwd.clone();
            let ddir = data_dir.to_path_buf();
            let target_file = lib_file.clone();
            let ws_str = repo.to_string_lossy().into_owned();
            std::thread::spawn(move || {
                let p = json!({
                    "cwd": ws_str,
                    "workspacePaths": [ws_str],
                    "conversationId": "conv-parallel",
                    "hookEventName": "PreToolUse",
                    "stepIdx": i + 1,
                    "toolCall": {
                        "id": format!("call_par_{i}"),
                        "name": "edit_file",
                        "args": { "Path": target_file.to_string_lossy() }
                    }
                })
                .to_string();
                let out = run_cw(
                    &agents_dir,
                    &ddir,
                    &["hook", "antigravity", "PreToolUse"],
                    Some(&p),
                );
                assert!(out.status.success());
                assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), r#"{"decision":"allow"}"#);
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    let state_files: Vec<_> = fs::read_dir(data_dir.join("state"))
        .unwrap()
        .flatten()
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("agy_conv-parallel__call_par_")
        })
        .collect();
    assert_eq!(state_files.len(), 12, "all 12 parallel pending calls must persist");

    // 5. H2: Unicode workspace with uppercase 'Đ' records Edit revisions cleanly
    let uni_tmp = TempDir::new().unwrap();
    let uni_repo = uni_tmp.path().join("DựÁn_ĐốngĐa");
    init_temp_git_repo(&uni_repo);
    assert!(run_cw(&uni_repo, data_dir, &["init"], None).status.success());
    let uni_file = uni_repo.join("src/lib.rs");
    let uni_pre = json!({
        "cwd": uni_repo.to_string_lossy(),
        "workspacePaths": [uni_repo.to_string_lossy()],
        "conversationId": "conv-uni",
        "hookEventName": "PreToolUse",
        "toolCall": {
            "id": "call_uni_1",
            "name": "edit_file",
            "args": { "Path": uni_file.to_string_lossy() }
        }
    })
    .to_string();
    assert!(run_cw(&uni_repo.join(".agents"), data_dir, &["hook", "antigravity", "PreToolUse"], Some(&uni_pre)).status.success());
    fs::write(&uni_file, "pub fn add(a: i32, b: i32) -> i32 { a + b + 1 }\n").unwrap();
    let uni_stop = json!({
        "cwd": uni_repo.to_string_lossy(),
        "workspacePaths": [uni_repo.to_string_lossy()],
        "conversationId": "conv-uni",
        "hookEventName": "Stop"
    })
    .to_string();
    assert!(run_cw(&uni_repo.join(".agents"), data_dir, &["hook", "antigravity", "Stop"], Some(&uni_stop)).status.success());
    let conn = Connection::open(data_dir.join("graph.db")).unwrap();
    let uni_revs: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM file_revisions r JOIN workspaces w ON w.id = r.workspace_id WHERE w.root_path LIKE '%đốngđa%' OR w.root_path LIKE '%ĐốngĐa%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(uni_revs, 1, "Unicode workspace edit must be recorded");
}
