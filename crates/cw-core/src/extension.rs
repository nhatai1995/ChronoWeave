//! MIT-licensed extension seams (`PolicyHook`, `AuditSink`, and `PortableCapsule` `.cwc` codec).
//!
//! External commercial or enterprise crates (e.g., `ChronoWeave-Pro`) consume `cw-core` as a
//! library dependency and plug into these traits/codecs without forking `cw-core`.

use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};

use regex::Regex;
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};

use crate::cas::is_sensitive_path;
use crate::compiler::egress_redact;
use crate::db::normalize_rel_path;
use crate::graph::{latest_handoff, save_handoff, WorkspaceInfo};
use crate::query::format_utc_ms;

// ============================================================================
// 1. PolicyHook (Pre-execution guardrails seam)
// ============================================================================

/// Action subject to pre-execution policy evaluation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PolicyAction {
    CommandRun { command: String, cwd: String },
    FileWrite { rel_path: String },
    FileDelete { rel_path: String },
    Rollback { checkpoint_label: String },
    CapsuleExport { include_diffs: bool },
}

/// Metadata passed to a [`PolicyHook`] before executing a gated action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyContext {
    pub workspace_root: String,
    pub source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_session_id: Option<String>,
    pub action: PolicyAction,
    pub timestamp_ms: i64,
}

/// Deterministic decision returned by a [`PolicyHook`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum PolicyDecision {
    Allow,
    Warn { rule_id: String, message: String },
    Block { rule_id: String, message: String },
}

impl PolicyDecision {
    pub fn is_blocked(&self) -> bool {
        matches!(self, Self::Block { .. })
    }

    pub fn is_allowed(&self) -> bool {
        !self.is_blocked()
    }
}

/// Extension trait for evaluating pre-execution safety/compliance policies.
pub trait PolicyHook: Send + Sync {
    fn evaluate(&self, ctx: &PolicyContext) -> PolicyDecision;
}

/// Default open-core [`PolicyHook`] that permits all actions without side effects.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopPolicyHook;

impl PolicyHook for NoopPolicyHook {
    fn evaluate(&self, _ctx: &PolicyContext) -> PolicyDecision {
        PolicyDecision::Allow
    }
}

/// Evaluates an ordered chain of [`PolicyHook`]s, failing closed on the first `Block`
/// and returning the first `Warn` if no hook blocks.
#[derive(Default)]
pub struct PolicyChain {
    hooks: Vec<Box<dyn PolicyHook>>,
}

impl PolicyChain {
    pub fn new() -> Self {
        Self { hooks: Vec::new() }
    }

    pub fn with_hook(mut self, hook: Box<dyn PolicyHook>) -> Self {
        self.hooks.push(hook);
        self
    }

    pub fn push(&mut self, hook: Box<dyn PolicyHook>) {
        self.hooks.push(hook);
    }
}

impl PolicyHook for PolicyChain {
    fn evaluate(&self, ctx: &PolicyContext) -> PolicyDecision {
        let mut first_warn: Option<PolicyDecision> = None;
        for hook in &self.hooks {
            match hook.evaluate(ctx) {
                d @ PolicyDecision::Block { .. } => return d,
                w @ PolicyDecision::Warn { .. } => {
                    if first_warn.is_none() {
                        first_warn = Some(w);
                    }
                }
                PolicyDecision::Allow => {}
            }
        }
        first_warn.unwrap_or(PolicyDecision::Allow)
    }
}

// ============================================================================
// 2. AuditSink (Hash-chained tamper-evident audit seam)
// ============================================================================

/// 64-zero hex sentinel used as `prev_hash` for the first entry in an audit hash chain.
pub const GENESIS_AUDIT_HASH: &str =
    "0000000000000000000000000000000000000000000000000000000000000000";

/// Classification of auditable ChronoWeave / coding-agent actions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuditEventKind {
    CommandRun,
    FileWrite,
    FileDelete,
    PolicyBlocked,
    PolicyWarned,
    Rollback,
    CapsuleExport,
    CapsuleImport,
    Forget,
}

