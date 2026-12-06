use std::fs;
use std::sync::{Arc, Barrier};
use std::thread;

use cw_core::cas::{is_binary_or_non_utf8, is_ignored_dir_path, is_sensitive_path, CasStore};
use cw_core::config::{CliOverrides, CwConfig};
use cw_core::db::{
    checkpoint_truncate_with_retry, forget_by_path, forget_since, init_db, open_db,
    record_file_revision, register_workspace, search_memory, NewFileRevision,
};
#[cfg(windows)]
use cw_core::db::normalize_rel_path;
use cw_core::redactor::SecretRedactor;
use rusqlite::params;
use tempfile::tempdir;

#[test]
fn test_concurrent_fresh_db_open_and_init_without_sqlite_busy() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("fresh_race.db");

    let threads = 4;
    let barrier = Arc::new(Barrier::new(threads));
    let mut handles = Vec::new();

    for idx in 0..threads {
        let p = db_path.clone();
        let b = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            b.wait();
            let mut conn = open_db(&p).expect("open_db on fresh file");
            init_db(&mut conn).expect("init_db on fresh file");
            let ws_id =
                register_workspace(&mut conn, "d:/projects/race", Some("master"), 1000 + idx as i64)
                    .expect("register_workspace");
            assert!(ws_id > 0);
        }));
    }

    for h in handles {
        h.join().expect("join fresh db worker");
    }
}

#[test]
fn test_reverted_detection_with_normalized_rel_path() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("revert.db");
    let mut conn = open_db(&db_path).expect("open_db");
    init_db(&mut conn).expect("init_db");

    let ws_id = register_workspace(&mut conn, "d:/projects/demo", Some("main"), 1_000)
        .expect("register_workspace");

    // Case 1 (I4): mixed slashes/dots (and case on Windows) still correlate as same file and trigger REVERTED
    #[cfg(windows)]
    let raw_rel = r".\src\Auth.rs";
    #[cfg(not(windows))]
    let raw_rel = r".\src\auth.rs";
    let r1 = record_file_revision(
        &mut conn,
        &NewFileRevision {
            workspace_id: ws_id,
            session_id: None,
            source: "claude-code",
            agent_session_id: Some("s1"),
            rel_path: raw_rel,
            prev_blob_hash: Some("h0"),
            new_blob_hash: Some("h1"),
            lines_added: 3,
            lines_removed: 1,
            event_kind: "edit",
            created_at: 2_000,
        },
    )
    .expect("r1");
    assert!(r1.reverted_ids.is_empty());

    let r2 = record_file_revision(
        &mut conn,
        &NewFileRevision {
            workspace_id: ws_id,
            session_id: None,
            source: "claude-code",
            agent_session_id: Some("s1"),
            rel_path: "src/auth.rs",
            prev_blob_hash: Some("h1"),
            new_blob_hash: Some("h0"),
            lines_added: 1,
            lines_removed: 3,
            event_kind: "edit",
            created_at: 3_000,
        },
    )
    .expect("r2");
    assert_eq!(r2.reverted_ids, vec![r1.id]);

    // Case 2: H0 -> H2 -> H3 -> H2 (revert to intermediate H2, keeping H0 -> H2 intact)
    let r3 = record_file_revision(
        &mut conn,
        &NewFileRevision {
            workspace_id: ws_id,
            session_id: None,
            source: "claude-code",
            agent_session_id: Some("s1"),
            rel_path: "src/lib.rs",
            prev_blob_hash: Some("h0"),
            new_blob_hash: Some("h2"),
            lines_added: 5,
            lines_removed: 0,
            event_kind: "edit",
            created_at: 4_000,
        },
    )
    .expect("r3");
    let r4 = record_file_revision(
        &mut conn,
        &NewFileRevision {
            workspace_id: ws_id,
            session_id: None,
            source: "claude-code",
            agent_session_id: Some("s1"),
            rel_path: "src/lib.rs",
            prev_blob_hash: Some("h2"),
            new_blob_hash: Some("h3"),
            lines_added: 2,
            lines_removed: 1,
            event_kind: "edit",
            created_at: 5_000,
        },
    )
    .expect("r4");
    let r5 = record_file_revision(
        &mut conn,
        &NewFileRevision {
            workspace_id: ws_id,
            session_id: None,
            source: "claude-code",
            agent_session_id: Some("s1"),
            rel_path: "src/lib.rs",
            prev_blob_hash: Some("h3"),
            new_blob_hash: Some("h2"),
            lines_added: 1,
            lines_removed: 2,
            event_kind: "edit",
            created_at: 6_000,
        },
    )
    .expect("r5");

    assert_eq!(r5.reverted_ids, vec![r4.id]);

    let r3_reverted: Option<i64> = conn
        .query_row(
            "SELECT reverted_by_rev_id FROM file_revisions WHERE id = ?1",
            params![r3.id],
            |r| r.get(0),
        )
        .expect("query r3");
    assert_eq!(r3_reverted, None);

    #[cfg(windows)]
    assert_eq!(normalize_rel_path(r".\src\Auth.rs"), "src/auth.rs");
}

