use std::fs;
use std::path::Path;
use std::process::Command;

use cw_core::cas::CasStore;
use cw_core::checkpoint::{
    create_checkpoint, create_checkpoint_with_limits, delete_checkpoint, list_checkpoints,
    rollback_checkpoint, CheckpointManifest, RollbackOptions,
};
use cw_core::config::CwConfig;
use cw_core::db::{init_db, open_db, register_workspace};
use cw_core::gc::run_gc_with_grace;
use cw_core::git::{
    is_gitignored, normalize_path, read_gitignore_rules, read_head_baseline_filtered,
    read_head_baseline_filtered_capped, read_head_baselines_batch,
    read_head_baselines_batch_capped,
};
use cw_core::graph::{
    capture_file_revision, capture_file_revisions_batch, reconcile_workspace_offline_changes,
    record_command_run, BatchFileItem, NewCommandRun,
};
use cw_core::redactor::SecretRedactor;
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

    // Verify rename captured BOTH the renamed path and the original path as deleted.
    let manifest_bytes = cas.get_bytes(&cp.manifest_hash).unwrap().unwrap();
    let manifest: CheckpointManifest = serde_json::from_slice(&manifest_bytes).unwrap();
    assert!(
        manifest
            .entries
            .iter()
            .any(|e| e.rel_path == "src/extra_renamed.rs" && e.kind != "deleted"),
        "expected src/extra_renamed.rs in manifest entries: {:?}",
        manifest.entries
    );
    assert!(
        manifest
            .entries
            .iter()
            .any(|e| e.rel_path == "src/extra.rs" && e.kind == "deleted"),
        "expected deleted orig_path src/extra.rs in manifest entries: {:?}",
        manifest.entries
    );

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

    // N3 + I8: live corrupt/missing checkpoint manifest preserves CAS blobs fail-closed
    // without crashing GC, and recovers cleanly via deletion or retention expiration.
    cas.delete_blob(&cp.manifest_hash).unwrap();
    let gc_corrupt = run_gc_with_grace(&mut conn, &cas, &cfg, now_ms + 2000, 0).unwrap();
    assert_eq!(gc_corrupt.corrupt_checkpoints, 1);
    assert_eq!(gc_corrupt.deleted_blobs, 0);

    // Deleting the corrupt checkpoint manually via `delete_checkpoint` unblocks GC immediately.
    let deleted = delete_checkpoint(&mut conn, ws_id, &cp.id.to_string()).unwrap();
    assert_eq!(deleted.id, cp.id);
    let gc_unblocked = run_gc_with_grace(&mut conn, &cas, &cfg, now_ms + 3000, 0).unwrap();
    assert_eq!(gc_unblocked.corrupt_checkpoints, 0);

    // Expired corrupt checkpoints also self-heal during retention instead of wedging GC forever.
    fs::write(repo.path().join("src/lib.rs"), "pub fn expired_corrupt() {}\r\n").unwrap();
    let cp_exp = create_checkpoint(&mut conn, &cas, ws_id, repo.path(), "exp-corrupt", now_ms).unwrap();
    cas.delete_blob(&cp_exp.manifest_hash).unwrap();
    let gc_after_retention =
        run_gc_with_grace(&mut conn, &cas, &cfg, now_ms + 31 * 86_400_000, 0).unwrap();
    assert_eq!(gc_after_retention.corrupt_checkpoints, 0);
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

#[test]
fn n8_gitignore_directory_without_slash_and_parent_exclusion() {
    let repo = TempDir::new().unwrap();
    init_temp_git_repo(repo.path());

    fs::write(
        repo.path().join(".gitignore"),
        "gencode\n!gencode/z.txt\ngencode_glob/*\n!gencode_glob/keep.txt\ndist/\n/root_only.txt\nsrc/**/gen/*.rs\n",
    )
    .unwrap();
    let rules = read_gitignore_rules(repo.path());

    // Parent directory excluded without trailing `/`: cannot be re-included by `!gencode/z.txt`.
    assert!(is_gitignored("gencode/z.txt", &rules));
    assert!(is_gitignored("gencode/sub/a.rs", &rules));

    // Sibling glob excluding children (`dir/*`) allows `!dir/keep.txt` re-inclusion.
    assert!(is_gitignored("gencode_glob/drop.txt", &rules));
    assert!(!is_gitignored("gencode_glob/keep.txt", &rules));

    // Directory-only rule (`dist/`) ignores files under `dist/` but not a root file named `dist`.
    assert!(is_gitignored("dist/app.js", &rules));
    assert!(!is_gitignored("dist", &rules));

    // Anchored root rule and `**` glob.
    assert!(is_gitignored("root_only.txt", &rules));
    assert!(!is_gitignored("sub/root_only.txt", &rules));
    assert!(is_gitignored("src/a/b/gen/mod.rs", &rules));
}