/// Single sanitized audit event payload (all strings scrubbed before persistence/hashing).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditEvent {
    pub seq: u64,
    pub timestamp_ms: i64,
    pub workspace_id: i64,
    pub source: String,
    pub kind: AuditEventKind,
    pub subject: String,
    pub outcome: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Entry in a BLAKE3 hash-chained audit log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChainedAuditRecord {
    pub prev_hash: String,
    pub event: AuditEvent,
    pub entry_hash: String,
}

/// Validation failure returned by [`verify_audit_chain`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditChainError {
    pub index: usize,
    pub reason: String,
}

impl std::fmt::Display for AuditChainError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "audit chain invalid at entry {}: {}", self.index, self.reason)
    }
}

impl std::error::Error for AuditChainError {}

fn strip_control_chars(s: &str, keep_newlines: bool) -> String {
    s.chars()
        .filter_map(|c| match c {
            '\n' if keep_newlines => Some('\n'),
            '\r' => None,
            '\n' | '\t' => Some(' '),
            c if c.is_control() => None,
            c => Some(c),
        })
        .collect()
}

fn redact_then_truncate(raw: &str, max_chars: usize) -> String {
    // Invariant: redact full input BEFORE truncation so secrets near the boundary never leak.
    let redacted = egress_redact(raw);
    let cleaned = strip_control_chars(&redacted, false);
    let trimmed = cleaned.trim();
    if trimmed.chars().count() <= max_chars {
        trimmed.to_string()
    } else {
        let keep = max_chars.saturating_sub(3);
        let prefix: String = trimmed.chars().take(keep).collect();
        format!("{prefix}...")
    }
}

/// Scrubs secrets and control characters from an [`AuditEvent`] BEFORE hashing or storing.
pub fn sanitize_audit_event(event: AuditEvent) -> AuditEvent {
    AuditEvent {
        seq: event.seq,
        timestamp_ms: event.timestamp_ms,
        workspace_id: event.workspace_id,
        source: redact_then_truncate(&event.source, 64),
        kind: event.kind,
        subject: redact_then_truncate(&event.subject, 512),
        outcome: redact_then_truncate(&event.outcome, 128),
        detail: event.detail.map(|d| redact_then_truncate(&d, 1024)),
    }
}

/// Computes the deterministic BLAKE3 hex digest for `(prev_hash, event)`.
pub fn compute_audit_entry_hash(prev_hash: &str, event: &AuditEvent) -> Result<String, String> {
    let canonical = serde_json::to_vec(&(prev_hash, event))
        .map_err(|e| format!("serialize audit event failed: {e}"))?;
    Ok(blake3::hash(&canonical).to_hex().to_string())
}

/// Sanitizes `event`, links it to `prev_hash`, and computes `entry_hash`.
pub fn chain_audit_record(
    prev_hash: &str,
    event: AuditEvent,
) -> Result<ChainedAuditRecord, String> {
    let sanitized = sanitize_audit_event(event);
    let entry_hash = compute_audit_entry_hash(prev_hash, &sanitized)?;
    Ok(ChainedAuditRecord {
        prev_hash: prev_hash.to_string(),
        event: sanitized,
        entry_hash,
    })
}

/// Verifies every `prev_hash`, monotonic `seq`, and BLAKE3 `entry_hash` in an audit chain.
pub fn verify_audit_chain(records: &[ChainedAuditRecord]) -> Result<(), AuditChainError> {
    let mut expected_prev = GENESIS_AUDIT_HASH.to_string();
    let mut prev_seq: Option<u64> = None;

    for (idx, rec) in records.iter().enumerate() {
        if rec.prev_hash != expected_prev {
            return Err(AuditChainError {
                index: idx,
                reason: format!(
                    "prev_hash mismatch (expected {expected_prev}, got {})",
                    rec.prev_hash
                ),
            });
        }
        if let Some(last_seq) = prev_seq {
            if rec.event.seq <= last_seq {
                return Err(AuditChainError {
                    index: idx,
                    reason: format!(
                        "non-monotonic seq {} after {last_seq}",
                        rec.event.seq
                    ),
                });
            }
        }
        let recomputed =
            compute_audit_entry_hash(&rec.prev_hash, &rec.event).map_err(|e| AuditChainError {
                index: idx,
                reason: e,
            })?;
        if rec.entry_hash != recomputed {
            return Err(AuditChainError {
                index: idx,
                reason: "entry_hash mismatch (record modified)".to_string(),
            });
        }
        expected_prev = rec.entry_hash.clone();
        prev_seq = Some(rec.event.seq);
    }

    Ok(())
}

