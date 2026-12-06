use std::collections::HashSet;
use std::fs;
use std::process::Command;
use std::sync::{Arc, Barrier};
use std::thread;

use cw_core::db::{
    allocate_seq_immediate, forget_memory_entity, init_spike_schema, open_db, search_memory,
};
use cw_core::git::{normalize_path, read_head_baseline_filtered};
use rusqlite::params;
use tempfile::tempdir;

#[test]
fn test_sqlite_wal_and_per_connection_pragmas() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("graph.db");

    {
        let mut conn = open_db(&db_path).expect("open_db #1");
        init_spike_schema(&mut conn).expect("init_spike_schema");
    }

    let conn2 = open_db(&db_path).expect("open_db #2");
    let journal_mode: String = conn2
        .pragma_query_value(None, "journal_mode", |r| r.get(0))
        .expect("journal_mode");
    let foreign_keys: i64 = conn2
        .pragma_query_value(None, "foreign_keys", |r| r.get(0))
        .expect("foreign_keys");
    let secure_delete: i64 = conn2
        .pragma_query_value(None, "secure_delete", |r| r.get(0))
        .expect("secure_delete");
    let busy_timeout: i64 = conn2
        .pragma_query_value(None, "busy_timeout", |r| r.get(0))
        .expect("busy_timeout");

    assert_eq!(journal_mode.to_lowercase(), "wal");
    assert_eq!(foreign_keys, 1);
    assert_eq!(secure_delete, 1);
    assert_eq!(busy_timeout, 5000);
}

#[test]
fn test_meta_seq_concurrent_begin_immediate() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("concurrent.db");

    {
        let mut conn = open_db(&db_path).expect("open_db init");
        init_spike_schema(&mut conn).expect("init_spike_schema");
    }

    let thread_count = 4;
    let per_thread = 25;
    let barrier = Arc::new(Barrier::new(thread_count));
    let mut handles = Vec::new();

    for _ in 0..thread_count {
        let path = db_path.clone();
        let b = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            let mut conn = open_db(&path).expect("worker open_db");
            let mut allocated = Vec::with_capacity(per_thread);
            b.wait();
            for _ in 0..per_thread {
                let seq = allocate_seq_immediate(&mut conn).expect("allocate_seq_immediate");
                allocated.push(seq);
            }
            allocated
        }));
    }

    let mut all = HashSet::new();
    for h in handles {
        for seq in h.join().expect("thread join") {
            assert!(all.insert(seq), "duplicate seq allocated: {seq}");
        }
    }

    assert_eq!(all.len(), thread_count * per_thread);
    for expected in 1..=(thread_count * per_thread) as i64 {
        assert!(all.contains(&expected), "missing seq {expected}");
    }
}

#[test]
fn test_fts5_trigram_short_query_special_chars_and_secure_delete() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("fts.db");
    let mut conn = open_db(&db_path).expect("open_db");
    init_spike_schema(&mut conn).expect("init_spike_schema");

    conn.execute(
        "INSERT INTO memory_fts (workspace_id, entity_type, entity_id, content)
         VALUES (?1, ?2, ?3, ?4)",
        params![1_i64, "file_rev", 10_i64, "WorkCapsule db handler a - b foo* AND OR"],
    )
    .expect("insert memory_fts");

    let hits_sub = search_memory(&conn, 1, "Capsule", 20).expect("trigram substring");
    assert_eq!(hits_sub.len(), 1);
    assert_eq!(hits_sub[0].1, 10);

    let hits_short = search_memory(&conn, 1, "db", 20).expect("short keyword LIKE fallback");
    assert_eq!(hits_short.len(), 1);

    for special in ["foo*", "a - b", "AND OR", "\"unclosed", "%_\\"] {
        let res = search_memory(&conn, 1, special, 20);
        assert!(res.is_ok(), "special query failed for `{special}`: {res:?}");
    }

    assert!(forget_memory_entity(&conn, 1, "file_rev", 10).expect("forget_memory_entity"));

    let after_forget_sub = search_memory(&conn, 1, "Capsule", 20).expect("after forget trigram");
    let after_forget_short = search_memory(&conn, 1, "db", 20).expect("after forget short");
    assert!(after_forget_sub.is_empty());
    assert!(after_forget_short.is_empty());
}

#[test]
fn test_git_cat_file_filters_autocrlf_windows() {
    let dir = tempdir().expect("tempdir");
    let repo = dir.path();

    let run_git = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };

    run_git(&["init"]);
    run_git(&["config", "user.name", "ChronoWeave Test"]);
    run_git(&["config", "user.email", "test@chronoweave.local"]);
    run_git(&["config", "core.autocrlf", "true"]);

    let file_path = repo.join("sample.txt");
    fs::write(&file_path, b"line one\r\nline two\r\nline three\r\n").expect("write crlf file");
    run_git(&["add", "sample.txt"]);
    run_git(&["commit", "-m", "init"]);

    // Re-checkout from index to match real Git for Windows working-tree EOLs.
    fs::remove_file(&file_path).expect("remove");
    run_git(&["checkout", "--", "sample.txt"]);

    let working_bytes = fs::read(&file_path).expect("read working tree");
    let head_filtered = read_head_baseline_filtered(repo, "sample.txt")
        .expect("read_head_baseline_filtered")
        .expect("HEAD:sample.txt exists");

    assert_eq!(working_bytes, head_filtered);

    let missing = read_head_baseline_filtered(repo, "does_not_exist.rs")
        .expect("missing file check");
    assert!(missing.is_none());
}

#[test]
fn test_dunce_normalize_path_windows() {
    let dir = tempdir().expect("tempdir");
    let sub = dir.path().join("MixedCaseDir");
    fs::create_dir_all(&sub).expect("create dir");
    let file = sub.join("TestFile.RS");
    fs::write(&file, b"fn main() {}").expect("write file");

    let norm = normalize_path(&file).expect("normalize_path");
    assert!(!norm.starts_with(r"\\?\"), "unexpected verbatim prefix: {norm}");

    #[cfg(windows)]
    {
        let alt = sub
            .parent()
            .expect("parent")
            .join("mixedcasedir")
            .join("testfile.rs");
        let norm_alt = normalize_path(&alt).expect("normalize_path alt case");
        assert_eq!(norm, norm_alt);
        assert_eq!(norm, norm.to_lowercase());
    }
}
