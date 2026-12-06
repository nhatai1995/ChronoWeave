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
use cw_core::git::{
    is_gitignored, normalize_path, read_gitignore_rules, read_head_baseline_filtered,
};
use cw_core::graph::{
    capture_file_revision, reconcile_workspace_offline_changes, record_command_run, NewCommandRun,
};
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

#[test]
fn c1_dirty_binary_file_is_untouched_and_preserved_by_rollback() {
    let data = TempDir::new().unwrap();
    let repo = TempDir::new().unwrap();
    init_temp_git_repo(repo.path());

    // Commit binary asset logo.png.
    let orig_bin = b"\x89PNG\0\x01orig";
    fs::write(repo.path().join("logo.png"), orig_bin).unwrap();
    for args in [&["add", "logo.png"][..], &["commit", "-m", "add bin"]] {
        let out = Command::new("git").arg("-C").arg(repo.path()).args(args).output().unwrap();
        assert!(out.status.success());
    }

    let db_path = data.path().join("graph.db");
    let mut conn = open_db(&db_path).unwrap();
    init_db(&mut conn).unwrap();
    let cas = CasStore::new(data.path().join("objects"), 2 * 1024 * 1024);
    let norm_root = normalize_path(repo.path()).unwrap();
    let now_ms: i64 = 1_780_000_000_000;
    let ws_id = register_workspace(&mut conn, &norm_root, Some("main"), now_ms).unwrap();

    // User edits binary logo.png AND text src/lib.rs, takes checkpoint, edits src/lib.rs further.
    let user_bin = b"\x89PNG\0\x02USER-WORK-UNCOMMITTED";
    fs::write(repo.path().join("logo.png"), user_bin).unwrap();
    fs::write(repo.path().join("src/lib.rs"), "pub fn v_good() {}\r\n").unwrap();

    let cp = create_checkpoint(&mut conn, &cas, ws_id, repo.path(), "cp-bin", now_ms).unwrap();
    assert_eq!(cp.file_count, 1);
    assert_eq!(cp.skipped_files, 1);

    fs::write(repo.path().join("src/lib.rs"), "pub fn v_bad() {}\r\n").unwrap();

    let rb = rollback_checkpoint(
        &mut conn,
        &cas,
        ws_id,
        repo.path(),
        Some("cp-bin"),
        &RollbackOptions::default(),
        now_ms + 1000,
    )
    .unwrap();

    assert_eq!(rb.restored_files, vec!["src/lib.rs".to_string()]);
    assert_eq!(rb.untouched_skipped_files, vec!["logo.png".to_string()]);
    assert!(rb.reset_to_head_files.is_empty());
    assert_eq!(fs::read(repo.path().join("logo.png")).unwrap(), user_bin);
    assert_eq!(
        fs::read_to_string(repo.path().join("src/lib.rs")).unwrap(),
        "pub fn v_good() {}\r\n"
    );
}

#[test]
fn c2_new_untracked_directory_and_rename_checkpoint_rollback_and_reconcile() {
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

    // New untracked directory with file + rename existing tracked file.
    fs::create_dir_all(repo.path().join("nd")).unwrap();
    fs::write(repo.path().join("nd/x.txt"), "inside untracked dir\n").unwrap();
    let mv_out = Command::new("git")
        .arg("-C")
        .arg(repo.path())
        .args(["mv", "src/extra.rs", "src/extra_renamed.rs"])
        .output()
        .unwrap();
    assert!(mv_out.status.success());

    let cp = create_checkpoint(&mut conn, &cas, ws_id, repo.path(), "cp-dir", now_ms).unwrap();
    assert!(cp.file_count >= 2, "expected nd/x.txt and renamed files in manifest");

    // Reconcile must also handle new untracked directories without AccessDenied.
    let rec_count =
        reconcile_workspace_offline_changes(&mut conn, &cas, ws_id, repo.path(), now_ms + 500)
            .unwrap();
    assert!(rec_count >= 1);

    // Mutate nd/x.txt and verify rollback restores it cleanly.
    fs::write(repo.path().join("nd/x.txt"), "clobbered\n").unwrap();
    let rb = rollback_checkpoint(
        &mut conn,
        &cas,
        ws_id,
        repo.path(),
        Some("cp-dir"),
        &RollbackOptions::default(),
        now_ms + 1000,
    )
    .unwrap();
    assert!(rb.restored_files.contains(&"nd/x.txt".to_string()));
    assert_eq!(
        fs::read_to_string(repo.path().join("nd/x.txt")).unwrap(),
        "inside untracked dir\n"
    );
}