/// Extension trait for persisting or forwarding sanitized audit events.
pub trait AuditSink: Send + Sync {
    fn record(&self, event: AuditEvent) -> Result<(), String>;
}

/// Default open-core [`AuditSink`] that discards audit events.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopAuditSink;

impl AuditSink for NoopAuditSink {
    fn record(&self, _event: AuditEvent) -> Result<(), String> {
        Ok(())
    }
}

/// In-memory hash-chained [`AuditSink`] useful for testing and short-lived SIEM batching.
#[derive(Debug, Default)]
pub struct InMemoryHashChainSink {
    records: Mutex<Vec<ChainedAuditRecord>>,
}

impl InMemoryHashChainSink {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn records(&self) -> Vec<ChainedAuditRecord> {
        self.records.lock().expect("audit lock").clone()
    }

    pub fn verify(&self) -> Result<(), AuditChainError> {
        let guard = self.records.lock().expect("audit lock");
        verify_audit_chain(&guard)
    }
}

impl AuditSink for InMemoryHashChainSink {
    fn record(&self, event: AuditEvent) -> Result<(), String> {
        let mut guard = self.records.lock().map_err(|_| "audit mutex poisoned".to_string())?;
        let prev_hash = guard
            .last()
            .map(|r| r.entry_hash.as_str())
            .unwrap_or(GENESIS_AUDIT_HASH);
        let chained = chain_audit_record(prev_hash, event)?;
        guard.push(chained);
        Ok(())
    }
}

// ============================================================================
// 3. PortableCapsule (.cwc Shared Causal Capsule codec)
// ============================================================================

pub const PORTABLE_CAPSULE_SCHEMA_VERSION: u32 = 1;
pub const MAX_PORTABLE_CAPSULE_BYTES: usize = 256 * 1024;
const MAX_PORTABLE_ITEMS_PER_SECTION: usize = 32;

/// Options controlling what a portable `.cwc` bundle exports from a workspace.
#[derive(Debug, Clone)]
pub struct PortableCapsuleExportOptions {
    pub since_hours: Option<u32>,
    pub max_failures: usize,
    pub max_revisions: usize,
    pub max_commands: usize,
    pub author_label: Option<String>,
    pub title: Option<String>,
}

impl Default for PortableCapsuleExportOptions {
    fn default() -> Self {
        Self {
            since_hours: Some(24),
            max_failures: 8,
            max_revisions: 15,
            max_commands: 12,
            author_label: None,
            title: None,
        }
    }
}