#[test]
fn test_forget_purges_cas_inside_tx_and_reports_pending_when_wal_busy() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("forget_wal.db");
    let cas = CasStore::new(dir.path().join("objects"), 2 * 1024 * 1024);

    let mut conn = open_db(&db_path).expect("open_db");
    init_db(&mut conn).expect("init_db");

    let ws_id = register_workspace(&mut conn, "d:/projects/forget", Some("main"), 1_000)
        .expect("register_workspace");

    let h0 = cas
        .put_bytes("src/secret_mod.rs", b"fn base() {}")
        .expect("put h0")
        .expect("hash h0");
    let h1 = cas
        .put_bytes("src/secret_mod.rs", b"fn attempt() {}")
        .expect("put h1")
        .expect("hash h1");
    let h_keep = cas
        .put_bytes("src/keep.rs", b"fn keep() {}")
        .expect("put keep")
        .expect("hash keep");

    #[cfg(windows)]
    let secret_rel = r"src\Secret_Mod.rs";
    #[cfg(not(windows))]
    let secret_rel = r"src\secret_mod.rs";
    record_file_revision(
        &mut conn,
        &NewFileRevision {
            workspace_id: ws_id,
            session_id: None,
            source: "claude-code",
            agent_session_id: None,
            rel_path: secret_rel,
            prev_blob_hash: Some(&h0),
            new_blob_hash: Some(&h1),
            lines_added: 1,
            lines_removed: 1,
            event_kind: "edit",
            created_at: 2_000,
        },
    )
    .expect("rev 1");

    record_file_revision(
        &mut conn,
        &NewFileRevision {
            workspace_id: ws_id,
            session_id: None,
            source: "claude-code",
            agent_session_id: None,
            rel_path: "src/keep.rs",
            prev_blob_hash: None,
            new_blob_hash: Some(&h_keep),
            lines_added: 1,
            lines_removed: 0,
            event_kind: "create",
            created_at: 10_000,
        },
    )
    .expect("rev keep");

    // Hold an active read snapshot on another connection so wal_checkpoint(TRUNCATE) returns busy=1.
    let reader = open_db(&db_path).expect("open reader");
    reader
        .execute_batch("BEGIN DEFERRED; SELECT COUNT(*) FROM file_revisions;")
        .expect("pin WAL snapshot");

    let report_busy = forget_by_path(&mut conn, Some(&cas), ws_id, "src/secret_mod.rs")
        .expect("forget_by_path while reader active");
    assert_eq!(report_busy.deleted_blobs, 2);
    assert!(report_busy.wal_busy, "expected wal_busy=true when reader holds snapshot");
    assert!(!report_busy.checkpoint_completed);
    assert!(cas.get_bytes(&h0).expect("get h0").is_none());
    assert!(cas.get_bytes(&h1).expect("get h1").is_none());
    assert!(cas.get_bytes(&h_keep).expect("get keep").is_some());

    // Release reader and verify checkpoint now completes cleanly.
    reader.execute_batch("COMMIT;").expect("release reader");
    drop(reader);
    assert!(checkpoint_truncate_with_retry(&conn).expect("checkpoint after reader closes"));

    assert!(search_memory(&conn, ws_id, "secret_mod", 20)
        .expect("search after forget")
        .is_empty());

    let report_clean =
        forget_since(&mut conn, Some(&cas), ws_id, 9_000).expect("forget_since clean");
    assert_eq!(report_clean.deleted_blobs, 1);
    assert!(report_clean.checkpoint_completed);
    assert!(!report_clean.wal_busy);
    assert!(cas.get_bytes(&h_keep).expect("keep deleted").is_none());
}

#[test]
fn test_search_memory_respects_limit() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("limit.db");
    let mut conn = open_db(&db_path).expect("open_db");
    init_db(&mut conn).expect("init_db");

    let ws_id = register_workspace(&mut conn, "d:/projects/limit", None, 1_000).expect("ws");
    for idx in 0..5 {
        record_file_revision(
            &mut conn,
            &NewFileRevision {
                workspace_id: ws_id,
                session_id: None,
                source: "claude-code",
                agent_session_id: None,
                rel_path: &format!("src/mod_{idx}.rs"),
                prev_blob_hash: None,
                new_blob_hash: Some(&format!("hash_{idx}")),
                lines_added: 1,
                lines_removed: 0,
                event_kind: "create",
                created_at: 2_000 + idx,
            },
        )
        .expect("insert rev");
    }

    assert_eq!(
        search_memory(&conn, ws_id, "mod_", 2).expect("search trigram limit").len(),
        2
    );
    assert_eq!(
        search_memory(&conn, ws_id, "m", 3).expect("search short limit").len(),
        3
    );
}