#[test]
fn n5_batch_capture_and_s3_pem_tail_and_rollback_safety_refusal() {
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

    // N5: capture_file_revisions_batch handles tracked HEAD baseline + untracked file in 1 tx.
    fs::write(repo.path().join("src/lib.rs"), "pub fn init() -> i32 { 42 }\r\n").unwrap();
    fs::write(repo.path().join("src/batch_new.rs"), "pub fn b() -> i32 { 1 }\n").unwrap();
    let batch_res = capture_file_revisions_batch(
        &mut conn,
        &cas,
        ws_id,
        repo.path(),
        "daemon",
        &[
            BatchFileItem {
                rel_path: "src/lib.rs".to_string(),
                now_ms,
            },
            BatchFileItem {
                rel_path: "src/batch_new.rs".to_string(),
                now_ms: now_ms + 5,
            },
        ],
        &[],
    )
    .unwrap();
    assert_eq!(batch_res.len(), 2);

    // S3 Low: truncated PEM tail missing BEGIN header must still be redacted.
    let pem_tail = "YWJjZGVmZ2hpamtsbW5vcHFyc3R1dnd4eXo=\nMDEyMzQ1Njc4OUFCQ0RFRkdISUpLTE1O\n-----END RSA PRIVATE KEY-----";
    let redacted = SecretRedactor::global().redact(pem_tail);
    assert!(redacted.redactions >= 1);
    assert!(!redacted.text.contains("-----END RSA PRIVATE KEY-----"));

    // C1 safety refusal: checkpoint saves text `asset.dat`, then user replaces `asset.dat` with binary.
    // Safety backup skips dirty binary file that rollback would overwrite, so rollback blocks unless `force`.
    fs::write(repo.path().join("asset.dat"), "text version\n").unwrap();
    let _cp_txt = create_checkpoint(&mut conn, &cas, ws_id, repo.path(), "cp-txt", now_ms + 10).unwrap();
    fs::write(repo.path().join("asset.dat"), b"\x00\x01\x02BINARY-ASSET").unwrap();

    let blocked = rollback_checkpoint(
        &mut conn,
        &cas,
        ws_id,
        repo.path(),
        Some("cp-txt"),
        &RollbackOptions {
            dry_run: false,
            force: false,
            create_safety_checkpoint: true,
        },
        now_ms + 20,
    );
    assert!(blocked.is_err(), "rollback must refuse clobbering unbacked dirty binary file");
    let forced = rollback_checkpoint(
        &mut conn,
        &cas,
        ws_id,
        repo.path(),
        Some("cp-txt"),
        &RollbackOptions {
            dry_run: false,
            force: true,
            create_safety_checkpoint: true,
        },
        now_ms + 30,
    )
    .unwrap();
    assert!(forced.restored_files.contains(&"asset.dat".to_string()));
}