/// Optional cryptographic signature metadata populated by `ChronoWeave-Pro` team builds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortableSignature {
    pub algorithm: String,
    pub key_id: String,
    pub signature_hex: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortableHandoff {
    pub authored_by: String,
    pub goal: String,
    pub status: String,
    pub next_steps: String,
    pub created_at_utc: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortableFailure {
    pub command_redacted: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extracted_errors: Option<String>,
    pub created_at_utc: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortableEdit {
    pub rel_path: String,
    pub event_kind: String,
    pub lines_added: i64,
    pub lines_removed: i64,
    pub reverted: bool,
    pub created_at_utc: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortableRevertedEdit {
    pub rel_path: String,
    pub revision_id: i64,
    pub reverted_by_rev_id: i64,
    pub created_at_utc: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortableCommand {
    pub command_redacted: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    pub created_at_utc: String,
}

/// Sanitized, host-path-free causal payload shared across machines via `.cwc` files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortableCapsulePayload {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author_label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    pub exported_at_utc: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub handoff: Option<PortableHandoff>,
    pub failures: Vec<PortableFailure>,
    pub edits: Vec<PortableEdit>,
    pub reverted_dead_ends: Vec<PortableRevertedEdit>,
    pub recent_commands: Vec<PortableCommand>,
}

/// Portable Shared Causal Capsule container (`.cwc`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortableCapsule {
    pub schema_version: u32,
    pub bundle_id: String,
    pub content_hash: String,
    pub payload: PortableCapsulePayload,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signature: Option<PortableSignature>,
}

impl PortableCapsule {
    /// Deterministic JSON encoding of `payload` used for BLAKE3 integrity and Ed25519 signing.
    pub fn canonical_payload_bytes(&self) -> Result<Vec<u8>, String> {
        serde_json::to_vec(&self.payload)
            .map_err(|e| format!("serialize portable capsule payload failed: {e}"))
    }

    pub fn compute_content_hash(&self) -> Result<String, String> {
        let bytes = self.canonical_payload_bytes()?;
        Ok(blake3::hash(&bytes).to_hex().to_string())
    }
}

/// Strips both exact `workspace_root` prefixes and generic OS user-home prefixes (`C:\Users\<u\>`
/// / `/Users/<u\>` / `/home/<u\>`) so portable bundles never leak local filesystem/username layout.
pub fn strip_host_paths(text: &str, workspace_root: &str) -> String {
    let mut out = text.to_string();

    let norm_ws = workspace_root.trim().trim_end_matches(['/', '\\']);
    if !norm_ws.is_empty() {
        let mut variants: Vec<String> = Vec::new();
        variants.push(norm_ws.to_string());
        let fwd = norm_ws.replace('\\', "/");
        if fwd != norm_ws {
            variants.push(fwd.clone());
        }
        let back = norm_ws.replace('/', "\\");
        if back != norm_ws && back != fwd {
            variants.push(back);
        }
        for v in variants {
            out = replace_ascii_case_insensitive(&out, &v, "<workspace>");
        }
    }

    static WIN_HOME_RE: OnceLock<Regex> = OnceLock::new();
    static MAC_HOME_RE: OnceLock<Regex> = OnceLock::new();
    static LINUX_HOME_RE: OnceLock<Regex> = OnceLock::new();

    let win_re = WIN_HOME_RE.get_or_init(|| {
        Regex::new(r#"(?i)\b[A-Za-z]:[\\/]Users[\\/][^\\/\s"'`:;]+"#)
            .expect("valid win home regex")
    });
    let mac_re = MAC_HOME_RE.get_or_init(|| {
        Regex::new(r#"/Users/[^/\s"'`:;]+"#).expect("valid mac home regex")
    });
    let linux_re = LINUX_HOME_RE.get_or_init(|| {
        Regex::new(r#"/home/[^/\s"'`:;]+"#).expect("valid linux home regex")
    });

    out = win_re.replace_all(&out, "<home>").into_owned();
    out = mac_re.replace_all(&out, "<home>").into_owned();
    out = linux_re.replace_all(&out, "<home>").into_owned();
    out
}

fn replace_ascii_case_insensitive(haystack: &str, needle: &str, replacement: &str) -> String {
    if needle.is_empty() || !haystack.is_ascii() || !needle.is_ascii() {
        return haystack.replace(needle, replacement);
    }
    let h_low = haystack.to_ascii_lowercase();
    let n_low = needle.to_ascii_lowercase();
    let mut result = String::with_capacity(haystack.len());
    let mut pos = 0usize;
    while let Some(rel_idx) = h_low[pos..].find(&n_low) {
        let abs_idx = pos + rel_idx;
        result.push_str(&haystack[pos..abs_idx]);
        result.push_str(replacement);
        pos = abs_idx + needle.len();
    }
    result.push_str(&haystack[pos..]);
    result
}

/// Redacts secrets first, strips local machine/user paths, removes unsafe control chars,
/// and truncates cleanly to `max_chars`.
pub fn sanitize_portable_text(
    raw: &str,
    workspace_root: &str,
    max_chars: usize,
) -> String {
    let redacted = egress_redact(raw);
    let path_stripped = strip_host_paths(&redacted, workspace_root);
    let cleaned = strip_control_chars(&path_stripped, true);
    let trimmed = cleaned.trim();
    if trimmed.chars().count() <= max_chars {
        trimmed.to_string()
    } else {
        let keep = max_chars.saturating_sub(3);
        let prefix: String = trimmed.chars().take(keep).collect();
        format!("{prefix}...")
    }
}

fn is_safe_portable_rel_path(raw: &str) -> bool {
    if raw.is_empty() || raw.len() > 512 || raw.chars().any(|c| c.is_control()) {
        return false;
    }
    if raw.starts_with('/') || raw.starts_with('\\') || raw.contains(':') {
        return false;
    }
    if raw
        .split(['/', '\\'])
        .any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return false;
    }
    !is_sensitive_path(raw)
}

/// Exports a portable, secret-redacted, host-path-stripped `.cwc` bundle from `ws`.
/// Works cleanly on a read-only (`SQLITE_OPEN_READ_ONLY`) SQLite connection.
pub fn export_portable_capsule(
    conn: &Connection,
    ws: &WorkspaceInfo,
    opts: &PortableCapsuleExportOptions,
    now_ms: i64,
) -> Result<PortableCapsule, String> {
    let max_failures = opts.max_failures.clamp(1, MAX_PORTABLE_ITEMS_PER_SECTION) as i64;
    let max_revisions = opts.max_revisions.clamp(1, MAX_PORTABLE_ITEMS_PER_SECTION) as i64;
    let max_commands = opts.max_commands.clamp(1, MAX_PORTABLE_ITEMS_PER_SECTION) as i64;
    let cutoff = opts.since_hours.map(|h| {
        let clamped = (h as i64).clamp(1, 24 * 365);
        now_ms.saturating_sub(clamped.saturating_mul(3_600_000))
    });

    let handoff = latest_handoff(conn, ws.id, now_ms)
        .map_err(|e| format!("query latest handoff failed: {e}"))?
        .map(|h| PortableHandoff {
            authored_by: sanitize_portable_text(&h.authored_by, &ws.root_path, 64),
            goal: sanitize_portable_text(&h.goal, &ws.root_path, 500),
            status: sanitize_portable_text(&h.status, &ws.root_path, 800),
            next_steps: sanitize_portable_text(&h.next_steps, &ws.root_path, 800),
            created_at_utc: format_utc_ms(h.created_at),
        });

    let mut failures = Vec::new();
    {
        let mut stmt = conn
            .prepare(
                "SELECT command_redacted, exit_code, extracted_errors, created_at
                 FROM command_runs
                 WHERE workspace_id = ?1 AND status = 'failed'
                   AND (?2 IS NULL OR created_at >= ?2)
                 ORDER BY created_at DESC, id DESC
                 LIMIT ?3",
            )
            .map_err(|e| format!("prepare portable failures failed: {e}"))?;
        let rows = stmt
            .query_map(params![ws.id, cutoff, max_failures], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<i32>>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            })
            .map_err(|e| format!("query portable failures failed: {e}"))?;
        for row in rows {
            let (cmd, exit_code, errs, ts) = row.map_err(|e| e.to_string())?;
            failures.push(PortableFailure {
                command_redacted: sanitize_portable_text(&cmd, &ws.root_path, 240),
                exit_code,
                extracted_errors: errs
                    .map(|e| sanitize_portable_text(&e, &ws.root_path, 600))
                    .filter(|s| !s.is_empty()),
                created_at_utc: format_utc_ms(ts),
            });
        }
    }

    let mut edits = Vec::new();
    let mut reverted_dead_ends = Vec::new();
    let mut seen_reverted = HashSet::new();
    {
        let mut stmt = conn
            .prepare(
                "SELECT id, rel_path, event_kind, lines_added, lines_removed, reverted_by_rev_id, created_at
                 FROM file_revisions
                 WHERE workspace_id = ?1
                   AND (?2 IS NULL OR created_at >= ?2)
                 ORDER BY created_at DESC, id DESC
                 LIMIT ?3",
            )
            .map_err(|e| format!("prepare portable revisions failed: {e}"))?;
        let rows = stmt
            .query_map(params![ws.id, cutoff, max_revisions], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, Option<i64>>(5)?,
                    r.get::<_, i64>(6)?,
                ))
            })
            .map_err(|e| format!("query portable revisions failed: {e}"))?;
        for row in rows {
            let (id, raw_path, event_kind, lines_added, lines_removed, reverted_by, ts) =
                row.map_err(|e| e.to_string())?;
            let rel_path = normalize_rel_path(&raw_path);
            if !is_safe_portable_rel_path(&rel_path) {
                continue;
            }
            if let Some(rev_by) = reverted_by {
                if seen_reverted.insert((rel_path.clone(), id)) {
                    reverted_dead_ends.push(PortableRevertedEdit {
                        rel_path: rel_path.clone(),
                        revision_id: id,
                        reverted_by_rev_id: rev_by,
                        created_at_utc: format_utc_ms(ts),
                    });
                }
            }
            edits.push(PortableEdit {
                rel_path,
                event_kind: sanitize_portable_text(&event_kind, &ws.root_path, 32),
                lines_added,
                lines_removed,
                reverted: reverted_by.is_some(),
                created_at_utc: format_utc_ms(ts),
            });
        }
    }

    let mut recent_commands = Vec::new();
    {
        let mut stmt = conn
            .prepare(
                "SELECT command_redacted, status, exit_code, created_at
                 FROM command_runs
                 WHERE workspace_id = ?1
                   AND (?2 IS NULL OR created_at >= ?2)
                 ORDER BY created_at DESC, id DESC
                 LIMIT ?3",
            )
            .map_err(|e| format!("prepare portable commands failed: {e}"))?;
        let rows = stmt
            .query_map(params![ws.id, cutoff, max_commands], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<i32>>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            })
            .map_err(|e| format!("query portable commands failed: {e}"))?;
        for row in rows {
            let (cmd, status, exit_code, ts) = row.map_err(|e| e.to_string())?;
            recent_commands.push(PortableCommand {
                command_redacted: sanitize_portable_text(&cmd, &ws.root_path, 240),
                status: sanitize_portable_text(&status, &ws.root_path, 32),
                exit_code,
                created_at_utc: format_utc_ms(ts),
            });
        }
    }

    let payload = PortableCapsulePayload {
        title: opts
            .title
            .as_deref()
            .map(|t| sanitize_portable_text(t, &ws.root_path, 160))
            .filter(|s| !s.is_empty()),
        author_label: opts
            .author_label
            .as_deref()
            .map(|a| sanitize_portable_text(a, &ws.root_path, 80))
            .filter(|s| !s.is_empty()),
        branch: ws
            .current_branch
            .as_deref()
            .map(|b| sanitize_portable_text(b, &ws.root_path, 120))
            .filter(|s| !s.is_empty()),
        exported_at_utc: format_utc_ms(now_ms),
        handoff,
        failures,
        edits,
        reverted_dead_ends,
        recent_commands,
    };

    let mut bundle = PortableCapsule {
        schema_version: PORTABLE_CAPSULE_SCHEMA_VERSION,
        bundle_id: String::new(),
        content_hash: String::new(),
        payload,
        signature: None,
    };
    let content_hash = bundle.compute_content_hash()?;
    bundle.bundle_id = format!("cwc-{}", &content_hash[..16]);
    bundle.content_hash = content_hash;
    Ok(bundle)
}

