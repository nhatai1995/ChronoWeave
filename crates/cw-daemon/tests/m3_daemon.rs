use std::fs;
#[cfg(windows)]
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use cw_core::config::CwConfig;
use cw_core::db::{init_db, open_db, register_workspace};
use cw_core::git::normalize_path;
use cw_core::ipc::{pipe_full_path, DaemonRequest, DaemonResponse};
use cw_daemon::debounce::PathDebouncer;
use cw_daemon::run_daemon_with_shutdown;
use tempfile::TempDir;
use tokio::sync::watch;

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

fn send_pipe(data_dir: &Path, req: &DaemonRequest) -> Result<DaemonResponse, String> {
    let endpoint = pipe_full_path(data_dir);
    let mut payload = serde_json::to_string(req).unwrap();
    payload.push('\n');

    #[cfg(windows)]
    {
        let mut f = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&endpoint)
            .map_err(|e| e.to_string())?;
        f.write_all(payload.as_bytes()).map_err(|e| e.to_string())?;
        f.flush().map_err(|e| e.to_string())?;
        let mut reader = BufReader::new(f);
        let mut line = String::new();
        reader.read_line(&mut line).map_err(|e| e.to_string())?;
        serde_json::from_str::<DaemonResponse>(line.trim()).map_err(|e| e.to_string())
    }
    #[cfg(not(windows))]
    {
        let mut stream =
            std::os::unix::net::UnixStream::connect(&endpoint).map_err(|e| e.to_string())?;
        stream
            .write_all(payload.as_bytes())
            .map_err(|e| e.to_string())?;
        stream.flush().map_err(|e| e.to_string())?;
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).map_err(|e| e.to_string())?;
        serde_json::from_str::<DaemonResponse>(line.trim()).map_err(|e| e.to_string())
    }
}