#[test]
fn r2_batch_head_baselines_spaces_mixed_case_unicode_and_autocrlf() {
    let repo = TempDir::new().unwrap();
    for args in [
        &["init", "-b", "main"][..],
        &["config", "user.email", "dev@example.com"],
        &["config", "user.name", "Dev"],
        &["config", "core.autocrlf", "true"],
    ] {
        let out = Command::new("git").arg("-C").arg(repo.path()).args(args).output().unwrap();
        assert!(out.status.success());
    }

    fs::write(repo.path().join("a"), "file-a-only\nsecond line\n").unwrap();
    fs::write(repo.path().join("a b"), "file-a-b-with-space\nsecond line\n").unwrap();
    fs::write(repo.path().join("My Notes.md"), "# Heading\nline 2\n").unwrap();
    fs::write(repo.path().join("café.txt"), "bonjour\nline 2\n").unwrap();
    for args in [&["add", "."][..], &["commit", "-m", "spaces and unicode"]] {
        let out = Command::new("git").arg("-C").arg(repo.path()).args(args).output().unwrap();
        assert!(out.status.success());
    }

    let notes_query = if cfg!(windows) {
        "my notes.md"
    } else {
        "My Notes.md"
    };
    let queries = vec![
        "a".to_string(),
        "a b".to_string(),
        notes_query.to_string(),
        "café.txt".to_string(),
        "untracked with space.txt".to_string(),
    ];
    let batch = read_head_baselines_batch(repo.path(), &queries).unwrap();

    for q in &queries {
        let lookup = match q.as_str() {
            "my notes.md" => "My Notes.md",
            other => other,
        };
        let expected = read_head_baseline_filtered(repo.path(), lookup).unwrap();
        assert_eq!(
            batch.get(q).cloned().unwrap_or(None),
            expected,
            "batch baseline mismatch for `{q}`"
        );
    }
    assert_ne!(
        batch.get("a").unwrap().as_ref().unwrap(),
        batch.get("a b").unwrap().as_ref().unwrap(),
        "file `a` and `a b` must never cross-contaminate baselines"
    );
    assert_eq!(batch.get("untracked with space.txt").unwrap(), &None);
}

#[test]
fn r4_r5_gitignore_dir_globstar_negation_and_short_pem_tail() {
    let rules = vec!["foo/**".to_string(), "!foo/keep.txt".to_string()];
    assert!(
        !is_gitignored("foo/keep.txt", &rules),
        "R4: `!foo/keep.txt` under `foo/**` must NOT be ignored"
    );
    assert!(is_gitignored("foo/drop.txt", &rules));

    for short_tail in [
        "abc=\n-----END RSA PRIVATE KEY-----",
        "QRSTUVWX==\n-----END PRIVATE KEY-----",
    ] {
        let res = SecretRedactor::global().redact(short_tail);
        assert!(res.redactions >= 1, "R5 failed to redact short PEM tail: {short_tail}");
        assert!(!res.text.contains("PRIVATE KEY-----"));
    }
}

