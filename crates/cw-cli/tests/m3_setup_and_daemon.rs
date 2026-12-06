use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use rusqlite::Connection;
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
    fs::write(root.join("src/lib.rs"), "pub fn add(a: i32, b: i32) -> i32 { a + b }\n").unwrap();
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

#[test]
fn setup_powershell_profile_backup_wrappers_and_uninstall() {
    let data = TempDir::new().unwrap();
    let repo = TempDir::new().unwrap();
    init_temp_git_repo(repo.path());

    let prof_dir = TempDir::new().unwrap();
    let profile_path = prof_dir.path().join("Microsoft.PowerShell_profile.ps1");
    let orig_profile = "# existing user settings\nfunction global:prompt { \"CUSTOM_PS> \" }\n";
    fs::write(&profile_path, orig_profile).unwrap();
    let profile_str = profile_path.to_string_lossy().into_owned();

    // 1. Dry-run must not mutate profile or create backup.
    let dry = run_cw(
        repo.path(),
        data.path(),
        &[
            "setup",
            "--dry-run",
            "--wrap-build",
            "--no-start-daemon",
            "--profile",
            &profile_str,
        ],
    );
    assert!(dry.status.success(), "dry-run failed: {}", String::from_utf8_lossy(&dry.stderr));
    assert_eq!(fs::read_to_string(&profile_path).unwrap(), orig_profile);
    assert!(!prof_dir
        .path()
        .join("Microsoft.PowerShell_profile.ps1.bak")
        .exists());

    // 2. Real install creates .bak, preserves existing content, inserts wrappers.
    let install = run_cw(
        repo.path(),
        data.path(),
        &[
            "setup",
            "--wrap-build",
            "--no-start-daemon",
            "--profile",
            &profile_str,
        ],
    );
    assert!(
        install.status.success(),
        "setup failed: {}",
        String::from_utf8_lossy(&install.stderr)
    );

    let bak_path = prof_dir.path().join("Microsoft.PowerShell_profile.ps1.bak");
    assert_eq!(fs::read_to_string(&bak_path).unwrap(), orig_profile);

    let written = fs::read_to_string(&profile_path).unwrap();
    assert!(written.contains("# existing user settings"));
    assert!(written.contains("# >>> ChronoWeave Hook >>>"));
    assert!(written.contains("NamedPipeClientStream"));
    assert!(written.contains("function global:cargo"));
    assert!(written.contains("function global:npm"));
    assert!(written.contains("function global:pytest"));
    assert!(written.contains("function global:go"));
    assert!(written.contains("function global:dotnet"));

    // Idempotency check + backup preservation (must not clobber .bak).
    fs::write(&bak_path, "sentinel_bak_do_not_overwrite").unwrap();
    let reinstall = run_cw(
        repo.path(),
        data.path(),
        &[
            "setup",
            "--wrap-build",
            "--no-start-daemon",
            "--profile",
            &profile_str,
        ],
    );
    assert!(reinstall.status.success());
    assert_eq!(
        fs::read_to_string(&bak_path).unwrap(),
        "sentinel_bak_do_not_overwrite"
    );

    // 3. Real Windows PowerShell fail-open check (daemon NOT running):
    //    must chain upstream prompt and preserve $LASTEXITCODE == 7!
    #[cfg(windows)]
    {
        let ps_script = format!(
            "$ErrorActionPreference = 'Stop'; . '{}'; cmd /c exit 7; $p = prompt; $saved = $LASTEXITCODE; Write-Output \"PROMPT=$p|CODE=$saved\"",
            profile_str.replace('\'', "''")
        );
        let ps_out = Command::new("powershell.exe")
            .current_dir(repo.path())
            .args(["-NoProfile", "-NonInteractive", "-Command", &ps_script])
            .output()
            .unwrap();
        assert!(
            ps_out.status.success(),
            "powershell check failed: {}",
            String::from_utf8_lossy(&ps_out.stderr)
        );
        let stdout = String::from_utf8_lossy(&ps_out.stdout);
        assert!(
            stdout.contains("PROMPT=CUSTOM_PS> |CODE=7"),
            "unexpected powershell prompt output: {stdout}"
        );
    }

    // 4. Uninstall cleanly strips only the ChronoWeave block.
    let uninst = run_cw(
        repo.path(),
        data.path(),
        &["uninstall", "--client", "powershell", "--profile", &profile_str],
    );
    assert!(uninst.status.success());
    let after = fs::read_to_string(&profile_path).unwrap();
    assert!(!after.contains("# >>> ChronoWeave Hook >>>"));
    assert!(after.contains("# existing user settings"));
}

