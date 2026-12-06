use std::fs;
use std::process::Command;

use cw_core::cas::CasStore;
use cw_core::config::CwConfig;
use cw_core::db::{init_db, open_db, search_memory};
use cw_core::gc::{run_gc, run_gc_with_grace};
use cw_core::git::{is_gitignored, normalize_path, read_gitignore_rules};
use cw_core::graph::{
    capture_file_revision, compute_unified_diff, reconcile_workspace_offline_changes,
    record_command_run, save_handoff, NewCommandRun,
};
use tempfile::TempDir;

fn init_temp_git_repo(root: &std::path::Path) {
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/lib.rs"), "pub fn base() -> i32 { 1 }\n").unwrap();
    fs::write(root.join("src/old.rs"), "pub fn old_fn() -> i32 { 2 }\n").unwrap();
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

fn incompressible_text(seed: u64, approx_bytes: usize) -> Vec<u8> {
    let mut x = seed ^ 0x9E37_79B9_7F4A_7C15;
    let alphabet = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_-";
    let mut out = Vec::with_capacity(approx_bytes + 64);
    let mut col = 0usize;
    while out.len() < approx_bytes {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        let ch = alphabet[(x as usize) & 63];
        out.push(ch);
        col += 1;
        if col >= 80 {
            out.push(b'\n');
            col = 0;
        }
    }
    out.push(b'\n');
    out
}

#[test]
fn retention_gc_purges_expired_records_links_fts_and_blobs() {
    let data = TempDir::new().unwrap();
    let repo = TempDir::new().unwrap();
    init_temp_git_repo(repo.path());

    let db_path = data.path().join("graph.db");
    let mut conn = open_db(&db_path).unwrap();
    init_db(&mut conn).unwrap();
    let cas = CasStore::new(data.path().join("objects"), 4 * 1024 * 1024);

    let norm_root = normalize_path(repo.path()).unwrap();
    let now_ms: i64 = 1_780_000_000_000;
    let old_ms: i64 = now_ms - (40 * 86_400_000);
    let fresh_ms: i64 = now_ms - 86_400_000;
    let ws_id = cw_core::db::register_workspace(&mut conn, &norm_root, Some("main"), old_ms).unwrap();

    fs::write(repo.path().join("src/expired.rs"), "pub fn expired_token_xyz() {}\n").unwrap();
    let old_rev = capture_file_revision(
        &mut conn,
        &cas,
        ws_id,
        repo.path(),
        None,
        "hook",
        None,
        "src/expired.rs",
        None,
        old_ms,
    )
    .unwrap()
    .unwrap();

    record_command_run(
        &mut conn,
        &NewCommandRun {
            workspace_id: ws_id,
            session_id: None,
            source: "hook",
            agent_session_id: Some("s-old"),
            shell_session_id: None,
            command_raw: "cargo test expired_marker_999",
            cwd: &norm_root,
            exit_code: Some(1),
            started_at: old_ms,
            ended_at: Some(old_ms + 50),
            duration_ms: 50,
            raw_output: "error in src/expired.rs",
        },
    )
    .unwrap();
    save_handoff(
        &mut conn,
        ws_id,
        Some("main"),
        "user",
        "expired_handoff_marker",
        "old",
        "old",
        old_ms,
    )
    .unwrap();

    // Fresh activity (1 day old) must survive retention=30d.
    fs::write(repo.path().join("src/fresh.rs"), "pub fn fresh_fn_keep() {}\n").unwrap();
    let fresh_rev = capture_file_revision(
        &mut conn,
        &cas,
        ws_id,
        repo.path(),
        None,
        "hook",
        None,
        "src/fresh.rs",
        None,
        fresh_ms,
    )
    .unwrap()
    .unwrap();

    let cfg = CwConfig {
        retention_days: 30,
        ..CwConfig::default()
    };
    let report = run_gc(&mut conn, &cas, &cfg, now_ms).unwrap();
    assert_eq!(report.expired_revisions, 1);
    assert_eq!(report.expired_commands, 1);
    assert!(report.deleted_blobs >= 1);
    assert!(report.wal_checkpoint_completed);

    assert!(search_memory(&conn, ws_id, "src/expired.rs", 10)
        .unwrap()
        .is_empty());
    assert!(search_memory(&conn, ws_id, "expired_marker_999", 10)
        .unwrap()
        .is_empty());
    assert!(search_memory(&conn, ws_id, "expired_handoff_marker", 10)
        .unwrap()
        .is_empty());
    assert!(!search_memory(&conn, ws_id, "src/fresh.rs", 10)
        .unwrap()
        .is_empty());

    let old_hash = conn
        .query_row(
            "SELECT COUNT(*) FROM file_revisions WHERE id = ?1",
            rusqlite::params![old_rev.id],
            |r| r.get::<_, i64>(0),
        )
        .unwrap();
    assert_eq!(old_hash, 0);
    let fresh_count = conn
        .query_row(
            "SELECT COUNT(*) FROM file_revisions WHERE id = ?1",
            rusqlite::params![fresh_rev.id],
            |r| r.get::<_, i64>(0),
        )
        .unwrap();
    assert_eq!(fresh_count, 1);

    // Unreferenced old blob must be physically deleted from CAS.
    let links_left: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM causal_links WHERE workspace_id = ?1",
            rusqlite::params![ws_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(links_left, 0);
}

#[test]
fn disk_quota_gc_evicts_oldest_and_unified_diff_gracefully_handles_missing_blobs() {
    let data = TempDir::new().unwrap();
    let repo = TempDir::new().unwrap();
    init_temp_git_repo(repo.path());

    let db_path = data.path().join("graph.db");
    let mut conn = open_db(&db_path).unwrap();
    init_db(&mut conn).unwrap();
    let cas = CasStore::new(data.path().join("objects"), 2 * 1024 * 1024);

    let norm_root = normalize_path(repo.path()).unwrap();
    let now_ms: i64 = 1_780_000_000_000;
    let ws_id = cw_core::db::register_workspace(&mut conn, &norm_root, Some("main"), now_ms).unwrap();

    let mut hashes = Vec::new();
    for i in 0..4u64 {
        let content = incompressible_text(i + 1, 450_000);
        let rel = format!("src/big_{i}.txt");
        fs::write(repo.path().join(&rel), &content).unwrap();
        capture_file_revision(
            &mut conn,
            &cas,
            ws_id,
            repo.path(),
            None,
            "daemon",
            None,
            &rel,
            None,
            now_ms + (i as i64) * 1000,
        )
        .unwrap()
        .unwrap();
        let h = blake3::hash(&content).to_hex().to_string();
        hashes.push(h);
    }

    assert!(cas.total_size_bytes().unwrap() > 1024 * 1024);

    let cfg = CwConfig {
        cas_workspace_quota_mb: 1,
        cas_global_quota_mb: 1,
        retention_days: 30,
        ..CwConfig::default()
    };
    let report = run_gc(&mut conn, &cas, &cfg, now_ms + 10_000).unwrap();
    assert!(report.quota_evicted_revisions >= 1);
    assert!(report.total_bytes_after <= 1024 * 1024);

    // Oldest blob was evicted while newest blob remains.
    assert!(cas.get_bytes(&hashes[0]).unwrap().is_none());
    assert!(cas.get_bytes(&hashes[3]).unwrap().is_some());

    // Diff engine must return None cleanly when an anchor blob was evicted by quota GC.
    assert_eq!(
        compute_unified_diff(&cas, Some(&hashes[0]), Some(&hashes[3]), 40),
        None
    );
}

#[test]
fn orphan_cas_sweep_and_offline_reconcile_and_gitignore() {
    let data = TempDir::new().unwrap();
    let repo = TempDir::new().unwrap();
    init_temp_git_repo(repo.path());

    fs::write(
        repo.path().join(".gitignore"),
        "*.log\n!keep.log\ndist/\n/root_only.txt\nsrc/**/gen/*.rs\n",
    )
    .unwrap();
    for args in [&["add", ".gitignore"][..], &["commit", "-m", "add gitignore"]] {
        let out = Command::new("git").arg("-C").arg(repo.path()).args(args).output().unwrap();
        assert!(out.status.success(), "git {args:?} failed");
    }
    let rules = read_gitignore_rules(repo.path());
    assert!(is_gitignored("app.log", &rules));
    assert!(is_gitignored("sub/err.log", &rules));
    assert!(!is_gitignored("keep.log", &rules));
    assert!(is_gitignored("dist/bundle.js", &rules));
    assert!(is_gitignored("nested/dist/bundle.js", &rules));
    assert!(is_gitignored("root_only.txt", &rules));
    assert!(!is_gitignored("nested/root_only.txt", &rules));
    assert!(is_gitignored("src/a/gen/foo.rs", &rules));
    assert!(!is_gitignored("src/lib.rs", &rules));

    let db_path = data.path().join("graph.db");
    let mut conn = open_db(&db_path).unwrap();
    init_db(&mut conn).unwrap();
    let cas = CasStore::new(data.path().join("objects"), 2 * 1024 * 1024);
    let norm_root = normalize_path(repo.path()).unwrap();
    let now_ms: i64 = 1_780_000_000_000;
    let ws_id = cw_core::db::register_workspace(&mut conn, &norm_root, Some("main"), now_ms).unwrap();

    // Seed an orphan CAS blob with no SQLite revision referencing it.
    let orphan_hash = cas
        .put_bytes("src/orphan.rs", b"pub fn orphan() {}\n")
        .unwrap()
        .unwrap();
    let gc_rep = run_gc_with_grace(&mut conn, &cas, &CwConfig::default(), now_ms, 0).unwrap();
    assert_eq!(gc_rep.deleted_blobs, 1);
    assert!(cas.get_bytes(&orphan_hash).unwrap().is_none());

    // Capture src/old.rs before going offline, then delete it + edit src/lib.rs + create new file.
    capture_file_revision(
        &mut conn,
        &cas,
        ws_id,
        repo.path(),
        None,
        "hook",
        None,
        "src/old.rs",
        None,
        now_ms,
    )
    .unwrap();
    fs::remove_file(repo.path().join("src/old.rs")).unwrap();
    fs::write(repo.path().join("src/lib.rs"), "pub fn base() -> i32 { 42 }\n").unwrap();
    fs::write(repo.path().join("src/offline_added.rs"), "pub fn added() {}\n").unwrap();
    fs::write(repo.path().join("ignored.log"), "noise\n").unwrap();

    let count =
        reconcile_workspace_offline_changes(&mut conn, &cas, ws_id, repo.path(), now_ms + 5000)
            .unwrap();
    assert_eq!(count, 3);

    // Second pass with no new changes must record 0 revisions.
    let second =
        reconcile_workspace_offline_changes(&mut conn, &cas, ws_id, repo.path(), now_ms + 6000)
            .unwrap();
    assert_eq!(second, 0);

    let offline_kinds: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM file_revisions WHERE workspace_id = ?1 AND event_kind = 'offline_change' AND source = 'daemon'",
            rusqlite::params![ws_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(offline_kinds, 3);
}
