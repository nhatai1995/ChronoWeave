use cw_core::cas::CasStore;
use cw_core::compiler::{compile_capsule, CompileOptions};
use cw_core::db::{init_db, open_db, open_db_readonly, record_file_revision, register_workspace, NewFileRevision};
use cw_core::extension::{
    export_portable_capsule, import_portable_capsule, validate_portable_capsule, AuditEvent,
    AuditEventKind, AuditSink, ChainedAuditRecord, InMemoryHashChainSink, NoopAuditSink,
    NoopPolicyHook, PolicyAction, PolicyChain, PolicyContext, PolicyDecision, PolicyHook,
    PortableCapsuleExportOptions, GENESIS_AUDIT_HASH,
};
use cw_core::graph::{find_workspace, record_command_run, save_handoff, NewCommandRun};
use rusqlite::params;
use tempfile::TempDir;

struct WarnGitPushHook;
impl PolicyHook for WarnGitPushHook {
    fn evaluate(&self, ctx: &PolicyContext) -> PolicyDecision {
        if let PolicyAction::CommandRun { ref command, .. } = ctx.action {
            if command.contains("git push") {
                return PolicyDecision::Warn {
                    rule_id: "warn-git-push".to_string(),
                    message: "remote push requires review".to_string(),
                };
            }
        }
        PolicyDecision::Allow
    }
}

struct BlockRmRfHook;
impl PolicyHook for BlockRmRfHook {
    fn evaluate(&self, ctx: &PolicyContext) -> PolicyDecision {
        if let PolicyAction::CommandRun { ref command, .. } = ctx.action {
            if command.contains("rm -rf /") {
                return PolicyDecision::Block {
                    rule_id: "deny-rm-rf".to_string(),
                    message: "destructive root wipe blocked".to_string(),
                };
            }
        }
        PolicyDecision::Allow
    }
}

#[test]
fn policy_chain_fail_closed_warn_and_noop() {
    let noop = NoopPolicyHook;
    let base_ctx = |cmd: &str| PolicyContext {
        workspace_root: "/tmp/repo".to_string(),
        source: "claude-code".to_string(),
        agent_session_id: Some("sess-1".to_string()),
        action: PolicyAction::CommandRun {
            command: cmd.to_string(),
            cwd: "/tmp/repo".to_string(),
        },
        timestamp_ms: 1_750_000_000_000,
    };

    assert_eq!(noop.evaluate(&base_ctx("rm -rf /")), PolicyDecision::Allow);

    let chain = PolicyChain::new()
        .with_hook(Box::new(WarnGitPushHook))
        .with_hook(Box::new(BlockRmRfHook));

    let allow_d = chain.evaluate(&base_ctx("cargo test"));
    assert_eq!(allow_d, PolicyDecision::Allow);
    assert!(allow_d.is_allowed());

    let warn_d = chain.evaluate(&base_ctx("git push origin master"));
    assert!(matches!(warn_d, PolicyDecision::Warn { .. }));
    assert!(warn_d.is_allowed());

    let block_d = chain.evaluate(&base_ctx("git push && rm -rf /"));
    assert!(matches!(block_d, PolicyDecision::Block { .. }));
    assert!(block_d.is_blocked());
}