#[test]
fn f1_f2_gitattributes_core_eol_nested_attrs_lone_cr_blob_cap_and_head_cache() {
    let repo = TempDir::new().unwrap();
    for args in [
        &["init", "-b", "main"][..],
        &["config", "user.email", "dev@example.com"],
        &["config", "user.name", "Dev"],
        &["config", "core.autocrlf", "false"],
        &["config", "core.eol", "crlf"],
    ] {
        let out = Command::new("git").arg("-C").arg(repo.path()).args(args).output().unwrap();
        assert!(out.status.success());
    }

    fs::create_dir_all(repo.path().join("sub")).unwrap();
    fs::write(
        repo.path().join(".gitattributes"),
        "* text=auto\n*.lf eol=lf\n*.crlf text eol=crlf\n*.bin binary\n",
    )
    .unwrap();
    fs::write(repo.path().join("sub/.gitattributes"), "*.sub eol=crlf\n").unwrap();

    fs::write(repo.path().join("auto.txt"), b"hello\nworld\n").unwrap();
    fs::write(repo.path().join("explicit.lf"), b"stay\nlf\n").unwrap();
    fs::write(repo.path().join("explicit.crlf"), b"a\rb\nc\n").unwrap();
    fs::write(repo.path().join("lonecr.txt"), b"alpha\rbeta\ngamma\n").unwrap();
    fs::write(repo.path().join("sub/nested.sub"), b"nested\nline2\n").unwrap();
    fs::write(repo.path().join("raw.bin"), b"b1\nb2\n").unwrap();
    fs::write(repo.path().join("small.txt"), b"123456789\n").unwrap();
    fs::write(repo.path().join("big.txt"), "x".repeat(64)).unwrap();

    for args in [&["add", "."][..], &["commit", "-m", "attrs matrix"]] {
        let out = Command::new("git").arg("-C").arg(repo.path()).args(args).output().unwrap();
        assert!(out.status.success());
    }

    let queries: Vec<String> = [
        "auto.txt",
        "explicit.lf",
        "explicit.crlf",
        "lonecr.txt",
        "sub/nested.sub",
        "raw.bin",
    ]
    .into_iter()
    .map(String::from)
    .collect();

    let batch = read_head_baselines_batch(repo.path(), &queries).unwrap();
    for q in &queries {
        let expected = read_head_baseline_filtered(repo.path(), q).unwrap();
        assert_eq!(
            batch.get(q).cloned().unwrap_or(None),
            expected,
            "core.eol=crlf + .gitattributes batch mismatch for `{q}`"
        );
    }
    // Lone CR must prevent CRLF conversion under `* text=auto`, while `eol=crlf` forces LF -> CRLF.
    assert_eq!(
        batch.get("lonecr.txt").unwrap().as_deref(),
        Some(&b"alpha\rbeta\ngamma\n"[..])
    );
    assert_eq!(
        batch.get("explicit.crlf").unwrap().as_deref(),
        Some(&b"a\rb\r\nc\r\n"[..])
    );
    assert_eq!(
        batch.get("sub/nested.sub").unwrap().as_deref(),
        Some(&b"nested\r\nline2\r\n"[..])
    );

    // Switching to core.autocrlf=input must keep LF even with core.eol=crlf and `* text=auto`.
    let out_in = Command::new("git")
        .arg("-C")
        .arg(repo.path())
        .args(["config", "core.autocrlf", "input"])
        .output()
        .unwrap();
    assert!(out_in.status.success());
    let batch_input = read_head_baselines_batch(repo.path(), &queries).unwrap();
    for q in &["auto.txt", "explicit.lf", "lonecr.txt", "raw.bin"] {
        let expected = read_head_baseline_filtered(repo.path(), q).unwrap();
        assert_eq!(
            batch_input.get(*q).cloned().unwrap_or(None),
            expected,
            "autocrlf=input mismatch for `{q}`"
        );
    }

    // Blob size cap skips oversized blobs without OOM and preserves small ones.
    let capped = read_head_baselines_batch_capped(
        repo.path(),
        &["small.txt".to_string(), "big.txt".to_string()],
        16,
    )
    .unwrap();
    assert!(capped.get("small.txt").unwrap().is_some());
    assert_eq!(capped.get("big.txt").unwrap(), &None);

    // Committing a new HEAD must invalidate the cached HEAD tree index automatically.
    fs::write(repo.path().join("small.txt"), b"updated\n").unwrap();
    for args in [&["add", "small.txt"][..], &["commit", "-m", "move head"]] {
        let out = Command::new("git").arg("-C").arg(repo.path()).args(args).output().unwrap();
        assert!(out.status.success());
    }
    let after_commit =
        read_head_baselines_batch(repo.path(), &["small.txt".to_string()]).unwrap();
    assert_eq!(
        after_commit.get("small.txt").unwrap().as_deref(),
        Some(&b"updated\n"[..])
    );
}