#[test]
fn path_debouncer_coalesces_and_flushes() {
    let mut debouncer = PathDebouncer::new(Duration::from_millis(200));
    let t0 = Instant::now();
    debouncer.push("src/a.rs", t0);
    debouncer.push("src/a.rs", t0 + Duration::from_millis(50));
    debouncer.push("src/b.rs", t0 + Duration::from_millis(120));

    assert!(debouncer.drain_ready(t0 + Duration::from_millis(150)).is_empty());
    let ready = debouncer.drain_ready(t0 + Duration::from_millis(260));
    assert_eq!(ready, vec![std::path::PathBuf::from("src/a.rs")]);
    assert_eq!(debouncer.len(), 1);

    let flushed = debouncer.flush();
    assert_eq!(flushed, vec![std::path::PathBuf::from("src/b.rs")]);
    assert!(debouncer.is_empty());

    // Max-wait check: continuously updated path still drains once max_wait elapses.
    let mut bounded = PathDebouncer::with_max_wait(
        Duration::from_millis(200),
        Duration::from_millis(500),
    );
    bounded.push("src/hot.log", t0);
    bounded.push("src/hot.log", t0 + Duration::from_millis(150));
    bounded.push("src/hot.log", t0 + Duration::from_millis(300));
    bounded.push("src/hot.log", t0 + Duration::from_millis(450));
    assert!(bounded.drain_ready(t0 + Duration::from_millis(460)).is_empty());
    let evicted = bounded.drain_ready(t0 + Duration::from_millis(520));
    assert_eq!(evicted, vec![std::path::PathBuf::from("src/hot.log")]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_daemon_sddl_singleton_watcher_cmd_reconcile_and_stop() {
    let data = TempDir::new().unwrap();
    let repo = TempDir::new().unwrap();
    init_temp_git_repo(repo.path());

    // Pre-register workspace and create an offline file before daemon boots.
    let db_path = data.path().join("graph.db");
    {
        let mut conn = open_db(&db_path).unwrap();
        init_db(&mut conn).unwrap();
        let norm_root = normalize_path(repo.path()).unwrap();
        register_workspace(&mut conn, &norm_root, Some("main"), 1_780_000_000_000).unwrap();
    }
    fs::write(
        repo.path().join("src/offline_before_boot.rs"),
        "pub fn before() -> i32 { 7 }\n",
    )
    .unwrap();

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let data_dir_clone = data.path().to_path_buf();
    let daemon_task = tokio::spawn(async move {
        run_daemon_with_shutdown(
            data_dir_clone,
            CwConfig::default(),
            shutdown_tx,
            shutdown_rx,
        )
        .await
    });

    // Wait until pipe is live.
    let mut ping_ok = false;
    let mut last_err = String::new();
    for _ in 0..40 {
        if daemon_task.is_finished() {
            let res = daemon_task.await.unwrap();
            panic!("daemon_task exited early: {res:?}");
        }
        match send_pipe(data.path(), &DaemonRequest::Ping) {
            Ok(resp) if resp.ok => {
                ping_ok = true;
                break;
            }
            Ok(resp) => last_err = format!("non-ok resp: {resp:?}"),
            Err(e) => last_err = e,
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(ping_ok, "daemon pipe never became ready: {last_err}");

    // Verify Windows SDDL DACL + FILE_FLAG_FIRST_PIPE_INSTANCE singleton lock, or Unix socket 0600 + flock singleton.
    #[cfg(windows)]
    {
        let sid = cw_daemon::security::current_user_sid_string().unwrap();
        let endpoint = pipe_full_path(data.path());
        let sddl = cw_daemon::security::query_pipe_sddl_for_path(&endpoint).unwrap();
        let owner_and_dacl_ok = (sddl.contains(&format!("O:{sid}")) && sddl.contains(&sid))
            || (sid.ends_with("-500") && sddl.contains("O:LA") && sddl.contains(";;;LA)"));
        assert!(
            owner_and_dacl_ok,
            "expected pipe SDDL `{sddl}` to restrict owner & DACL to current user SID `{sid}`"
        );
        assert!(
            !sddl.contains(";WD)") && !sddl.contains(";AU)") && !sddl.contains(";BU)"),
            "pipe SDDL must not grant broad/remote access: `{sddl}`"
        );

        let second_bind = tokio::net::windows::named_pipe::ServerOptions::new()
            .first_pipe_instance(true)
            .create(&endpoint);
        assert!(
            second_bind.is_err(),
            "second first_pipe_instance bind must fail to enforce singleton"
        );
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::PermissionsExt;

        let dir_mode = fs::metadata(data.path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700, "data_dir must have 0700 permissions on Unix");

        let endpoint = pipe_full_path(data.path());
        let sock_mode = fs::metadata(&endpoint).unwrap().permissions().mode() & 0o777;
        assert_eq!(sock_mode, 0o600, "daemon Unix socket must have 0600 permissions");

        let second_lock = cw_daemon::security::acquire_singleton_lock(data.path(), &endpoint);
        assert!(
            second_lock.is_err_and(|e| e.kind() == std::io::ErrorKind::AlreadyExists),
            "second acquire_singleton_lock must fail with AlreadyExists while daemon is live"
        );

        let second_bind = cw_daemon::pipe::bind_pipe_listener(&endpoint);
        assert!(
            second_bind.is_err_and(|e| e.kind() == std::io::ErrorKind::AlreadyExists),
            "second bind_pipe_listener must return AlreadyExists without unlinking live socket"
        );
        assert!(send_pipe(data.path(), &DaemonRequest::Ping).is_ok_and(|r| r.ok));
    }

    // Verify startup reconciliation captured src/offline_before_boot.rs as offline_change.
    let mut offline_captured = false;
    for _ in 0..30 {
        let conn = open_db(&db_path).unwrap();
        let cnt: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM file_revisions WHERE rel_path = 'src/offline_before_boot.rs' AND event_kind = 'offline_change' AND source = 'daemon'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        if cnt > 0 {
            offline_captured = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(offline_captured, "daemon startup failed to reconcile offline_before_boot.rs");

    // N8: live watcher must ignore files inside an un-slashed `.gitignore` directory rule (`gencode`).
    fs::write(repo.path().join(".gitignore"), "gencode\n").unwrap();
    fs::create_dir_all(repo.path().join("gencode")).unwrap();
    tokio::time::sleep(Duration::from_millis(120)).await;
    fs::write(repo.path().join("gencode/z.txt"), "generated code\n").unwrap();

    // Live file watcher: write a normal file + a sensitive denylist file (.env.prod).
    fs::write(
        repo.path().join("src/manual_notepad.rs"),
        "pub fn manual() -> i32 { 99 }\n",
    )
    .unwrap();
    fs::write(repo.path().join(".env.prod"), "SECRET=super_hidden_value\n").unwrap();

    // N5 batch burst: write 40 files simultaneously and confirm quick batched ingestion.
    fs::create_dir_all(repo.path().join("src/burst")).unwrap();
    for i in 0..40 {
        fs::write(
            repo.path().join(format!("src/burst/f_{i}.rs")),
            format!("pub fn f_{i}() -> i32 {{ {i} }}\n"),
        )
        .unwrap();
    }

    let mut manual_captured = false;
    for _ in 0..45 {
        let conn = open_db(&db_path).unwrap();
        let cnt: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM file_revisions WHERE rel_path = 'src/manual_notepad.rs' AND source = 'daemon'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let burst_cnt: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM file_revisions WHERE rel_path LIKE 'src/burst/%' AND source = 'daemon'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        if cnt > 0 && burst_cnt >= 40 {
            manual_captured = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(manual_captured, "watcher did not capture src/manual_notepad.rs + burst files");

    {
        let conn = open_db(&db_path).unwrap();
        let secret_cnt: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM file_revisions WHERE rel_path LIKE '%.env%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(secret_cnt, 0, ".env.prod must never enter file_revisions");
        let gen_cnt: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM file_revisions WHERE rel_path LIKE 'gencode/%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(gen_cnt, 0, "gencode/z.txt must be ignored by N8 gitignore dir rule");
    }

    // Two quick identical empty-output commands within 2s must BOTH be recorded.
    let cwd_str = repo.path().to_string_lossy().into_owned();
    for offset in [0i64, 150] {
        let r = send_pipe(
            data.path(),
            &DaemonRequest::ShellCmdEnd {
                cwd: cwd_str.clone(),
                command: "git status".to_string(),
                source: None,
                shell_session_id: Some("ps-test-empty".to_string()),
                exit_code: Some(0),
                ok: Some(true),
                started_at: None,
                ended_at: Some(1_780_000_005_000 + offset),
                duration_ms: Some(10),
                output: None,
            },
        )
        .unwrap();
        assert!(r.ok && r.message == "recorded", "unexpected empty cmd resp: {r:?}");
    }

    // ShellCmdStart -> edit -> immediate ShellCmdEnd must flush edit BEFORE command seq.
    let start_resp = send_pipe(
        data.path(),
        &DaemonRequest::ShellCmdStart {
            cwd: cwd_str.clone(),
            command: "cargo test".to_string(),
            shell_session_id: Some("ps-test-1".to_string()),
            started_at: Some(1_780_000_010_000),
        },
    )
    .unwrap();
    assert!(start_resp.ok);

    fs::write(
        repo.path().join("src/flushed_before_cmd.rs"),
        "pub fn flushed() -> bool { true }\n",
    )
    .unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;

    let end_resp = send_pipe(
        data.path(),
        &DaemonRequest::ShellCmdEnd {
            cwd: cwd_str.clone(),
            command: "cargo test".to_string(),
            source: None,
            shell_session_id: Some("ps-test-1".to_string()),
            exit_code: Some(1),
            ok: Some(false),
            started_at: Some(1_780_000_010_000),
            ended_at: Some(1_780_000_010_400),
            duration_ms: Some(400),
            output: Some("error[E0308]: mismatched types\n --> src/flushed_before_cmd.rs:1:1\n".to_string()),
        },
    )
    .unwrap();
    assert!(end_resp.ok);
    assert_eq!(end_resp.message, "recorded");
    assert!(end_resp.version.is_some());

    // I1: duplicate empty prompt record for same shell command within 2s must be suppressed.
    let dup_resp = send_pipe(
        data.path(),
        &DaemonRequest::ShellCmdEnd {
            cwd: cwd_str.clone(),
            command: "cargo test".to_string(),
            source: None,
            shell_session_id: Some("ps-test-1".to_string()),
            exit_code: Some(1),
            ok: Some(false),
            started_at: None,
            ended_at: Some(1_780_000_010_500),
            duration_ms: Some(400),
            output: None,
        },
    )
    .unwrap();
    assert!(dup_resp.ok);
    assert_eq!(dup_resp.message, "ignored");

    // I6: large payload (> 64 KiB, < 256 KiB) must be accepted cleanly over pipe.
    let large_output = "warning line\n".repeat(7000);
    assert!(large_output.len() > 65_536);
    let large_resp = send_pipe(
        data.path(),
        &DaemonRequest::ShellCmdEnd {
            cwd: cwd_str,
            command: "cargo clippy --all-targets".to_string(),
            source: None,
            shell_session_id: Some("ps-test-1".to_string()),
            exit_code: Some(0),
            ok: Some(true),
            started_at: Some(1_780_000_020_000),
            ended_at: Some(1_780_000_020_500),
            duration_ms: Some(500),
            output: Some(large_output),
        },
    )
    .unwrap();
    assert!(large_resp.ok);
    assert_eq!(large_resp.message, "recorded");

    {
        let conn = open_db(&db_path).unwrap();
        let rev_seq: i64 = conn
            .query_row(
                "SELECT seq FROM file_revisions WHERE rel_path = 'src/flushed_before_cmd.rs'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let (cmd_seq, cmd_status, cmd_source): (i64, String, String) = conn
            .query_row(
                "SELECT seq, status, source FROM command_runs WHERE command_redacted = 'cargo test' ORDER BY id DESC LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(cmd_source, "powershell");
        assert_eq!(cmd_status, "failed");
        assert!(
            rev_seq < cmd_seq,
            "forced debounce flush must order file revision seq ({rev_seq}) before command seq ({cmd_seq})"
        );
    }

    // Stop daemon cleanly.
    let stop_resp = send_pipe(data.path(), &DaemonRequest::Stop).unwrap();
    assert!(stop_resp.ok);
    let join_res = tokio::time::timeout(Duration::from_secs(5), daemon_task)
        .await
        .expect("daemon stop timed out")
        .expect("daemon task panicked");
    assert!(join_res.is_ok(), "daemon returned error: {join_res:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn r1_r3_r7_stop_during_reconcile_singleton_and_second_daemon_exit() {
    let data = TempDir::new().unwrap();
    let repo = TempDir::new().unwrap();
    init_temp_git_repo(repo.path());

    let db_path = data.path().join("graph.db");
    {
        let mut conn = open_db(&db_path).unwrap();
        init_db(&mut conn).unwrap();
        let norm = normalize_path(repo.path()).unwrap();
        register_workspace(&mut conn, &norm, Some("main"), 1_780_000_000_000).unwrap();
    }

    // Create 500 offline files before daemon boot so startup reconcile runs across multiple slices.
    fs::create_dir_all(repo.path().join("src/off")).unwrap();
    for i in 0..500 {
        fs::write(
            repo.path().join(format!("src/off/f_{i:03}.rs")),
            format!("pub fn off_{i}() -> i32 {{ {i} }}\n"),
        )
        .unwrap();
    }

    let cfg = CwConfig::default();
    let (tx1, rx1) = watch::channel(false);
    let d_handle1 = tokio::spawn(run_daemon_with_shutdown(
        data.path().to_path_buf(),
        cfg.clone(),
        tx1,
        rx1,
    ));

    let mut ready = false;
    for _ in 0..40 {
        if send_pipe(data.path(), &DaemonRequest::Ping).is_ok_and(|r| r.ok) {
            ready = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(ready, "daemon 1 failed to start");

    // R7: Second same-user daemon must return AlreadyExists (NOT PermissionDenied).
    let (tx_dup, rx_dup) = watch::channel(false);
    let dup_err = run_daemon_with_shutdown(data.path().to_path_buf(), cfg.clone(), tx_dup, rx_dup)
        .await
        .unwrap_err();
    assert_eq!(dup_err.kind(), std::io::ErrorKind::AlreadyExists);

    // R1/R3: Stop mid-reconcile must complete cleanly in < 5 s without losing singleton guarantees.
    let stop_start = Instant::now();
    let stop_resp = send_pipe(data.path(), &DaemonRequest::Stop).unwrap();
    assert!(stop_resp.ok);
    let join1 = tokio::time::timeout(Duration::from_secs(5), d_handle1)
        .await
        .expect("stop mid-reconcile exceeded 5 s")
        .expect("daemon 1 panicked");
    assert!(join1.is_ok(), "daemon 1 exited with error: {join1:?}");
    assert!(
        stop_start.elapsed() < Duration::from_secs(5),
        "stop took {:?}",
        stop_start.elapsed()
    );

    // Immediately start daemon 2, allow reconcile to finish all 500 files, and confirm zero dupes.
    let (tx2, rx2) = watch::channel(false);
    let d_handle2 = tokio::spawn(run_daemon_with_shutdown(
        data.path().to_path_buf(),
        cfg,
        tx2,
        rx2,
    ));

    let mut all_done = false;
    for _ in 0..300 {
        if d_handle2.is_finished() {
            let res = d_handle2.await.expect("daemon 2 panicked");
            panic!("daemon 2 exited early before finishing reconcile: {res:?}");
        }
        let conn = open_db(&db_path).unwrap();
        let cnt: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM file_revisions WHERE rel_path LIKE 'src/off/%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        if cnt >= 500 {
            all_done = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(all_done, "daemon 2 failed to complete batched offline reconcile");

    {
        let conn = open_db(&db_path).unwrap();
        let (total, distinct): (i64, i64) = conn
            .query_row(
                "SELECT COUNT(*), COUNT(DISTINCT rel_path) FROM file_revisions WHERE rel_path LIKE 'src/off/%'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(total, 500);
        assert_eq!(distinct, 500);
    }

    let stop2 = send_pipe(data.path(), &DaemonRequest::Stop).unwrap();
    assert!(stop2.ok);
    let join2 = tokio::time::timeout(Duration::from_secs(3), d_handle2)
        .await
        .expect("daemon 2 stop timed out")
        .expect("daemon 2 panicked");
    assert!(join2.is_ok());
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn m31_bind_pipe_listener_double_bind_probes_same_user() {
    let data = TempDir::new().unwrap();
    let endpoint = pipe_full_path(data.path());

    let _first = cw_daemon::pipe::bind_pipe_listener(&endpoint).unwrap();
    let second_err = cw_daemon::pipe::bind_pipe_listener(&endpoint)
        .err()
        .expect("second bind_pipe_listener must fail");
    assert_eq!(
        second_err.kind(),
        std::io::ErrorKind::AlreadyExists,
        "expected same-user pipe probe to classify double bind as AlreadyExists, got: {second_err:?}"
    );
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn m31_f5_lock_sharing_violation_without_daemon_is_not_already_exists() {
    use std::os::windows::fs::OpenOptionsExt;

    let data = TempDir::new().unwrap();
    let lock_path = data.path().join("daemon.lock");
    let _av_holder = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .share_mode(0)
        .open(&lock_path)
        .unwrap();

    let (tx, rx) = watch::channel(false);
    let err = run_daemon_with_shutdown(data.path().to_path_buf(), CwConfig::default(), tx, rx)
        .await
        .unwrap_err();
    assert_eq!(
        err.kind(),
        std::io::ErrorKind::Other,
        "F5: sharing violation without live daemon must return ErrorKind::Other, got: {err:?}"
    );
    let msg = err.to_string();
    assert!(
        msg.contains("sharing violation") && msg.contains("no chronoweave-daemon responded"),
        "F5: unexpected error diagnostic: {msg}"
    );
}

#[cfg(windows)]
#[test]
fn m31_a8_lock_transient_sharing_violation_recovers_within_1s() {
    use std::os::windows::fs::OpenOptionsExt;

    let data = TempDir::new().unwrap();
    let lock_path = data.path().join("daemon.lock");
    let endpoint = pipe_full_path(data.path());

    let holder = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .share_mode(0)
        .open(&lock_path)
        .unwrap();

    let releaser = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        drop(holder);
    });

    let acquired = cw_daemon::security::acquire_singleton_lock(data.path(), &endpoint);
    let _ = releaser.join();
    assert!(
        acquired.is_ok(),
        "A8: transient 300 ms sharing violation should recover within 1 s retry window: {acquired:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn m31_f3_writer_reconcile_queues_followup_without_watcher() {
    use cw_daemon::writer::{RescanReason, WriterHandle};

    let data = TempDir::new().unwrap();
    let repo = TempDir::new().unwrap();
    init_temp_git_repo(repo.path());

    let norm_root = normalize_path(repo.path()).unwrap();
    let db_path = data.path().join("graph.db");
    let ws_id = {
        let mut conn = open_db(&db_path).unwrap();
        init_db(&mut conn).unwrap();
        register_workspace(&mut conn, &norm_root, Some("main"), 1_780_000_000_000).unwrap()
    };

    fs::create_dir_all(repo.path().join("src/f3")).unwrap();
    for i in 0..640 {
        fs::write(
            repo.path().join(format!("src/f3/f_{i:03}.rs")),
            format!("pub fn f3_{i}() -> i32 {{ {i} }}\n"),
        )
        .unwrap();
    }

    // Drive WriterHandle directly WITHOUT WatcherManager so notify events cannot mask F3.
    let writer = WriterHandle::spawn(data.path().to_path_buf(), CwConfig::default()).unwrap();
    let w1 = writer.clone();
    let r1 = repo.path().to_path_buf();
    let t1 = tokio::spawn(async move {
        w1.reconcile_workspace(ws_id, r1, 1_780_000_001_000).await
    });

    // Wait deterministically until slice 1 has committed (>= 64 files) so ActiveReconcile is proven
    // mid-flight with 9+ slices remaining, then submit CtrlCmd 2 (`second`) -> guaranteed `Ok(0)`.
    let mut slice1_started = false;
    for _ in 0..200 {
        let conn = open_db(&db_path).unwrap();
        let cnt: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM file_revisions WHERE rel_path LIKE 'src/f3/%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        if cnt >= 64 {
            slice1_started = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(slice1_started, "F3 setup: initial reconcile never started slice 1");

    let second = writer
        .reconcile_workspace(ws_id, repo.path().to_path_buf(), 1_780_000_002_000)
        .await
        .unwrap();
    assert_eq!(
        second, 0,
        "F3: second reconcile sent mid-flight must return Ok(0) immediately via queued_match"
    );

    // Write `missed_after_snapshot.rs` AFTER CtrlCmd 2 returned (CtrlCmd 1's candidate list is frozen).
    fs::write(
        repo.path().join("src/missed_after_snapshot.rs"),
        "pub fn missed() -> i32 { 77 }\n",
    )
    .unwrap();
    let first = t1.await.unwrap().unwrap();
    assert!(first >= 640, "expected first reconcile to capture >= 640 files, got {first}");

    let followups = writer.take_rescan_requests();
    assert!(
        followups.contains(&(ws_id, RescanReason::CatchUp)),
        "F3: queued second reconcile during active pass must emit RescanReason::CatchUp, got {followups:?}"
    );
    let pass2 = writer
        .reconcile_workspace(ws_id, repo.path().to_path_buf(), 1_780_000_003_000)
        .await
        .unwrap();
    assert!(
        pass2 >= 1,
        "expected F3 follow-up pass to capture missed_after_snapshot.rs, got {pass2}"
    );

    {
        let conn = open_db(&db_path).unwrap();
        let cnt: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM file_revisions WHERE rel_path = 'src/missed_after_snapshot.rs'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(cnt, 1, "F3 follow-up pass must capture missed_after_snapshot.rs");
    }

    writer.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn m31_f4_error_backoff_state_machine_and_r6_locked_file_peer() {
    use cw_daemon::watcher::{
        next_error_backoff_delay_ms, ErrorBackoffLog, ErrorBackoffState,
    };

    // Exponential schedule check + A1 state machine verification.
    assert_eq!(
        (0..=5).map(next_error_backoff_delay_ms).collect::<Vec<_>>(),
        vec![Some(3000), Some(6000), Some(12000), Some(24000), Some(48000), None]
    );

    let t0 = Instant::now();
    let mut state = ErrorBackoffState::default();

    assert_eq!(
        state.on_error_retry(t0),
        ErrorBackoffLog::EnteredBackoff {
            retry: 1,
            delay_ms: 3000
        }
    );
    // Redundant ErrorRetry and CatchUp signals while backoff timer is active must NOT reset or escalate!
    for _ in 0..5 {
        state.on_catch_up();
        assert_eq!(state.on_error_retry(t0 + Duration::from_millis(500)), ErrorBackoffLog::None);
    }
    assert_eq!(state.retry_count, 1);
    assert_eq!(state.next_rescan_at, Some(t0 + Duration::from_millis(3000)));
    assert!(!state.is_rescan_due(t0 + Duration::from_millis(2999), None));
    assert!(state.is_rescan_due(t0 + Duration::from_millis(3000), None));

    // Advance through remaining retries 2..=5 (6s, 12s, 24s, 48s) -> must log DebugRetry, never Warn spam.
    let mut now = t0 + Duration::from_millis(3000);
    for (idx, expected_ms) in [(2u32, 6000u64), (3, 12000), (4, 24000), (5, 48000)] {
        state.mark_dispatched();
        assert_eq!(
            state.on_error_retry(now),
            ErrorBackoffLog::DebugRetry {
                retry: idx,
                delay_ms: expected_ms
            }
        );
        now += Duration::from_millis(expected_ms);
        assert!(state.is_rescan_due(now, None));
    }

    // Attempt 6 enters 5-minute slow-poll recovery (A1: logs EnteredSlowPoll once & NEVER stops permanently!).
    state.mark_dispatched();
    assert_eq!(
        state.on_error_retry(now),
        ErrorBackoffLog::EnteredSlowPoll { delay_ms: 300_000 }
    );
    assert!(state.pending_rescan);
    let slow_due = now + Duration::from_millis(300_000);
    assert_eq!(state.next_rescan_at, Some(slow_due));

    // Important #2: CatchUp during slow-poll MUST preserve slow_due (never bypass 5m slow-poll timer).
    state.on_catch_up();
    assert_eq!(state.next_rescan_at, Some(slow_due));

    // Subsequent slow-poll intervals stay at 5m and only emit DebugRetry.
    state.mark_dispatched();
    assert_eq!(
        state.on_error_retry(slow_due),
        ErrorBackoffLog::DebugRetry {
            retry: 7,
            delay_ms: 300_000
        }
    );

    // Clean reconcile resets all backoff counters and log flags; then CatchUp clears next_rescan_at.
    state.on_clean_reconcile();
    assert_eq!(state.retry_count, 0);
    assert!(!state.backoff_logged);
    assert!(!state.slow_poll_logged);
    state.on_catch_up();
    assert_eq!(state.next_rescan_at, None);

    // Live daemon R6 test: locked file must not block capture of peer files.
    let data = TempDir::new().unwrap();
    let repo = TempDir::new().unwrap();
    init_temp_git_repo(repo.path());

    let db_path = data.path().join("graph.db");
    {
        let mut conn = open_db(&db_path).unwrap();
        init_db(&mut conn).unwrap();
        let norm = normalize_path(repo.path()).unwrap();
        register_workspace(&mut conn, &norm, Some("main"), 1_780_000_000_000).unwrap();
    }

    fs::write(repo.path().join("src/ok_peer.rs"), "pub fn peer() -> i32 { 1 }\n").unwrap();
    #[cfg(windows)]
    let _locked_guard = {
        use std::os::windows::fs::OpenOptionsExt;
        OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .share_mode(0)
            .open(repo.path().join("src/locked.rs"))
            .unwrap()
    };

    let (tx, rx) = watch::channel(false);
    let d_handle = tokio::spawn(run_daemon_with_shutdown(
        data.path().to_path_buf(),
        CwConfig::default(),
        tx,
        rx,
    ));

    let mut ready = false;
    for _ in 0..40 {
        if send_pipe(data.path(), &DaemonRequest::Ping).is_ok_and(|r| r.ok) {
            ready = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(ready, "daemon failed to start");

    let mut captured_peer = false;
    for _ in 0..60 {
        let conn = open_db(&db_path).unwrap();
        let peer_cnt: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM file_revisions WHERE rel_path = 'src/ok_peer.rs'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        if peer_cnt > 0 {
            captured_peer = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        captured_peer,
        "R6 failed to capture ok_peer.rs while src/locked.rs was exclusively locked"
    );

    let stop = send_pipe(data.path(), &DaemonRequest::Stop).unwrap();
    assert!(stop.ok);
    let join = tokio::time::timeout(Duration::from_secs(3), d_handle)
        .await
        .expect("daemon stop timed out")
        .expect("daemon panicked");
    assert!(join.is_ok());
}
