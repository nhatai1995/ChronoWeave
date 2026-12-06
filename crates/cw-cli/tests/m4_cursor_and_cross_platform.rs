use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use rusqlite::Connection;
use serde_json::Value;
use tempfile::TempDir;

struct DaemonGuard {
    repo: PathBuf,
    data_dir: PathBuf,
}

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        let _ = Command::new(cw_bin())
            .current_dir(&self.repo)
            .env("CW_DATA_DIR", &self.data_dir)
            .args(["daemon", "stop"])
            .output();
    }
}

fn cw_bin() -> &'static str {
    env!("CARGO_BIN_EXE_cw")
}

fn daemon_bin_available() -> bool {
    let cw = Path::new(cw_bin());
    let name = if cfg!(windows) {
        "chronoweave-daemon.exe"
    } else {
        "chronoweave-daemon"
    };
    cw.parent().is_some_and(|p| p.join(name).exists())
        || cw
            .parent()
            .and_then(|p| p.parent())
            .is_some_and(|p| p.join(name).exists())
}

fn init_temp_git_repo(root: &Path) {
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/lib.rs"), "pub fn init() -> i32 { 1 }\n").unwrap();
    for args in [
        &["init", "-b", "main"][..],
        &["config", "user.email", "dev@example.com"],
        &["config", "user.name", "Dev"],
        &["add", "."],
        &["commit", "-m", "init"],
    ] {
        let out = Command::new("git").arg("-C").arg(root).args(args).output().unwrap();
        assert!(out.status.success(), "git {args:?} failed");
    }
}

fn run_cw(cwd: &Path, data_dir: &Path, args: &[&str]) -> Output {
    Command::new(cw_bin())
        .current_dir(cwd)
        .env("CW_DATA_DIR", data_dir)
        .args(args)
        .output()
        .unwrap()
}

fn run_cw_with_stdin(cwd: &Path, data_dir: &Path, args: &[&str], stdin_json: &str) -> Output {
    let mut child = Command::new(cw_bin())
        .current_dir(cwd)
        .env("CW_DATA_DIR", data_dir)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin_json.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

#[test]
fn cursor_hook_install_idempotent_backup_and_uninstall() {
    let data = TempDir::new().unwrap();
    let repo = TempDir::new().unwrap();
    init_temp_git_repo(repo.path());

    let cursor_dir = repo.path().join(".cursor");
    fs::create_dir_all(&cursor_dir).unwrap();
    let hooks_path = cursor_dir.join("hooks.json");
    let orig = r#"{
  "version": 1,
  "hooks": {
    "stop": [
      { "command": "echo existing-cursor-hook" }
    ]
  }
}
"#;
    fs::write(&hooks_path, orig).unwrap();

    // 1. Dry-run leaves file untouched and writes no backup.
    let dry = run_cw(
        repo.path(),
        data.path(),
        &["hook", "install", "--client", "cursor", "--dry-run"],
    );
    assert!(dry.status.success(), "dry-run failed: {}", String::from_utf8_lossy(&dry.stderr));
    assert_eq!(fs::read_to_string(&hooks_path).unwrap(), orig);
    assert!(!cursor_dir.join("hooks.json.bak").exists());

    // 2. Real install merges hooks, creates .bak, preserves existing stop hook.
    let inst = run_cw(repo.path(), data.path(), &["hook", "install", "--client", "cursor"]);
    assert!(inst.status.success(), "install failed: {}", String::from_utf8_lossy(&inst.stderr));
    let bak_path = cursor_dir.join("hooks.json.bak");
    assert_eq!(fs::read_to_string(&bak_path).unwrap(), orig);

    let parsed: Value = serde_json::from_str(&fs::read_to_string(&hooks_path).unwrap()).unwrap();
    assert_eq!(parsed.get("version").and_then(|v| v.as_i64()), Some(1));
    let hooks = parsed.get("hooks").and_then(|v| v.as_object()).unwrap();
    for ev in [
        "beforeShellExecution",
        "afterShellExecution",
        "afterFileEdit",
        "beforeSubmitPrompt",
        "stop",
    ] {
        let arr = hooks.get(ev).and_then(|v| v.as_array()).unwrap();
        assert!(
            arr.iter().any(|item| {
                item.get("command")
                    .and_then(|c| c.as_str())
                    .is_some_and(|c| c.contains(&format!("hook cursor {ev}")))
            }),
            "missing ChronoWeave cursor hook for {ev}"
        );
    }
    let stop_arr = hooks.get("stop").and_then(|v| v.as_array()).unwrap();
    assert_eq!(stop_arr.len(), 2, "must preserve pre-existing stop hook alongside ChronoWeave");

    // 3. Idempotent reinstall keeps .bak untouched and avoids duplicate entries.
    fs::write(&bak_path, "sentinel_bak").unwrap();
    let reinst = run_cw(repo.path(), data.path(), &["hook", "install", "--client", "cursor"]);
    assert!(reinst.status.success());
    assert_eq!(fs::read_to_string(&bak_path).unwrap(), "sentinel_bak");
    let parsed2: Value = serde_json::from_str(&fs::read_to_string(&hooks_path).unwrap()).unwrap();
    assert_eq!(
        parsed2["hooks"]["stop"].as_array().unwrap().len(),
        2,
        "reinstall duplicated stop hook"
    );

    // 4. Uninstall strips only ChronoWeave cursor hooks and retains custom hook.
    let uninst = run_cw(repo.path(), data.path(), &["uninstall", "--client", "cursor"]);
    assert!(uninst.status.success());
    let parsed3: Value = serde_json::from_str(&fs::read_to_string(&hooks_path).unwrap()).unwrap();
    assert!(parsed3["hooks"].get("beforeShellExecution").is_none());
    let remaining_stop = parsed3["hooks"]["stop"].as_array().unwrap();
    assert_eq!(remaining_stop.len(), 1);
    assert_eq!(
        remaining_stop[0]["command"].as_str(),
        Some("echo existing-cursor-hook")
    );
}