/// Validates schema version, byte cap, section limits, path safety, and BLAKE3 integrity
/// of a [`PortableCapsule`] before importing it into a local workspace.
pub fn validate_portable_capsule(bundle: &PortableCapsule) -> Result<(), String> {
    if bundle.schema_version != PORTABLE_CAPSULE_SCHEMA_VERSION {
        return Err(format!(
            "unsupported portable capsule schema_version {} (expected {PORTABLE_CAPSULE_SCHEMA_VERSION})",
            bundle.schema_version
        ));
    }
    let json_bytes = serde_json::to_vec(bundle)
        .map_err(|e| format!("serialize portable capsule failed: {e}"))?;
    if json_bytes.len() > MAX_PORTABLE_CAPSULE_BYTES {
        return Err(format!(
            "portable capsule size {} exceeds {} byte cap",
            json_bytes.len(),
            MAX_PORTABLE_CAPSULE_BYTES
        ));
    }

    if bundle.payload.failures.len() > MAX_PORTABLE_ITEMS_PER_SECTION
        || bundle.payload.edits.len() > MAX_PORTABLE_ITEMS_PER_SECTION
        || bundle.payload.reverted_dead_ends.len() > MAX_PORTABLE_ITEMS_PER_SECTION
        || bundle.payload.recent_commands.len() > MAX_PORTABLE_ITEMS_PER_SECTION
    {
        return Err("portable capsule exceeded section item cap".to_string());
    }

    for edit in &bundle.payload.edits {
        if !is_safe_portable_rel_path(&edit.rel_path) {
            return Err(format!(
                "unsafe or sensitive rel_path in portable capsule edits: `{}`",
                edit.rel_path
            ));
        }
    }
    for rev in &bundle.payload.reverted_dead_ends {
        if !is_safe_portable_rel_path(&rev.rel_path) {
            return Err(format!(
                "unsafe or sensitive rel_path in portable capsule reverted_dead_ends: `{}`",
                rev.rel_path
            ));
        }
    }

    let recomputed = bundle.compute_content_hash()?;
    if bundle.content_hash != recomputed {
        return Err(format!(
            "portable capsule content_hash mismatch (expected {recomputed}, got {})",
            bundle.content_hash
        ));
    }
    let expected_id = format!("cwc-{}", &recomputed[..16]);
    if bundle.bundle_id != expected_id {
        return Err(format!(
            "portable capsule bundle_id mismatch (expected {expected_id}, got {})",
            bundle.bundle_id
        ));
    }

    Ok(())
}

