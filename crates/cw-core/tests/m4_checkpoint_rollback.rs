use std::fs;
use std::path::Path;
use std::process::Command;

use cw_core::cas::CasStore;
use cw_core::checkpoint::{
    create_checkpoint, list_checkpoints, rollback_checkpoint, RollbackOptions,
};
use cw_core::config::CwConfig;
use cw_core::db::{init_db, open_db, register_workspace};
use cw_core::gc::run_gc_with_grace;
use cw_core::git::{normalize_path, read_head_baseline_filtered};
use cw_core::graph::capture_file_revision;
use tempfile::TempDir;

fn init_temp_git_repo(root: &Path) {
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/lib.rs"), "pub fn init() -> i32 { 1 }\r\n").unwrap();
    fs::write(root.join("src/extra.rs"), "pub fn extra() -> i32 { 2 }\n").unwrap();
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

#[test]
fn lossless_checkpoint_and_rollback_restores_exact_crlf_and_safety_backup() {
    let data = TempDir::new().unwrap();
    let repo = TempDir::new().unwrap();
    init_temp_git_repo(repo.path());

    let db_path = data.path().join("graph.db");
    let mut conn = open_db(&db_path).unwrap();
    init_db(&mut conn).unwrap();
    let cas = CasStore::new(data.path().join("objects"), 2 * 1024 * 1024);

    let norm_root = normalize_path(repo.path()).unwrap();
    let now_ms: i64 = 1_780_000_000_000;
    let ws_id = register_workspace(&mut conn, &norm_root, Some("main"), now_ms).unwrap();

    // Lossless CRLF + token-like text that must NOT be redacted inside CAS checkpoints.
    let crlf_bytes = b"pub fn init() -> i32 { 42 }\r\npub const SAMPLE_TOKEN: &str = \"sk-test-raw-value-123456\";\r\n";
    fs::write(repo.path().join("src/lib.rs"), crlf_bytes).unwrap();

    let cp = create_checkpoint(&mut conn, &cas, ws_id, repo.path(), "good-crlf", now_ms).unwrap();
    assert_eq!(cp.label, "good-crlf");
    assert_eq!(cp.file_count, 1);

    // Mutate after checkpoint.
    let broken_bytes = b"pub fn init() -> i32 { 999 }\r\n";
    fs::write(repo.path().join("src/lib.rs"), broken_bytes).unwrap();

    let rb = rollback_checkpoint(
        &mut conn,
        &cas,
        ws_id,
        repo.path(),
        Some("good-crlf"),
        &RollbackOptions::default(),
        now_ms + 1000,
    )
    .unwrap();
    assert_eq!(rb.checkpoint_id, cp.id);
    assert_eq!(rb.restored_files, vec!["src/lib.rs".to_string()]);
    assert!(rb.safety_checkpoint_id.is_some());
    assert_eq!(fs::read(repo.path().join("src/lib.rs")).unwrap(), crlf_bytes);

    // Safety checkpoint allows rolling forward to the pre-rollback state!
    let safety_id = rb.safety_checkpoint_id.unwrap().to_string();
    rollback_checkpoint(
        &mut conn,
        &cas,
        ws_id,
        repo.path(),
        Some(&safety_id),
        &RollbackOptions {
            dry_run: false,
            force: false,
            create_safety_checkpoint: false,
        },
        now_ms + 2000,
    )
    .unwrap();
    assert_eq!(fs::read(repo.path().join("src/lib.rs")).unwrap(), broken_bytes);

    let list = list_checkpoints(&conn, ws_id, 10).unwrap();
    assert_eq!(list.len(), 2);
}

#[test]
fn rollback_resets_post_checkpoint_tracked_and_preserves_untracked_unless_force() {
    let data = TempDir::new().unwrap();
    let repo = TempDir::new().unwrap();
    init_temp_git_repo(repo.path());

    let db_path = data.path().join("graph.db");
    let mut conn = open_db(&db_path).unwrap();
    init_db(&mut conn).unwrap();
    let cas = CasStore::new(data.path().join("objects"), 2 * 1024 * 1024);

    let norm_root = normalize_path(repo.path()).unwrap();
    let now_ms: i64 = 1_780_000_000_000;
    let ws_id = register_workspace(&mut conn, &norm_root, Some("main"), now_ms).unwrap();

    fs::write(repo.path().join("src/lib.rs"), "pub fn v1() {}\n").unwrap();
    let cp = create_checkpoint(&mut conn, &cas, ws_id, repo.path(), "cp1", now_ms).unwrap();

    // Mutate after cp1: modify clean tracked file src/extra.rs, overwrite src/lib.rs, add untracked file.
    fs::write(repo.path().join("src/lib.rs"), "pub fn v2_bad() {}\n").unwrap();
    fs::write(repo.path().join("src/extra.rs"), "pub fn dirty_after_cp() {}\n").unwrap();
    fs::write(repo.path().join("src/untracked_note.rs"), "// keep me\n").unwrap();

    let dry = rollback_checkpoint(
        &mut conn,
        &cas,
        ws_id,
        repo.path(),
        Some("cp1"),
        &RollbackOptions {
            dry_run: true,
            force: false,
            create_safety_checkpoint: true,
        },
        now_ms + 500,
    )
    .unwrap();
    assert!(dry.dry_run);
    assert!(dry.safety_checkpoint_id.is_none());
    assert_eq!(dry.restored_files, vec!["src/lib.rs".to_string()]);
    assert_eq!(dry.reset_to_head_files, vec!["src/extra.rs".to_string()]);
    assert_eq!(
        dry.untouched_untracked_files,
        vec!["src/untracked_note.rs".to_string()]
    );
    // Dry-run must leave disk unchanged.
    assert_eq!(
        fs::read_to_string(repo.path().join("src/lib.rs")).unwrap(),
        "pub fn v2_bad() {}\n"
    );

    // Non-force rollback restores lib.rs, resets extra.rs to HEAD, preserves untracked_note.rs.
    let applied = rollback_checkpoint(
        &mut conn,
        &cas,
        ws_id,
        repo.path(),
        Some("cp1"),
        &RollbackOptions {
            dry_run: false,
            force: false,
            create_safety_checkpoint: true,
        },
        now_ms + 1000,
    )
    .unwrap();
    assert_eq!(applied.checkpoint_id, cp.id);
    assert_eq!(
        fs::read_to_string(repo.path().join("src/lib.rs")).unwrap(),
        "pub fn v1() {}\n"
    );
    let expected_extra = read_head_baseline_filtered(repo.path(), "src/extra.rs")
        .unwrap()
        .unwrap();
    assert_eq!(fs::read(repo.path().join("src/extra.rs")).unwrap(), expected_extra);
    assert!(repo.path().join("src/untracked_note.rs").exists());

    // Force rollback removes post-checkpoint untracked file as well.
    let forced = rollback_checkpoint(
        &mut conn,
        &cas,
        ws_id,
        repo.path(),
        Some("cp1"),
        &RollbackOptions {
            dry_run: false,
            force: true,
            create_safety_checkpoint: false,
        },
        now_ms + 2000,
    )
    .unwrap();
    assert_eq!(forced.deleted_files, vec!["src/untracked_note.rs".to_string()]);
    assert!(!repo.path().join("src/untracked_note.rs").exists());
}

#[test]
fn gc_preserves_blobs_protected_by_live_checkpoint() {
    let data = TempDir::new().unwrap();
    let repo = TempDir::new().unwrap();
    init_temp_git_repo(repo.path());

    let db_path = data.path().join("graph.db");
    let mut conn = open_db(&db_path).unwrap();
    init_db(&mut conn).unwrap();
    let cas = CasStore::new(data.path().join("objects"), 2 * 1024 * 1024);

    let norm_root = normalize_path(repo.path()).unwrap();
    let now_ms: i64 = 1_780_000_000_000;
    let old_ms = now_ms - (45 * 86_400_000);
    let ws_id = register_workspace(&mut conn, &norm_root, Some("main"), old_ms).unwrap();

    fs::write(repo.path().join("src/lib.rs"), "pub fn precious() -> i32 { 77 }\n").unwrap();
    capture_file_revision(
        &mut conn,
        &cas,
        ws_id,
        repo.path(),
        None,
        "hook",
        None,
        "src/lib.rs",
        None,
        old_ms,
    )
    .unwrap();
    let cp = create_checkpoint(&mut conn, &cas, ws_id, repo.path(), "keep-me", now_ms).unwrap();

    // Expire old file_revisions via GC while keeping the newer checkpoint alive.
    let report = run_gc_with_grace(&mut conn, &cas, &CwConfig::default(), now_ms, 0).unwrap();
    assert_eq!(report.expired_revisions, 1);

    // Modify file, then verify rollback still succeeds cleanly from protected CAS blobs!
    fs::write(repo.path().join("src/lib.rs"), "pub fn clobbered() {}\n").unwrap();
    rollback_checkpoint(
        &mut conn,
        &cas,
        ws_id,
        repo.path(),
        Some(&cp.id.to_string()),
        &RollbackOptions::default(),
        now_ms + 1000,
    )
    .unwrap();
    assert_eq!(
        fs::read_to_string(repo.path().join("src/lib.rs")).unwrap(),
        "pub fn precious() -> i32 { 77 }\n"
    );
}