#[test]
fn m31_numeric_checkpoint_label_and_checkpoint_cap_check() {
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

    // Numeric label `"20261206"` should be resolvable directly without colliding with ID #1,
    // while `#1` still forces lookup by numeric ID.
    fs::write(repo.path().join("src/lib.rs"), "pub fn numeric_good() -> i32 { 7 }\r\n").unwrap();
    let cp = create_checkpoint(&mut conn, &cas, ws_id, repo.path(), "20261206", now_ms).unwrap();
    assert_eq!(cp.id, 1);
    fs::write(repo.path().join("src/lib.rs"), "pub fn numeric_bad() {}\r\n").unwrap();

    let rb_label = rollback_checkpoint(
        &mut conn,
        &cas,
        ws_id,
        repo.path(),
        Some("20261206"),
        &RollbackOptions {
            dry_run: false,
            force: false,
            create_safety_checkpoint: false,
        },
        now_ms + 100,
    )
    .unwrap();
    assert_eq!(rb_label.checkpoint_id, cp.id);
    assert_eq!(
        fs::read_to_string(repo.path().join("src/lib.rs")).unwrap(),
        "pub fn numeric_good() -> i32 { 7 }\r\n"
    );

    fs::write(repo.path().join("src/lib.rs"), "pub fn numeric_bad2() {}\r\n").unwrap();
    let rb_hash_id = rollback_checkpoint(
        &mut conn,
        &cas,
        ws_id,
        repo.path(),
        Some("#1"),
        &RollbackOptions {
            dry_run: false,
            force: false,
            create_safety_checkpoint: false,
        },
        now_ms + 200,
    )
    .unwrap();
    assert_eq!(rb_hash_id.checkpoint_id, cp.id);

    // N1 ambiguity guard: create checkpoint #2 with numeric label `"1"`, colliding with id #1.
    fs::write(repo.path().join("src/lib.rs"), "pub fn collision_target() -> i32 { 2 }\r\n").unwrap();
    let cp2 = create_checkpoint(&mut conn, &cas, ws_id, repo.path(), "1", now_ms + 250).unwrap();
    assert_eq!(cp2.id, 2);
    let ambig = rollback_checkpoint(
        &mut conn,
        &cas,
        ws_id,
        repo.path(),
        Some("1"),
        &RollbackOptions {
            dry_run: false,
            force: false,
            create_safety_checkpoint: false,
        },
        now_ms + 260,
    )
    .unwrap_err();
    assert_eq!(ambig.kind(), std::io::ErrorKind::InvalidInput);
    assert!(
        ambig.to_string().contains("ambiguous"),
        "expected ambiguity error, got: {ambig}"
    );
    let exact_id = rollback_checkpoint(
        &mut conn,
        &cas,
        ws_id,
        repo.path(),
        Some("#1"),
        &RollbackOptions {
            dry_run: false,
            force: false,
            create_safety_checkpoint: false,
        },
        now_ms + 270,
    )
    .unwrap();
    assert_eq!(exact_id.checkpoint_id, 1);

    // Cap check: 4 dirty files + 1 oversized file under tight limit (max_entries = 2, max_bytes = 512).
    for i in 0..4 {
        fs::write(
            repo.path().join(format!("src/cap_{i}.txt")),
            format!("small file {i}\n"),
        )
        .unwrap();
    }
    fs::write(repo.path().join("src/cap_big.txt"), "B".repeat(2048)).unwrap();

    let capped_cp = create_checkpoint_with_limits(
        &mut conn,
        &cas,
        ws_id,
        repo.path(),
        "capped",
        now_ms + 300,
        2,
        512,
    )
    .unwrap();
    assert!(capped_cp.cap_exceeded);
    assert_eq!(capped_cp.file_count, 2);
    assert!(capped_cp.skipped_files >= 3);
}