#[test]
fn i8_i9_i10_gc_fail_closed_dedup_mtime_and_protected_quota() {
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

    // I9: dedup hit updates mtime.
    let old_text = b"pub fn dedup_mtime_probe() {}\n";
    let h = cas.put_bytes("src/lib.rs", old_text).unwrap().unwrap();
    let blob_path = data
        .path()
        .join("objects")
        .join(&h[0..2])
        .join(format!("{h}.zst"));
    {
        let past = std::time::SystemTime::now() - std::time::Duration::from_secs(120);
        let f = fs::OpenOptions::new().write(true).open(&blob_path).unwrap();
        f.set_modified(past).unwrap();
    }
    let mtime_before = fs::metadata(&blob_path).unwrap().modified().unwrap();
    let h2 = cas.put_bytes("src/lib.rs", old_text).unwrap().unwrap();
    assert_eq!(h, h2);
    let mtime_after = fs::metadata(&blob_path).unwrap().modified().unwrap();
    assert!(mtime_after > mtime_before, "dedup hit must refresh blob mtime");

    // I10: workspace/global quota exceeded ONLY by checkpoint-protected blob must NOT wipe fresh revisions.
    let mut incompressible = Vec::with_capacity(600_000);
    let mut x = 0x1234_5678_9abc_def0u64;
    let alphabet = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_-";
    for col in 0..1_200_000 {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        incompressible.push(alphabet[(x as usize) & 63]);
        if col % 80 == 79 {
            incompressible.push(b'\n');
        }
    }
    fs::write(repo.path().join("src/protected_big.txt"), &incompressible).unwrap();
    capture_file_revision(
        &mut conn,
        &cas,
        ws_id,
        repo.path(),
        None,
        "hook",
        None,
        "src/protected_big.txt",
        None,
        now_ms,
    )
    .unwrap();
    let cp = create_checkpoint(&mut conn, &cas, ws_id, repo.path(), "big-cp", now_ms).unwrap();

    let cfg = CwConfig {
        cas_workspace_quota_mb: 1,
        cas_global_quota_mb: 1,
        retention_days: 30,
        ..CwConfig::default()
    };
    let gc_rep = run_gc_with_grace(&mut conn, &cas, &cfg, now_ms + 1000, 0).unwrap();
    assert_eq!(
        gc_rep.quota_evicted_revisions, 0,
        "quota sweep must not evict revisions when all space is protected by checkpoints"
    );

    // I8: corrupt/missing checkpoint manifest fails closed in GC without deleting CAS blobs.
    cas.delete_blob(&cp.manifest_hash).unwrap();
    let err = run_gc_with_grace(&mut conn, &cas, &cfg, now_ms + 2000, 0).unwrap_err();
    assert!(
        err.to_string().contains("missing from CAS"),
        "expected fail-closed GC error, got: {err}"
    );
}

#[test]
fn s2_s3_gitignore_linear_time_and_command_output_redacted_before_excerpt() {
    let data = TempDir::new().unwrap();
    let repo = TempDir::new().unwrap();
    init_temp_git_repo(repo.path());

    // S2: adversarial wildcard pattern must finish in < 50 ms (zero exponential backtracking)
    // and .git/info/exclude must be honored.
    fs::create_dir_all(repo.path().join(".git/info")).unwrap();
    fs::write(repo.path().join(".git/info/exclude"), "excluded_local.txt\n").unwrap();
    fs::write(
        repo.path().join(".gitignore"),
        "a*a*a*a*a*a*a*a*a*a*a*a*b\n",
    )
    .unwrap();
    let rules = read_gitignore_rules(repo.path());
    let start = std::time::Instant::now();
    let input = "a".repeat(64);
    assert!(!is_gitignored(&input, &rules));
    assert!(is_gitignored("excluded_local.txt", &rules));
    assert!(
        start.elapsed().as_millis() < 50,
        "gitignore glob took too long: {:?}",
        start.elapsed()
    );

    // S3: token straddling the 16 KB head_tail_excerpt cut boundary must be redacted before slicing.
    let db_path = data.path().join("graph.db");
    let mut conn = open_db(&db_path).unwrap();
    init_db(&mut conn).unwrap();
    let norm_root = normalize_path(repo.path()).unwrap();
    let now_ms: i64 = 1_780_000_000_000;
    let ws_id = register_workspace(&mut conn, &norm_root, Some("main"), now_ms).unwrap();

    let pad = "X".repeat(16_370);
    let tail_pad = "Y".repeat(20_000);
    let raw_secret = "sk-ant-api03-9xK2mP7qL4vN8wR1tY5zB3cF6hJ0dG2sM4pQ8rT1uV3wX5yZ";
    let output = format!("{pad} {raw_secret} {tail_pad}");

    let cmd = record_command_run(
        &mut conn,
        &NewCommandRun {
            workspace_id: ws_id,
            session_id: None,
            source: "powershell",
            agent_session_id: Some("s-s3"),
            shell_session_id: Some("s-s3"),
            command_raw: "cargo build",
            cwd: &norm_root,
            exit_code: Some(1),
            started_at: now_ms,
            ended_at: Some(now_ms + 50),
            duration_ms: 50,
            raw_output: &output,
        },
    )
    .unwrap();

    let excerpt: String = conn
        .query_row(
            "SELECT output_excerpt FROM command_runs WHERE id = ?1",
            rusqlite::params![cmd.id],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        !excerpt.contains("sk-ant-api03-") && !excerpt.contains("9xK2mP7qL4vN8wR1"),
        "secret straddling 16 KB truncation cut leaked into output_excerpt"
    );
}