#[test]
fn test_cas_lossless_denylist_binary_and_traversal_guards() {
    let dir = tempdir().expect("tempdir");
    let cas = CasStore::new(dir.path().join("objects"), 1024);

    let code = b"fn hello() { println!(\"ChronoWeave\"); }\n";
    let h1 = cas
        .put_bytes("src/main.rs", code)
        .expect("put code")
        .expect("stored");
    let h2 = cas
        .put_bytes("src/main.rs", code)
        .expect("put dedup")
        .expect("dedup stored");
    assert_eq!(h1, h2);
    assert_eq!(cas.get_bytes(&h1).expect("get").as_deref(), Some(code.as_slice()));
    assert!(cas.total_size_bytes().expect("size") > 0);

    // Denylist checks including I3 additions
    for sensitive in [
        ".env",
        ".env.local",
        ".envrc",
        ".env-prod",
        ".env_staging",
        "config/.env.production",
        "certs/server.key",
        "tls/ca.pem",
        ".ssh/id_rsa",
        ".ssh/id_ed25519",
        ".npmrc",
        "credentials",
        ".aws/credentials",
        "secrets",
        "secrets.json",
        "credentials.yaml",
    ] {
        assert!(is_sensitive_path(sensitive), "expected sensitive: {sensitive}");
        assert!(
            cas.put_bytes(sensitive, b"SECRET=123").expect("put").is_none(),
            "CAS must reject {sensitive}"
        );
    }

    assert!(!is_sensitive_path(".env.example"));
    assert!(cas
        .put_bytes(".env.example", b"PORT=8080\n")
        .expect("put .env.example")
        .is_some());

    for ignored in ["target/debug/cw.exe", "node_modules/pkg/index.js", ".git/HEAD"] {
        assert!(is_ignored_dir_path(ignored), "expected ignored dir: {ignored}");
        assert!(cas.put_bytes(ignored, b"abc").expect("put ignored").is_none());
    }

    assert!(is_binary_or_non_utf8(b"\xFF\xFEh\x00i\x00"));
    assert!(cas
        .put_bytes("bin/data.txt", b"abc\x00def")
        .expect("put nul")
        .is_none());
    let oversized = vec![b'a'; 2048];
    assert!(cas
        .put_bytes("big.txt", &oversized)
        .expect("put big")
        .is_none());

    assert!(cas.get_bytes("../etc/passwd").is_err());
    assert!(cas.delete_blob("short").is_err());
}