#[test]
fn a2_a5_a7_eol_config_matrix_and_filtered_cap() {
    let repo = TempDir::new().unwrap();
    for args in [
        &["init", "-b", "main"][..],
        &["config", "user.email", "dev@example.com"],
        &["config", "user.name", "Dev"],
        &["config", "core.autocrlf", "false"],
    ] {
        let out = Command::new("git").arg("-C").arg(repo.path()).args(args).output().unwrap();
        assert!(out.status.success());
    }

    fs::create_dir_all(repo.path().join("sub")).unwrap();
    fs::write(
        repo.path().join(".gitattributes"),
        "*.txt text=auto\n*.lf eol=lf\n*.crlf text eol=crlf\n*.dat -text\n*.bin binary\n*.huge ident\n",
    )
    .unwrap();
    fs::write(repo.path().join("sub/.gitattributes"), "*.sub eol=crlf\n").unwrap();

    fs::write(repo.path().join("noattr.md"), b"a\nb\n").unwrap();
    fs::write(repo.path().join("plain.txt"), b"a\nb\n").unwrap();
    fs::write(repo.path().join("mixed.txt"), b"a\r\nb\nc\n").unwrap();
    fs::write(repo.path().join("lonecr.txt"), b"alpha\rbeta\ngamma\n").unwrap();
    fs::write(repo.path().join("with space.txt"), b"sp1\nsp2\n").unwrap();
    fs::write(repo.path().join("explicit.lf"), b"lf1\nlf2\n").unwrap();
    fs::write(repo.path().join("explicit.crlf"), b"a\rb\nc\n").unwrap();
    fs::write(repo.path().join("forced_bin.dat"), b"d1\nd2\n").unwrap();
    fs::write(repo.path().join("macro_bin.bin"), b"m1\nm2\n").unwrap();
    fs::write(repo.path().join("sub/nested.sub"), b"n1\nn2\n").unwrap();
    fs::write(repo.path().join("small.txt"), b"tiny\n").unwrap();
    fs::write(repo.path().join("big.txt"), "Z".repeat(64)).unwrap();
    fs::write(repo.path().join("huge.huge"), "A".repeat(1_250_000)).unwrap();

    for args in [&["add", "."][..], &["commit", "-m", "a5 eol matrix"]] {
        let out = Command::new("git").arg("-C").arg(repo.path()).args(args).output().unwrap();
        assert!(out.status.success());
    }

    let queries: Vec<String> = [
        "noattr.md",
        "plain.txt",
        "mixed.txt",
        "lonecr.txt",
        "with space.txt",
        "explicit.lf",
        "explicit.crlf",
        "forced_bin.dat",
        "macro_bin.bin",
        "sub/nested.sub",
    ]
    .into_iter()
    .map(String::from)
    .collect();

    for (autocrlf, core_eol) in [
        ("true", "native"),
        ("yes", "native"),
        ("1", "native"),
        ("2", "native"),
        ("on", "native"),
        ("", "native"),
        ("false", "crlf"),
        ("input", "crlf"),
        ("false", "lf"),
    ] {
        for cfg in [
            ["config", "core.autocrlf", autocrlf],
            ["config", "core.eol", core_eol],
        ] {
            let out = Command::new("git").arg("-C").arg(repo.path()).args(cfg).output().unwrap();
            assert!(out.status.success());
        }

        let batch = read_head_baselines_batch(repo.path(), &queries).unwrap();
        for q in &queries {
            let expected = read_head_baseline_filtered(repo.path(), q).unwrap();
            assert_eq!(
                batch.get(q).cloned().unwrap_or(None),
                expected,
                "A5 mismatch for autocrlf={autocrlf} core.eol={core_eol} path={q}"
            );
        }

        if matches!(autocrlf, "true" | "yes" | "1" | "2" | "on") {
            assert_eq!(
                batch.get("noattr.md").unwrap().as_deref(),
                Some(&b"a\r\nb\r\n"[..]),
                "A2: autocrlf={autocrlf} must convert noattr.md to CRLF"
            );
        } else if autocrlf.is_empty() {
            assert_eq!(
                batch.get("noattr.md").unwrap().as_deref(),
                Some(&b"a\nb\n"[..]),
                "A2: empty `autocrlf =` must keep noattr.md as LF"
            );
        }
    }

    // Subdirectory invocation (`repo_root/sub`) must also match `read_head_baseline_filtered`.
    let sub_root = repo.path().join("sub");
    let sub_batch = read_head_baselines_batch(&sub_root, &["nested.sub".to_string()]).unwrap();
    assert_eq!(
        sub_batch.get("nested.sub").cloned().unwrap_or(None),
        read_head_baseline_filtered(&sub_root, "nested.sub").unwrap()
    );

    // A7: streaming filtered fallback respects `max_file_bytes` without hanging or loading > 1 MB blobs.
    assert!(read_head_baseline_filtered_capped(repo.path(), "small.txt", 16)
        .unwrap()
        .is_some());
    assert_eq!(
        read_head_baseline_filtered_capped(repo.path(), "big.txt", 16).unwrap(),
        None
    );

    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let repo_clone = repo.path().to_path_buf();
    std::thread::spawn(move || {
        let res = read_head_baseline_filtered_capped(&repo_clone, "huge.huge", 4096)
            .map(|o| o.is_none());
        let _ = tx.send(res);
    });
    let huge_res = rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("A7: read_head_baseline_filtered_capped hung on > 1 MB filtered blob")
        .unwrap();
    assert!(huge_res, "A7: > 1 MB filtered blob must return Ok(None)");
}