#[test]
fn audit_hash_chain_redacts_secrets_and_detects_tampering() {
    let noop = NoopAuditSink;
    assert!(noop
        .record(AuditEvent {
            seq: 1,
            timestamp_ms: 1_000,
            workspace_id: 1,
            source: "bash".to_string(),
            kind: AuditEventKind::CommandRun,
            subject: "cargo test".to_string(),
            outcome: "ok".to_string(),
            detail: None,
        })
        .is_ok());

    let sink = InMemoryHashChainSink::new();
    sink.record(AuditEvent {
        seq: 1,
        timestamp_ms: 1_750_000_000_000,
        workspace_id: 1,
        source: "claude-code".to_string(),
        kind: AuditEventKind::CommandRun,
        subject: "curl -H 'Authorization: Bearer sk-ant-api03-abcdefghijklmnopqrstuvwxyz0123456789' https://api.example.com".to_string(),
        outcome: "blocked".to_string(),
        detail: Some("leak ghp_1234567890abcdefghijklmnopqrstuvwxyz\x1b[31m".to_string()),
    })
    .unwrap();
    sink.record(AuditEvent {
        seq: 2,
        timestamp_ms: 1_750_000_005_000,
        workspace_id: 1,
        source: "cw".to_string(),
        kind: AuditEventKind::Rollback,
        subject: "clean-auth".to_string(),
        outcome: "restored".to_string(),
        detail: None,
    })
    .unwrap();

    sink.verify().expect("valid chain must verify");
    let records = sink.records();
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].prev_hash, GENESIS_AUDIT_HASH);
    assert_eq!(records[1].prev_hash, records[0].entry_hash);

    // Secrets & ANSI control chars must be scrubbed BEFORE hashing/storing.
    let serialized = serde_json::to_string(&records).unwrap();
    assert!(!serialized.contains("sk-ant-api03"));
    assert!(!serialized.contains("ghp_1234567890"));
    assert!(!serialized.contains("\\u001b"));

    // 1. Tamper field -> entry_hash mismatch.
    let mut tampered = records.clone();
    tampered[0].event.outcome = "allowed".to_string();
    assert!(cw_core::extension::verify_audit_chain(&tampered).is_err());

    // 2. Break genesis prev_hash.
    let mut bad_genesis: Vec<ChainedAuditRecord> = records.clone();
    bad_genesis[0].prev_hash = "f".repeat(64);
    assert!(cw_core::extension::verify_audit_chain(&bad_genesis).is_err());

    // 3. Duplicate/non-monotonic seq.
    let mut bad_seq = records;
    bad_seq[1].event.seq = 1;
    assert!(cw_core::extension::verify_audit_chain(&bad_seq).is_err());
}