#[test]
fn daemon_start_status_gc_live_powershell_hook_and_stop() {
    if !daemon_bin_available() {
        eprintln!("skipping daemon subprocess E2E test because chronoweave-daemon binary is not built next to cw");
        return;
    }

    let data = TempDir::new().unwrap();
    let repo = TempDir::new().unwrap();
    init_temp_git_repo(repo.path());
    assert!(run_cw(repo.path(), data.path(), &["init"]).status.success());

    let prof_dir = TempDir::new().unwrap();
    let profile_path = prof_dir.path().join("profile.ps1");
    fs::write(&profile_path, "function global:prompt { \"UPSTREAM> \" }\n").unwrap();
    let profile_str = profile_path.to_string_lossy().into_owned();

    // `cw setup` starts daemon automatically.
    let _guard = DaemonGuard {
        repo: repo.path().to_path_buf(),
        data_dir: data.path().to_path_buf(),
    };
    let setup_out = run_cw(
        repo.path(),
        data.path(),
        &["setup", "--profile", &profile_str],
    );
    assert!(
        setup_out.status.success(),
        "setup failed: {}",
        String::from_utf8_lossy(&setup_out.stderr)
    );

    let status_out = run_cw(repo.path(), data.path(), &["daemon", "status"]);
    assert!(status_out.status.success());
    let status_txt = String::from_utf8_lossy(&status_out.stdout);
    assert!(status_txt.contains("status=running"), "status: {status_txt}");

    // Live PowerShell prompt hook delivery over .NET NamedPipeClientStream!
    #[cfg(windows)]
    {
        let ps_stdin = format!(
            "$ErrorActionPreference = 'Stop'\n. '{}'\ncmd /c echo ps-live-marker\n$p = prompt\nWrite-Output \"PROMPT=$p|CODE=$LASTEXITCODE\"\nexit 0\n",
            profile_str.replace('\'', "''")
        );
        let mut child = Command::new("powershell.exe")
            .current_dir(repo.path())
            .args(["-NoProfile", "-Command", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(ps_stdin.as_bytes())
            .unwrap();
        let ps_out = child.wait_with_output().unwrap();
        assert!(
            ps_out.status.success(),
            "powershell live hook failed: stderr={}, stdout={}",
            String::from_utf8_lossy(&ps_out.stderr),
            String::from_utf8_lossy(&ps_out.stdout)
        );
        let stdout = String::from_utf8_lossy(&ps_out.stdout);
        assert!(
            stdout.contains("PROMPT=UPSTREAM> |CODE=0"),
            "unexpected powershell prompt output: {stdout}"
        );
        let db_path = data.path().join("graph.db");
        let mut recorded = false;
        for _ in 0..30 {
            let conn = Connection::open(&db_path).unwrap();
            let cnt: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM command_runs WHERE source = 'powershell' AND command_redacted LIKE '%ps-live-marker%'",
                    [],
                    |r| r.get(0),
                )
                .unwrap_or(0);
            if cnt > 0 {
                recorded = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let mut rows_debug = Vec::new();
        let conn = Connection::open(&db_path).unwrap();
        let mut stmt = conn
            .prepare("SELECT source, command_redacted, status, cwd FROM command_runs")
            .unwrap();
        let iter = stmt
            .query_map([], |r| {
                Ok(format!(
                    "{}|{}|{}|{}",
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?
                ))
            })
            .unwrap();
        for item in iter.flatten() {
            rows_debug.push(item);
        }
        let log_txt = fs::read_dir(data.path().join("logs"))
            .ok()
            .and_then(|mut it| it.next())
            .and_then(|e| e.ok())
            .and_then(|e| fs::read_to_string(e.path()).ok())
            .unwrap_or_default();
        assert!(
            recorded,
            "live PowerShell prompt hook did not deliver command to chronoweave-daemon; stdout={stdout:?}, rows={rows_debug:?}, log={log_txt:?}"
        );
    }

    let gc_out = run_cw(repo.path(), data.path(), &["daemon", "gc"]);
    assert!(gc_out.status.success());
    assert!(String::from_utf8_lossy(&gc_out.stdout).contains("gc complete:"));

    let stop_out = run_cw(repo.path(), data.path(), &["daemon", "stop"]);
    assert!(stop_out.status.success());

    let status_after = run_cw(repo.path(), data.path(), &["daemon", "status"]);
    assert!(String::from_utf8_lossy(&status_after.stdout).contains("status=stopped"));
}