/// Validates and imports a [`PortableCapsule`] as a double-redacted `shared:<bundle_id>` handoff
/// in `workspace_id`, ensuring downstream `compile_capsule` wraps it inside `<cw_untrusted_data>`.
pub fn import_portable_capsule(
    conn: &mut Connection,
    workspace_id: i64,
    bundle: &PortableCapsule,
    now_ms: i64,
) -> Result<i64, String> {
    validate_portable_capsule(bundle)?;

    let authored_by = format!("shared:{}", bundle.bundle_id);
    let title = bundle
        .payload
        .title
        .as_deref()
        .map(|t| sanitize_portable_text(t, "", 140))
        .unwrap_or_else(|| "Imported Shared Causal Capsule".to_string());

    let goal = match bundle.payload.handoff {
        Some(ref h) => format!(
            "[Shared {}] {} — {}",
            bundle.bundle_id,
            title,
            sanitize_portable_text(&h.goal, "", 320)
        ),
        None => format!("[Shared {}] {}", bundle.bundle_id, title),
    };

    let mut status_parts = Vec::new();
    if let Some(ref h) = bundle.payload.handoff {
        status_parts.push(sanitize_portable_text(&h.status, "", 400));
    }
    if let Some(first_fail) = bundle.payload.failures.first() {
        let err_snippet = first_fail
            .extracted_errors
            .as_deref()
            .map(|e| sanitize_portable_text(e, "", 240))
            .unwrap_or_default();
        status_parts.push(format!(
            "Shared failure: {} ({})",
            sanitize_portable_text(&first_fail.command_redacted, "", 160),
            err_snippet
        ));
    }
    if !bundle.payload.reverted_dead_ends.is_empty() {
        let rev_files: Vec<String> = bundle
            .payload
            .reverted_dead_ends
            .iter()
            .map(|r| r.rel_path.clone())
            .collect();
        status_parts.push(format!("Avoid reverted paths: {}", rev_files.join(", ")));
    }
    let status = if status_parts.is_empty() {
        "Imported portable causal context".to_string()
    } else {
        status_parts.join(" | ")
    };

    let next_steps = match bundle.payload.handoff {
        Some(ref h) => sanitize_portable_text(&h.next_steps, "", 500),
        None => {
            let touched: Vec<String> = bundle
                .payload
                .edits
                .iter()
                .take(5)
                .map(|e| e.rel_path.clone())
                .collect();
            if touched.is_empty() {
                "Review shared failure summary before applying fixes.".to_string()
            } else {
                format!("Inspect related files: {}", touched.join(", "))
            }
        }
    };

    let branch = bundle
        .payload
        .branch
        .as_deref()
        .map(|b| sanitize_portable_text(b, "", 100));

    save_handoff(
        conn,
        workspace_id,
        branch.as_deref(),
        &authored_by,
        &egress_redact(&goal),
        &egress_redact(&status),
        &egress_redact(&next_steps),
        now_ms,
    )
    .map_err(|e| format!("import portable capsule failed: {e}"))
}