#[test]
fn test_redactor_security_corpus_and_review_probes() {
    let redactor = SecretRedactor::global();

    let secrets: &[(&str, &str, &str)] = &[
        ("aws", "AWS_ACCESS_KEY_ID=AKIAIOSFODNN7EXAMPLE", "AKIAIOSFODNN7EXAMPLE"),
        ("openai", "OPENAI_API_KEY=sk-proj-abcDEF1234567890xyzABC12345", "sk-proj-abcDEF"),
        ("anthropic", "key=sk-ant-api03-abcdefghijklmnopqrstuvwxyz1234", "sk-ant-api03"),
        ("github", "token = ghp_1234567890abcdefghijklmnopqrstuvwxyz", "ghp_123456"),
        ("gitlab", "GL=glpat-1234567890abcdefghij", "glpat-123456"),
        ("slack", "SLACK_BOT=xoxb-123456789012-1234567890123-abcdefghijkl", "xoxb-123456"),
        ("stripe", "STRIPE=sk_live_51AbCdEfGhIjKlMnOpQrStUvWxYz", "sk_live_51Ab"),
        (
            "jwt",
            "auth = eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U",
            "eyJhbGci",
        ),
        ("bearer", "Authorization: Bearer super_secret_bearer_token_987654", "super_secret_bearer"),
        ("db_uri", "DATABASE_URL=postgres://admin:S3cr3tP4ss!@db.internal:5432/prod", "S3cr3tP4ss!"),
        // Review I2 regression probes:
        ("json_password", r#"{"password": "my-json-password-123"}"#, "my-json-password-123"),
        ("json_apikey", r#"{"apiKey": "abc123456789xyz"}"#, "abc123456789xyz"),
        (
            "aws_sts",
            r#"{"SecretAccessKey": "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY", "SessionToken": "FwoGZXIvYXdzEBYaDH9876543210tokenValue"}"#,
            "wJalrXUtnFEMI",
        ),
        (
            "jwt_secret_64hex",
            "JWT_SECRET=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "0123456789abcdef",
        ),
        ("api_key_uuid", "API_KEY=0f5fd819-11fc-44d7-8ea3-5fa394c8b45f", "0f5fd819-11fc"),
        ("short_8char_pwd", "PASSWORD=P@ssw0rd", "P@ssw0rd"),
        ("db_pass", "DB_PASS=hunter2secret", "hunter2secret"),
        ("private_key_kv", "PRIVATE_KEY=supersecretkeyvalue99", "supersecretkeyvalue99"),
        ("signing_key_kv", "SIGNING_KEY=hmac_signing_998877", "hmac_signing_998877"),
        ("cli_password_flag", "psql --host localhost --password MyCliSecret9", "MyCliSecret9"),
        ("redis_empty_user", "redis://:redisPass123@cache.internal:6379/0", "redisPass123"),
        (
            "sqlalchemy_uri",
            "postgresql+psycopg2://svc:pgSecret99@db.local:5432/app",
            "pgSecret99",
        ),
        ("dollar_secret", "PASSWORD=$ecretValue99", "$ecretValue99"),
        (
            "truncated_pem",
            "-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEA1234567890abcdef",
            "MIIEowIBAAKCAQEA",
        ),
    ];

    for &(label, sample, raw_secret) in secrets {
        let res = redactor.redact(sample);
        assert!(
            res.redactions >= 1,
            "expected secret `{label}` to be redacted in `{sample}`"
        );
        assert!(
            res.text.contains("[REDACTED:"),
            "missing [REDACTED:] marker for `{label}`: {}",
            res.text
        );
        assert!(
            !res.text.contains(raw_secret),
            "raw secret leaked for `{label}`: {}",
            res.text
        );
    }

    // Benign corpus must NOT be redacted
    let benign = [
        "commit 707c7f10e23d22d2a9b021f699dee5cafa203b65",
        "blake3_hash = e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
        "session_id = 0f5fd819-11fc-44d7-8ea3-5fa394c8b45f",
        "OPENAI_API_KEY=your_api_key_here",
        "PASSWORD=changeme",
        "TOKEN=${CHRONOWEAVE_TOKEN}",
        "TOKEN=$CHRONOWEAVE_TOKEN",
        "let x = fn_allocate_seq_immediate(&mut conn)?;",
        "API_TOKEN=xxxxxxxxxxxx",
    ];

    for sample in benign {
        let res = redactor.redact(sample);
        assert_eq!(
            res.redactions, 0,
            "false positive redaction on `{sample}` -> `{}` ({:?})",
            res.text, res.matched_rules
        );
    }
}

#[test]
fn test_config_strict_validation_unknown_fields_and_4tier_precedence() {
    let dir = tempdir().expect("tempdir");

    // 1. Unknown key rejected (deny_unknown_fields)
    let bad_key_path = dir.path().join("bad_key.toml");
    fs::write(&bad_key_path, "unknown_option = 42\n").expect("write bad key");
    assert!(CwConfig::load_from(Some(&bad_key_path)).is_err());

    // 2. Zero value rejected
    let zero_path = dir.path().join("zero.toml");
    fs::write(&zero_path, "busy_timeout_ms = 0\n").expect("write zero");
    assert!(CwConfig::load_from(Some(&zero_path)).is_err());

    // 3. Invalid env var returns Err instead of silent ignore
    let good_path = dir.path().join("config.toml");
    fs::write(
        &good_path,
        "default_capsule_tokens = 950\nbusy_timeout_ms = 7500\n",
    )
    .expect("write config.toml");

    std::env::set_var("CW_BUSY_TIMEOUT_MS", "abc");
    let invalid_env = CwConfig::load_from(Some(&good_path));
    std::env::remove_var("CW_BUSY_TIMEOUT_MS");
    assert!(invalid_env.is_err());

    // 4. Precedence: default < config.toml < env < CLI override
    std::env::set_var("CW_DEFAULT_CAPSULE_TOKENS", "1400");
    let cfg_env = CwConfig::load_from(Some(&good_path)).expect("load_from env");
    assert_eq!(cfg_env.default_capsule_tokens, 1400);
    assert_eq!(cfg_env.busy_timeout_ms, 7500);
    assert_eq!(cfg_env.cas_workspace_quota_mb, 500);

    let cfg_cli = CwConfig::load_with_overrides(
        Some(&good_path),
        &CliOverrides {
            default_capsule_tokens: Some(800),
            ..Default::default()
        },
    )
    .expect("load_with_overrides");
    std::env::remove_var("CW_DEFAULT_CAPSULE_TOKENS");
    assert_eq!(cfg_cli.default_capsule_tokens, 800);
}