#[test]
fn cursor_hook_e2e_file_edit_shell_failure_stop_and_fail_open() {
    let data = TempDir::new().unwrap();
    let repo = TempDir::new().unwrap();
    init_temp_git_repo(repo.path());
    assert!(run_cw(repo.path(), data.path(), &["init"]).status.success());

    let root_str = repo.path().to_string_lossy().into_owned();

    // beforeSubmitPrompt -> {"continue":true}
    let prompt_out = run_cw_with_stdin(
        repo.path(),
        data.path(),
        &["hook", "cursor", "beforeSubmitPrompt"],
        &serde_json::json!({
            "conversation_id": "cur-sess-1",
            "workspace_roots": [&root_str],
            "prompt": "Fix cursor build error"
        })
        .to_string(),
    );
    assert!(prompt_out.status.success());
    let prompt_json: Value =
        serde_json::from_slice(&prompt_out.stdout).expect("valid beforeSubmitPrompt JSON");
    assert_eq!(prompt_json.get("continue").and_then(|v| v.as_bool()), Some(true));

    // beforeShellExecution -> {} (fail-open without forcing allow over Cursor approval UI)
    let pre_shell_out = run_cw_with_stdin(
        repo.path(),
        data.path(),
        &["hook", "cursor", "beforeShellExecution"],
        &serde_json::json!({
            "conversation_id": "cur-sess-1",
            "workspace_roots": [&root_str],
            "command": "cargo test"
        })
        .to_string(),
    );
    assert!(pre_shell_out.status.success());
    let pre_shell_json: Value =
        serde_json::from_slice(&pre_shell_out.stdout).expect("valid beforeShellExecution JSON");
    assert_eq!(pre_shell_json, serde_json::json!({}));

    // afterFileEdit on src/lib.rs and sensitive .env.local
    fs::write(repo.path().join("src/lib.rs"), "pub fn init() -> i32 { 42 }\n").unwrap();
    fs::write(repo.path().join(".env.local"), "API_TOKEN=secret_value\n").unwrap();

    let edit_out = run_cw_with_stdin(
        repo.path(),
        data.path(),
        &["hook", "cursor", "afterFileEdit"],
        &serde_json::json!({
            "conversation_id": "cur-sess-1",
            "workspace_roots": [&root_str],
            "file_path": repo.path().join("src/lib.rs").to_string_lossy(),
            "edits": [
                { "file_path": repo.path().join(".env.local").to_string_lossy() }
            ]
        })
        .to_string(),
    );
    assert!(edit_out.status.success());
    let _: Value = serde_json::from_slice(&edit_out.stdout).unwrap();

    // afterShellExecution failure
    let post_shell_out = run_cw_with_stdin(
        repo.path(),
        data.path(),
        &["hook", "cursor", "afterShellExecution"],
        &serde_json::json!({
            "conversation_id": "cur-sess-1",
            "workspace_roots": [&root_str],
            "command": "cargo test",
            "exit_code": 1,
            "duration": 215,
            "output": "error[E0308]: mismatched types\n --> src/lib.rs:1:1\n"
        })
        .to_string(),
    );
    assert!(post_shell_out.status.success());

    // stop -> writes auto handoff (verify long prompt secret past 180 chars is redacted before truncation)
    let long_prompt = format!(
        "{} ghp_A1b2C3d4E5f6G7h8I9j0K1l2M3n4O5p6Q7r8",
        "x".repeat(190)
    );
    let stop_out = run_cw_with_stdin(
        repo.path(),
        data.path(),
        &["hook", "cursor", "stop"],
        &serde_json::json!({
            "conversation_id": "cur-sess-1",
            "workspace_roots": [&root_str],
            "prompt": long_prompt,
            "status": "completed"
        })
        .to_string(),
    );
    assert!(stop_out.status.success());

    let conn = Connection::open(data.path().join("graph.db")).unwrap();
    let rev_cnt: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM file_revisions WHERE source = 'cursor' AND rel_path = 'src/lib.rs'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(rev_cnt, 1, "expected cursor revision for src/lib.rs");

    let env_cnt: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM file_revisions WHERE rel_path LIKE '%.env%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(env_cnt, 0, "sensitive .env.local must not enter file_revisions");

    let (cmd_status, cmd_code, cmd_source): (String, i32, String) = conn
        .query_row(
            "SELECT status, exit_code, source FROM command_runs WHERE source = 'cursor' ORDER BY id DESC LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(cmd_source, "cursor");
    assert_eq!(cmd_status, "failed");
    assert_eq!(cmd_code, 1);

    let (handoff_cnt, last_goal): (i64, String) = conn
        .query_row(
            "SELECT COUNT(*), MAX(goal) FROM handoffs WHERE authored_by = 'auto'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(handoff_cnt, 1, "expected cursor stop auto handoff");
    assert!(
        !last_goal.contains("ghp_A1b2"),
        "I6: long prompt must be redacted BEFORE 180-char truncation: {last_goal}"
    );

    // Malformed stdin fail-open check: must exit 0 and emit valid JSON {}.
    let bad_out = run_cw_with_stdin(
        repo.path(),
        data.path(),
        &["hook", "cursor", "beforeShellExecution"],
        "{not-json",
    );
    assert!(bad_out.status.success(), "cursor hook must fail-open with exit 0");
    let bad_json: Value = serde_json::from_slice(&bad_out.stdout).unwrap();
    assert_eq!(bad_json, serde_json::json!({}));
}

#[test]
fn unix_shell_setup_bash_zsh_fish_idempotent_and_uninstall() {
    let data = TempDir::new().unwrap();
    let repo = TempDir::new().unwrap();
    init_temp_git_repo(repo.path());
    let prof_dir = TempDir::new().unwrap();

    let cases = [
        ("bash", prof_dir.path().join(".bashrc"), "local __cw_ec=$?", "return $__cw_ec"),
        ("zsh", prof_dir.path().join(".zshrc"), "local __cw_ec=$?", "return $__cw_ec"),
        (
            "fish",
            prof_dir.path().join("chronoweave.fish"),
            "set -l __cw_ec $status",
            "return $__cw_ec",
        ),
    ];

    for (shell, profile_path, status_capture, status_return) in cases {
        let orig = format!("# user {shell} config\nexport CUSTOM_VAR=1\n");
        fs::write(&profile_path, &orig).unwrap();
        let prof_str = profile_path.to_string_lossy().into_owned();

        // Dry-run does not modify profile or create backup.
        let dry = run_cw(
            repo.path(),
            data.path(),
            &[
                "setup",
                "--shell",
                shell,
                "--dry-run",
                "--no-start-daemon",
                "--profile",
                &prof_str,
            ],
        );
        assert!(dry.status.success(), "dry-run {shell} failed: {}", String::from_utf8_lossy(&dry.stderr));
        assert_eq!(fs::read_to_string(&profile_path).unwrap(), orig);

        // Real install preserves user content, creates .bak, inserts markers & status preservation.
        let inst = run_cw(
            repo.path(),
            data.path(),
            &[
                "setup",
                "--shell",
                shell,
                "--no-start-daemon",
                "--profile",
                &prof_str,
            ],
        );
        assert!(inst.status.success(), "setup {shell} failed: {}", String::from_utf8_lossy(&inst.stderr));
        let written = fs::read_to_string(&profile_path).unwrap();
        assert!(written.contains("# user "));
        assert!(written.contains("# >>> ChronoWeave Hook >>>"));
        assert!(written.contains(&format!("--source {shell}")));
        if shell == "fish" {
            assert!(
                written.contains("set -lx CW_EMIT_COMMAND"),
                "R1: fish hook must export CW_EMIT_COMMAND via `set -lx` instead of `env`"
            );
            assert!(
                !written.contains("env CW_EMIT_COMMAND"),
                "R1: fish hook must not leak CW_EMIT_COMMAND via `/usr/bin/env` argv"
            );
        } else {
            assert!(written.contains("CW_EMIT_COMMAND="), "{shell} missing env-var emit");
        }
        assert!(!written.contains("--command "), "{shell} leaked command onto argv");
        if shell == "bash" {
            assert!(written.contains("__cw_prompt_done"), "bash missing __cw_prompt_done");
        }
        assert!(written.contains(status_capture), "{shell} missing `{status_capture}`");
        assert!(written.contains(status_return), "{shell} missing `{status_return}`");

        // Uninstall cleanly removes marked block while keeping user config.
        let uninst = run_cw(
            repo.path(),
            data.path(),
            &["uninstall", "--client", shell, "--profile", &prof_str],
        );
        assert!(uninst.status.success());
        let after = fs::read_to_string(&profile_path).unwrap();
        assert!(!after.contains("# >>> ChronoWeave Hook >>>"));
        assert!(after.contains("export CUSTOM_VAR=1"));
    }

    // Fail-open when daemon is NOT running: `cw daemon emit` always exits 0 quickly.
    let emit_out = run_cw(
        repo.path(),
        data.path(),
        &[
            "daemon",
            "emit",
            "--event",
            "end",
            "--source",
            "zsh",
            "--cwd",
            &repo.path().to_string_lossy(),
            "--command",
            "echo fail-open",
            "--exit-code",
            "0",
            "--duration-ms",
            "5",
        ],
    );
    assert!(emit_out.status.success(), "cw daemon emit must fail-open when daemon is stopped");
}

#[test]
fn daemon_emit_records_unix_shell_source_end_to_end() {
    if !daemon_bin_available() {
        assert!(
            std::env::var_os("CI").is_none(),
            "chronoweave-daemon binary must be present alongside cw on CI"
        );
        eprintln!("skipping daemon emit E2E test because chronoweave-daemon binary is not built next to cw");
        return;
    }

    let data = TempDir::new().unwrap();
    let repo = TempDir::new().unwrap();
    init_temp_git_repo(repo.path());
    assert!(run_cw(repo.path(), data.path(), &["init"]).status.success());

    let _guard = DaemonGuard {
        repo: repo.path().to_path_buf(),
        data_dir: data.path().to_path_buf(),
    };
    let start = run_cw(repo.path(), data.path(), &["daemon", "start"]);
    assert!(start.status.success(), "daemon start failed: {}", String::from_utf8_lossy(&start.stderr));

    let cwd_str = repo.path().to_string_lossy().into_owned();
    let emit_start = run_cw(
        repo.path(),
        data.path(),
        &[
            "daemon",
            "emit",
            "--event",
            "start",
            "--source",
            "zsh",
            "--cwd",
            &cwd_str,
            "--command",
            "cargo test --workspace",
            "--session",
            "zsh-999",
        ],
    );
    assert!(emit_start.status.success());

    let emit_end = Command::new(cw_bin())
        .current_dir(repo.path())
        .env("CW_DATA_DIR", data.path())
        .env("CW_EMIT_COMMAND", "cargo test --workspace")
        .args([
            "daemon",
            "emit",
            "--event",
            "end",
            "--source",
            "zsh",
            "--cwd",
            &cwd_str,
            "--session",
            "zsh-999",
            "--exit-code",
            "2",
            "--duration-ms",
            "123",
        ])
        .output()
        .unwrap();
    assert!(emit_end.status.success());

    let db_path = data.path().join("graph.db");
    let mut matched = false;
    for _ in 0..30 {
        let conn = Connection::open(&db_path).unwrap();
        if let Ok((src, code, status)) = conn.query_row(
            "SELECT source, exit_code, status FROM command_runs WHERE source = 'zsh' ORDER BY id DESC LIMIT 1",
            [],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, i32>(1)?, r.get::<_, String>(2)?)),
        ) {
            if src == "zsh" && code == 2 && status == "failed" {
                matched = true;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(matched, "expected `cw daemon emit` via CW_EMIT_COMMAND to persist zsh source with exit_code=2");

    let stop = run_cw(repo.path(), data.path(), &["daemon", "stop"]);
    assert!(stop.status.success());
}

#[cfg(unix)]
#[test]
fn unix_setup_preserves_symlink_and_permissions_0600() {
    use std::os::unix::fs::{symlink, PermissionsExt};

    let data = TempDir::new().unwrap();
    let repo = TempDir::new().unwrap();
    init_temp_git_repo(repo.path());

    let dotfiles = TempDir::new().unwrap();
    let real_rc = dotfiles.path().join("zshrc");
    fs::write(&real_rc, "# stow managed zshrc\nexport FOO=bar\n").unwrap();
    fs::set_permissions(&real_rc, fs::Permissions::from_mode(0o600)).unwrap();

    let home = TempDir::new().unwrap();
    let link_rc = home.path().join(".zshrc");
    symlink(&real_rc, &link_rc).unwrap();
    let link_str = link_rc.to_string_lossy().into_owned();

    let out = run_cw(
        repo.path(),
        data.path(),
        &[
            "setup",
            "--shell",
            "zsh",
            "--no-start-daemon",
            "--profile",
            &link_str,
        ],
    );
    assert!(out.status.success(), "setup failed: {}", String::from_utf8_lossy(&out.stderr));

    // Symlink must stay a symlink and target must retain mode 0600.
    let link_meta = fs::symlink_metadata(&link_rc).unwrap();
    assert!(link_meta.file_type().is_symlink(), "I5: .zshrc symlink was replaced with regular file");
    let real_mode = fs::metadata(&real_rc).unwrap().permissions().mode() & 0o777;
    assert_eq!(real_mode, 0o600, "I5: rc file mode changed from 0600 to {real_mode:o}");
    let updated = fs::read_to_string(&real_rc).unwrap();
    assert!(updated.contains("export FOO=bar"));
    assert!(updated.contains("# >>> ChronoWeave Hook >>>"));
    let bak_mode = fs::metadata(dotfiles.path().join("zshrc.bak"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(bak_mode, 0o600, "R2/R3: backup of 0600 rc must also be 0600, got {bak_mode:o}");
}

#[cfg(unix)]
#[test]
fn unix_setup_refuses_dangling_bak_symlink_without_creating_target() {
    use std::os::unix::fs::{symlink, PermissionsExt};

    let data = TempDir::new().unwrap();
    let repo = TempDir::new().unwrap();
    init_temp_git_repo(repo.path());

    let home = TempDir::new().unwrap();
    let victim_dir = TempDir::new().unwrap();
    let victim_file = victim_dir.path().join(".bash_aliases");

    let rc = home.path().join(".zshrc");
    fs::write(&rc, "# payload\nexport SAFE=1\n").unwrap();
    fs::set_permissions(&rc, fs::Permissions::from_mode(0o600)).unwrap();
    let dangling_bak = home.path().join(".zshrc.bak");
    symlink(&victim_file, &dangling_bak).unwrap();
    let rc_str = rc.to_string_lossy().into_owned();

    let out = run_cw(
        repo.path(),
        data.path(),
        &[
            "setup",
            "--shell",
            "zsh",
            "--no-start-daemon",
            "--profile",
            &rc_str,
        ],
    );
    assert!(out.status.success(), "setup failed: {}", String::from_utf8_lossy(&out.stderr));
    assert!(
        !victim_file.exists(),
        "R3: cw setup followed dangling .bak symlink and created {}",
        victim_file.display()
    );
    assert!(
        fs::symlink_metadata(&dangling_bak)
            .unwrap()
            .file_type()
            .is_symlink(),
        "R3: dangling .bak symlink must not be replaced"
    );
    let rc_mode = fs::metadata(&rc).unwrap().permissions().mode() & 0o777;
    assert_eq!(rc_mode, 0o600, "R2: rc file mode changed from 0600 to {rc_mode:o}");
}