#[test]
fn portable_capsule_export_redacts_strips_paths_validates_and_imports_safely() {
    let dir_a = TempDir::new().unwrap();
    let db_a_path = dir_a.path().join("a.db");
    let mut conn_a = open_db(&db_a_path).unwrap();
    init_db(&mut conn_a).unwrap();

    let base_ts = 1_750_000_000_000i64;
    let ws_a_root = r"C:\Users\alice\work\secret-proj";
    let ws_a_id = register_workspace(&mut conn_a, ws_a_root, Some("fix/wal"), base_ts).unwrap();

    // Seed edits (including a reverted dead end and a forced .env row that must be excluded on export).
    record_file_revision(
        &mut conn_a,
        &NewFileRevision {
            workspace_id: ws_a_id,
            session_id: None,
            source: "claude-code",
            agent_session_id: None,
            rel_path: "src/db.rs",
            prev_blob_hash: Some("h0"),
            new_blob_hash: Some("h1"),
            lines_added: 10,
            lines_removed: 2,
            event_kind: "edit",
            created_at: base_ts + 1_000,
        },
    )
    .unwrap();
    record_file_revision(
        &mut conn_a,
        &NewFileRevision {
            workspace_id: ws_a_id,
            session_id: None,
            source: "claude-code",
            agent_session_id: None,
            rel_path: "src/db.rs",
            prev_blob_hash: Some("h1"),
            new_blob_hash: Some("h0"),
            lines_added: 2,
            lines_removed: 10,
            event_kind: "edit",
            created_at: base_ts + 2_000,
        },
    )
    .unwrap();
    conn_a
        .execute(
            "INSERT INTO file_revisions
             (workspace_id, session_id, seq, source, agent_session_id, rel_path, prev_blob_hash, new_blob_hash, lines_added, lines_removed, event_kind, reverted_by_rev_id, created_at)
             VALUES (?1, NULL, 999, 'watcher', NULL, '.env', NULL, 'hsec', 1, 0, 'edit', NULL, ?2)",
            params![ws_a_id, base_ts + 2_500],
        )
        .unwrap();

    record_command_run(
        &mut conn_a,
        &NewCommandRun {
            workspace_id: ws_a_id,
            session_id: None,
            source: "bash",
            agent_session_id: None,
            shell_session_id: None,
            command_raw: r"cargo test --manifest-path C:\Users\alice\work\secret-proj\Cargo.toml --token ghp_abcdefghijklmnopqrstuvwxyz0123456789",
            cwd: ws_a_root,
            exit_code: Some(101),
            started_at: base_ts + 3_000,
            ended_at: Some(base_ts + 3_500),
            duration_ms: 500,
            raw_output: r"error[E0425]: cannot find `wal_lock` in /home/bob/other/repo/src/lib.rs",
        },
    )
    .unwrap();

    save_handoff(
        &mut conn_a,
        ws_a_id,
        Some("fix/wal"),
        "agent",
        r"Fix WAL contention in C:\Users\alice\work\secret-proj\src\db.rs",
        "reproduced with ghp_abcdefghijklmnopqrstuvwxyz0123456789",
        "Use BEGIN IMMEDIATE retry loop",
        base_ts + 4_000,
    )
    .unwrap();

    drop(conn_a);

    // Export strictly over SQLITE_OPEN_READ_ONLY connection.
    let ro_a = open_db_readonly(&db_a_path, 2000).unwrap();
    let ws_a = find_workspace(&ro_a, ws_a_root).unwrap().unwrap();
    let bundle = export_portable_capsule(
        &ro_a,
        &ws_a,
        &PortableCapsuleExportOptions {
            since_hours: Some(24),
            author_label: Some("alice".to_string()),
            title: Some("WAL fix capsule".to_string()),
            ..Default::default()
        },
        base_ts + 5_000,
    )
    .unwrap();

    validate_portable_capsule(&bundle).expect("exported bundle must validate");

    let bundle_json = serde_json::to_string_pretty(&bundle).unwrap();
    assert!(!bundle_json.contains("ghp_abcdefghijklmnopqrstuvwxyz0123456789"));
    assert!(!bundle_json.contains(ws_a_root));
    assert!(!bundle_json.contains("/home/bob"));
    assert!(!bundle_json.contains(r"Users\alice"));
    assert!(!bundle_json.contains("\".env\""));
    assert!(bundle_json.contains("<workspace>"));
    assert!(bundle_json.contains("<home>"));
    assert!(!bundle.payload.reverted_dead_ends.is_empty());

    // Tampered payload fails hash check.
    let mut tampered = bundle.clone();
    tampered.payload.branch = Some("evil".to_string());
    assert!(validate_portable_capsule(&tampered).is_err());

    // Traversal path even with recomputed hash is rejected.
    let mut bad_path = bundle.clone();
    bad_path.payload.edits[0].rel_path = "../../etc/passwd".to_string();
    bad_path.content_hash = bad_path.compute_content_hash().unwrap();
    bad_path.bundle_id = format!("cwc-{}", &bad_path.content_hash[..16]);
    assert!(validate_portable_capsule(&bad_path).is_err());

    // Import into second fresh workspace DB and verify compile_capsule wraps it safely.
    let dir_b = TempDir::new().unwrap();
    let db_b_path = dir_b.path().join("b.db");
    let mut conn_b = open_db(&db_b_path).unwrap();
    init_db(&mut conn_b).unwrap();
    let ws_b_id = register_workspace(&mut conn_b, "/tmp/teammate-repo", Some("main"), base_ts).unwrap();

    let handoff_id =
        import_portable_capsule(&mut conn_b, ws_b_id, &bundle, base_ts + 10_000).unwrap();
    assert!(handoff_id > 0);

    let cas_b = CasStore::new(dir_b.path().join("objects"), 2 * 1024 * 1024);
    let capsule_b = compile_capsule(
        &conn_b,
        &cas_b,
        ws_b_id,
        &CompileOptions {
            max_tokens: 1200,
            now_ms: base_ts + 11_000,
            nonce: None,
            include_diffs: false,
        },
    )
    .unwrap();

    assert!(capsule_b.contains(&bundle.bundle_id));
    assert!(capsule_b.contains("<cw_untrusted_data"));
    assert!(!capsule_b.contains("ghp_abcdefghijklmnopqrstuvwxyz0123456789"));
}
