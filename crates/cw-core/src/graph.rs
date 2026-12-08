use std::collections::{BTreeSet, HashMap};
use std::io;
use std::path::Path;

use rusqlite::{params, Connection, OptionalExtension, Transaction};
use similar::{ChangeTag, TextDiff};

use crate::cas::{is_ignored_dir_path, is_sensitive_path, CasStore};
use crate::db::{
    allocate_seq_in_tx, normalize_rel_path, record_file_revision, record_file_revision_in_tx,
    with_immediate_tx, NewFileRevision, RecordedRevision,
};
use crate::edge_rank::{net_effective_revs, path_refers_to, rev_tier, FailContext, FixCandidate};
use crate::extractor::{extract_errors, extract_mentioned_paths, format_extracted_errors};
use crate::git::{
    head_tail_excerpt, is_cwignored, read_cwignore, read_head_baseline_filtered_capped,
    read_head_baselines_batch_capped, resolve_safe_workspace_rel_path, strip_ansi,
};
use crate::redactor::SecretRedactor;

const FIFTEEN_MIN_MS: i64 = 15 * 60 * 1000;
const THIRTY_MIN_MS: i64 = 30 * 60 * 1000;
const TWELVE_HOURS_MS: i64 = 12 * 60 * 60 * 1000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceInfo {
    pub id: i64,
    pub root_path: String,
    pub current_branch: Option<String>,
    pub paused: bool,
    pub created_at: i64,
}

#[derive(Debug, Clone)]
pub struct NewCommandRun<'a> {
    pub workspace_id: i64,
    pub session_id: Option<i64>,
    pub source: &'a str,
    pub agent_session_id: Option<&'a str>,
    pub shell_session_id: Option<&'a str>,
    pub command_raw: &'a str,
    pub cwd: &'a str,
    pub exit_code: Option<i32>,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    pub duration_ms: i64,
    pub raw_output: &'a str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedCommand {
    pub id: i64,
    pub seq: i64,
    pub status: String,
    pub command_fingerprint: String,
    pub fixed_command_ids: Vec<i64>,
    pub marked_flaky_id: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandoffRecord {
    pub id: i64,
    pub branch: Option<String>,
    pub authored_by: String,
    pub goal: String,
    pub status: String,
    pub next_steps: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceStats {
    pub revision_count: i64,
    pub command_count: i64,
    pub unresolved_failures: i64,
    pub handoff_count: i64,
    pub has_meaningful_state: bool,
}

/// Returns all registered workspaces ordered by `id`.
pub fn list_workspaces(conn: &Connection) -> rusqlite::Result<Vec<WorkspaceInfo>> {
    let mut stmt = conn.prepare(
        "SELECT id, root_path, current_branch, paused, created_at
         FROM workspaces ORDER BY id ASC",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok(WorkspaceInfo {
            id: row.get(0)?,
            root_path: row.get(1)?,
            current_branch: row.get(2)?,
            paused: row.get::<_, i64>(3)? != 0,
            created_at: row.get(4)?,
        })
    })?;
    rows.collect()
}

/// Updates the recorded `current_branch` for `workspace_id`.
pub fn update_workspace_branch(
    conn: &mut Connection,
    workspace_id: i64,
    branch: Option<&str>,
) -> rusqlite::Result<()> {
    with_immediate_tx(conn, |tx| {
        tx.execute(
            "UPDATE workspaces SET current_branch = ?1 WHERE id = ?2",
            params![branch, workspace_id],
        )?;
        Ok::<(), rusqlite::Error>(())
    })
}

/// Looks up a registered workspace by normalized `root_path`.
pub fn find_workspace(conn: &Connection, root_path: &str) -> rusqlite::Result<Option<WorkspaceInfo>> {
    conn.query_row(
        "SELECT id, root_path, current_branch, paused, created_at
         FROM workspaces WHERE root_path = ?1",
        params![root_path],
        |row| {
            Ok(WorkspaceInfo {
                id: row.get(0)?,
                root_path: row.get(1)?,
                current_branch: row.get(2)?,
                paused: row.get::<_, i64>(3)? != 0,
                created_at: row.get(4)?,
            })
        },
    )
    .optional()
}

/// Toggles recording pause state for a workspace.
pub fn set_workspace_paused(
    conn: &mut Connection,
    workspace_id: i64,
    paused: bool,
) -> rusqlite::Result<()> {
    let val = if paused { 1i64 } else { 0i64 };
    with_immediate_tx(conn, |tx| {
        tx.execute(
            "UPDATE workspaces SET paused = ?1 WHERE id = ?2",
            params![val, workspace_id],
        )?;
        Ok::<(), rusqlite::Error>(())
    })
}

/// Finds or creates an active work session for `(workspace_id, client, agent_session_id)`.
pub fn upsert_session(
    conn: &mut Connection,
    workspace_id: i64,
    client: Option<&str>,
    agent_session_id: Option<&str>,
    branch: Option<&str>,
    now_ms: i64,
) -> rusqlite::Result<i64> {
    with_immediate_tx(conn, |tx| {
        let existing_id: Option<i64> = if let Some(sid) = agent_session_id {
            tx.query_row(
                "SELECT id FROM work_sessions
                 WHERE workspace_id = ?1 AND COALESCE(client, '') = COALESCE(?2, '')
                   AND agent_session_id = ?3
                 ORDER BY last_active_at DESC LIMIT 1",
                params![workspace_id, client, sid],
                |r| r.get(0),
            )
            .optional()?
        } else {
            let min_active = now_ms.saturating_sub(THIRTY_MIN_MS);
            tx.query_row(
                "SELECT id FROM work_sessions
                 WHERE workspace_id = ?1 AND COALESCE(client, '') = COALESCE(?2, '')
                   AND agent_session_id IS NULL AND last_active_at >= ?3
                 ORDER BY last_active_at DESC LIMIT 1",
                params![workspace_id, client, min_active],
                |r| r.get(0),
            )
            .optional()?
        };

        if let Some(id) = existing_id {
            tx.execute(
                "UPDATE work_sessions
                 SET last_active_at = ?1, branch = COALESCE(?2, branch)
                 WHERE id = ?3",
                params![now_ms, branch, id],
            )?;
            return Ok(id);
        }

        tx.execute(
            "INSERT INTO work_sessions (
                workspace_id, client, agent_session_id, branch, started_at, last_active_at, auto_summary
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?5, NULL)",
            params![workspace_id, client, agent_session_id, branch, now_ms],
        )?;
        Ok(tx.last_insert_rowid())
    })
}

/// Normalizes a redacted command into a deterministic fingerprint for `FIXED_BY` matching
/// while stripping leading `VAR=val` env prefixes, display flags, and trailing pipe stages (`| ...`).
pub fn normalize_command_fingerprint(command_redacted: &str) -> String {
    let before_pipe = split_before_unquoted_pipe(command_redacted);
    let tokens: Vec<&str> = before_pipe.split_whitespace().collect();
    let mut cleaned: Vec<String> = Vec::with_capacity(tokens.len());

    let mut i = 0;
    while i < tokens.len() && cleaned.is_empty() && is_env_assignment_token(tokens[i]) {
        i += 1;
    }

    while i < tokens.len() {
        let tok = tokens[i];
        if matches!(tok, "2>&1" | "1>&2" | ">/dev/null" | "2>/dev/null") {
            i += 1;
            continue;
        }
        if matches!(
            tok,
            "--color=always" | "--color=never" | "--color=auto" | "--nocapture" | "-q" | "--quiet"
        ) {
            i += 1;
            continue;
        }
        if tok == "--color" {
            if let Some(next) = tokens.get(i + 1) {
                if matches!(*next, "always" | "never" | "auto") {
                    i += 2;
                    continue;
                }
            }
        }

        if cleaned.is_empty() {
            let base = Path::new(tok)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(tok);
            let low = base.to_ascii_lowercase();
            let stripped = low.strip_suffix(".exe").unwrap_or(&low).to_string();
            cleaned.push(stripped);
        } else {
            cleaned.push(tok.to_string());
        }
        i += 1;
    }

    cleaned.join(" ")
}

fn split_before_unquoted_pipe(cmd: &str) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    let bytes = cmd.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\'' if !in_double => in_single = !in_single,
            b'"' if !in_single => in_double = !in_double,
            b'|' if !in_single && !in_double => {
                if bytes.get(i + 1) != Some(&b'|') {
                    return &cmd[..i];
                }
                i += 1;
            }
            _ => {}
        }
        i += 1;
    }
    cmd
}

fn is_env_assignment_token(tok: &str) -> bool {
    let Some((key, _)) = tok.split_once('=') else {
        return false;
    };
    !key.is_empty()
        && key
            .bytes()
            .enumerate()
            .all(|(idx, b)| {
                if idx == 0 {
                    b.is_ascii_alphabetic() || b == b'_'
                } else {
                    b.is_ascii_alphanumeric() || b == b'_'
                }
            })
}

/// Records a command execution, extracts errors, builds causal links (`PRODUCED_BY`, `EDITED_BEFORE`,
/// `MENTIONED_IN_OUTPUT`, `FIXED_BY` / `resolved_flaky`), and indexes in `memory_fts`.
pub fn record_command_run(
    conn: &mut Connection,
    run: &NewCommandRun<'_>,
) -> rusqlite::Result<RecordedCommand> {
    record_command_run_with_status(conn, run, None)
}

/// Records a command execution with an optional explicit status override (e.g. `"interrupted"`).
pub fn record_command_run_with_status(
    conn: &mut Connection,
    run: &NewCommandRun<'_>,
    status_override: Option<&str>,
) -> rusqlite::Result<RecordedCommand> {
    let redactor = SecretRedactor::global();
    let command_redacted = redactor.redact(run.command_raw).text;
    let command_fingerprint = normalize_command_fingerprint(&command_redacted);

    let stripped = strip_ansi(run.raw_output);
    let redacted_full = redactor.redact(&stripped).text;
    let output_excerpt = head_tail_excerpt(&redacted_full, 16_384, 16_384);

    let errors = extract_errors(&command_redacted, &output_excerpt);
    let extracted_errors = format_extracted_errors(&errors, 2000).map(|s| redactor.redact(&s).text);

    let status = match status_override {
        Some(s) => s,
        None => match run.exit_code {
            Some(0) | None => "ok",
            Some(_) => "failed",
        },
    }
    .to_string();
    let effective_ended_at = run.ended_at.unwrap_or(run.started_at + run.duration_ms);

    let (id, seq, fixed_command_ids, marked_flaky_id) = with_immediate_tx(conn, |tx| {
        let seq = allocate_seq_in_tx(tx)?;
        let cmd_id = insert_command_row(
            tx,
            run,
            seq,
            &command_redacted,
            &command_fingerprint,
            &output_excerpt,
            extracted_errors.as_deref(),
            &status,
            effective_ended_at,
        )?;

        let fts_text = match &extracted_errors {
            Some(err) if !err.is_empty() => format!("{command_redacted}\n{err}"),
            _ => command_redacted.clone(),
        };
        tx.execute(
            "INSERT INTO memory_fts (workspace_id, entity_type, entity_id, content)
             VALUES (?1, 'cmd', ?2, ?3)",
            params![run.workspace_id, cmd_id, fts_text],
        )?;

        link_produced_by(
            tx,
            run.workspace_id,
            run.session_id,
            cmd_id,
            run.started_at,
            effective_ended_at,
        )?;
        let mention_text = mention_text(extracted_errors.as_deref(), &output_excerpt);
        let ctx = fail_context(&mention_text, run.session_id);
        link_edited_before(
            tx,
            run.workspace_id,
            cmd_id,
            &command_fingerprint,
            (run.started_at, effective_ended_at),
            &ctx,
        )?;

        link_mentioned_in_output(
            tx,
            run.workspace_id,
            run.session_id,
            cmd_id,
            run.started_at,
            effective_ended_at,
            &mention_text,
        )?;

        let (fixed_command_ids, marked_flaky_id) =
            if status_override.is_none() && run.exit_code == Some(0) {
                resolve_prior_failures(
                    tx,
                    run.workspace_id,
                    cmd_id,
                    seq,
                    &command_fingerprint,
                    effective_ended_at,
                )?
            } else {
                (Vec::new(), None)
            };

        Ok::<_, rusqlite::Error>((cmd_id, seq, fixed_command_ids, marked_flaky_id))
    })?;

    Ok(RecordedCommand {
        id,
        seq,
        status,
        command_fingerprint,
        fixed_command_ids,
        marked_flaky_id,
    })
}

#[allow(clippy::too_many_arguments)]
fn insert_command_row(
    tx: &Transaction<'_>,
    run: &NewCommandRun<'_>,
    seq: i64,
    command_redacted: &str,
    command_fingerprint: &str,
    output_excerpt: &str,
    extracted_errors: Option<&str>,
    status: &str,
    effective_ended_at: i64,
) -> rusqlite::Result<i64> {
    tx.execute(
        "INSERT INTO command_runs (
            workspace_id, session_id, seq, source, agent_session_id, shell_session_id,
            command_redacted, command_fingerprint, cwd, exit_code,
            started_at, ended_at, duration_ms, output_excerpt, extracted_errors, status, created_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
        params![
            run.workspace_id,
            run.session_id,
            seq,
            run.source,
            run.agent_session_id,
            run.shell_session_id,
            command_redacted,
            command_fingerprint,
            run.cwd,
            run.exit_code,
            run.started_at,
            effective_ended_at,
            run.duration_ms,
            output_excerpt,
            extracted_errors,
            status,
            effective_ended_at,
        ],
    )?;
    Ok(tx.last_insert_rowid())
}

fn link_produced_by(
    tx: &Transaction<'_>,
    workspace_id: i64,
    session_id: Option<i64>,
    cmd_id: i64,
    started_at: i64,
    ended_at: i64,
) -> rusqlite::Result<()> {
    let rev_ids: Vec<i64> = {
        let mut stmt = tx.prepare(
            "SELECT id FROM file_revisions
             WHERE workspace_id = ?1 AND created_at >= ?2 AND created_at <= ?3
               AND (?4 IS NULL OR session_id = ?4 OR session_id IS NULL)
               AND id NOT IN (
                   SELECT source_id FROM causal_links
                   WHERE workspace_id = ?1 AND source_type = 'file_rev' AND relation = 'PRODUCED_BY'
               )",
        )?;
        let rows = stmt
            .query_map(params![workspace_id, started_at, ended_at, session_id], |r| r.get(0))?
            .collect::<Result<Vec<_>, _>>()?;
        rows
    };

    for rev_id in rev_ids {
        insert_causal_link(
            tx,
            workspace_id,
            "file_rev",
            rev_id,
            "cmd",
            cmd_id,
            "PRODUCED_BY",
            1.0,
            ended_at,
        )?;
    }
    Ok(())
}

fn link_edited_before(
    tx: &Transaction<'_>,
    workspace_id: i64,
    cmd_id: i64,
    command_fingerprint: &str,
    (started_at, ended_at): (i64, i64),
    ctx: &FailContext,
) -> rusqlite::Result<()> {
    let last_ok: Option<(i64, i64)> = tx
        .query_row(
            "SELECT seq, created_at FROM command_runs
             WHERE workspace_id = ?1 AND command_fingerprint = ?2
               AND id != ?3 AND status IN ('ok', 'resolved')
               AND created_at <= ?4
             ORDER BY id DESC LIMIT 1",
            params![workspace_id, command_fingerprint, cmd_id, started_at],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;

    let min_window = started_at.saturating_sub(FIFTEEN_MIN_MS);
    let (after_seq, since) = match last_ok {
        Some((seq, ok_at)) => (seq, ok_at.max(min_window)),
        None => (0, min_window),
    };

    let revs: Vec<(i64, String, Option<i64>)> = {
        let mut stmt = tx.prepare(
            "SELECT id, rel_path, session_id FROM file_revisions r
             WHERE r.workspace_id = ?1
               AND r.seq > ?2
               AND r.created_at >= ?3 AND r.created_at <= ?4
               AND NOT EXISTS (
                   SELECT 1 FROM causal_links l
                   WHERE l.workspace_id = ?1 AND l.source_type = 'file_rev'
                     AND l.source_id = r.id AND l.relation = 'PRODUCED_BY'
               )",
        )?;
        let rows = stmt
            .query_map(params![workspace_id, after_seq, since, started_at], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        rows
    };

    for (rev_id, rel_path, rev_session) in revs {
        let confidence = rev_tier(&rel_path, rev_session, ctx);
        insert_causal_link(
            tx,
            workspace_id,
            "file_rev",
            rev_id,
            "cmd",
            cmd_id,
            "EDITED_BEFORE",
            confidence,
            ended_at,
        )?;
    }
    Ok(())
}

/// Errors first, then the output excerpt: the text paths are extracted from.
fn mention_text(extracted_errors: Option<&str>, output_excerpt: &str) -> String {
    match extracted_errors {
        Some(err) if !err.is_empty() => format!("{err}\n{output_excerpt}"),
        _ => output_excerpt.to_string(),
    }
}

fn fail_context(mention_text: &str, session_id: Option<i64>) -> FailContext {
    let mentioned = extract_mentioned_paths(mention_text)
        .iter()
        .map(|p| normalize_rel_path(p))
        .collect();
    FailContext { mentioned, session_id }
}

fn link_mentioned_in_output(
    tx: &Transaction<'_>,
    workspace_id: i64,
    session_id: Option<i64>,
    cmd_id: i64,
    started_at: i64,
    ended_at: i64,
    text: &str,
) -> rusqlite::Result<()> {
    let mentioned = extract_mentioned_paths(text);
    if mentioned.is_empty() {
        return Ok(());
    }

    let known_revs: Vec<(i64, String, Option<i64>, i64)> = {
        let mut stmt = tx.prepare(
            "SELECT id, rel_path, session_id, created_at
             FROM file_revisions
             WHERE workspace_id = ?1
             ORDER BY id DESC LIMIT 400",
        )?;
        let rows = stmt
            .query_map(params![workspace_id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        rows
    };

    let mut linked_targets = Vec::new();
    for raw_path in mentioned {
        let norm = normalize_rel_path(&raw_path);
        if let Some((rev_id, _, rev_session, rev_at)) = known_revs
            .iter()
            .find(|(_, rel, _, _)| path_refers_to(rel, &norm))
        {
            if linked_targets.contains(rev_id) {
                continue;
            }
            linked_targets.push(*rev_id);
            let same_session = session_id.is_some() && *rev_session == session_id;
            let recent = *rev_at >= started_at.saturating_sub(FIFTEEN_MIN_MS);
            let confidence = if same_session || recent { 1.0 } else { 0.4 };
            insert_causal_link(
                tx,
                workspace_id,
                "cmd",
                cmd_id,
                "file_rev",
                *rev_id,
                "MENTIONED_IN_OUTPUT",
                confidence,
                ended_at,
            )?;
        }
    }
    Ok(())
}

fn allow_broader_prefix_resolution(command_fingerprint: &str) -> bool {
    let tokens: Vec<&str> = command_fingerprint.split_whitespace().collect();
    tokens.len() >= 2
        || matches!(
            tokens.first().copied(),
            Some("pytest" | "jest" | "vitest" | "ctest")
        )
}

fn prefix_like_pattern(command_fingerprint: &str) -> String {
    let escaped = command_fingerprint
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_");
    format!("{escaped} %")
}

/// Which earlier failures a passing command resolves: same fingerprint, or a prefix of it.
struct FailMatch<'a> {
    workspace_id: i64,
    cmd_id: i64,
    fingerprint: &'a str,
    /// Empty when only the exact fingerprint may match.
    like_pat: String,
}

fn resolve_prior_failures(
    tx: &Transaction<'_>,
    workspace_id: i64,
    cmd_id: i64,
    cmd_seq: i64,
    command_fingerprint: &str,
    ended_at: i64,
) -> rusqlite::Result<(Vec<i64>, Option<i64>)> {
    let m = FailMatch {
        workspace_id,
        cmd_id,
        fingerprint: command_fingerprint,
        like_pat: if allow_broader_prefix_resolution(command_fingerprint) {
            prefix_like_pattern(command_fingerprint)
        } else {
            String::new()
        },
    };
    let Some(prev_fail) = find_prev_fail(tx, &m)? else {
        return Ok((Vec::new(), None));
    };
    let prev_fail_id = prev_fail.id;

    let candidates = fix_candidate_revs(tx, workspace_id, prev_fail.seq, cmd_seq)?;
    // Flaky means nothing was edited in between; edits that cancel out still count as an attempt.
    if candidates.iter().all(|c| c.excluded) {
        tx.execute(
            "UPDATE command_runs SET status = 'resolved_flaky' WHERE id = ?1",
            params![prev_fail_id],
        )?;
        return Ok((Vec::new(), Some(prev_fail_id)));
    }

    let failed_ids = mark_failures_resolved(tx, &m)?;
    for &fid in &failed_ids {
        insert_causal_link(tx, workspace_id, "cmd", fid, "cmd", cmd_id, "FIXED_BY", 1.0, ended_at)?;
    }
    let effective = net_effective_revs(&candidates);
    for c in candidates.iter().filter(|c| effective.contains(&c.id)) {
        insert_causal_link(
            tx,
            workspace_id,
            "file_rev",
            c.id,
            "cmd",
            prev_fail_id,
            "FIXED_BY",
            rev_tier(&c.rel_path, c.session_id, &prev_fail.ctx),
            ended_at,
        )?;
    }
    Ok((failed_ids, None))
}

/// The newest failure this pass resolves.
struct PrevFail {
    id: i64,
    seq: i64,
    ctx: FailContext,
}

/// `id, seq, session_id, extracted_errors, output_excerpt` of a failed command.
type PrevFailRow = (i64, i64, Option<i64>, Option<String>, Option<String>);

fn find_prev_fail(tx: &Transaction<'_>, m: &FailMatch<'_>) -> rusqlite::Result<Option<PrevFail>> {
    let row: Option<PrevFailRow> = tx
        .query_row(
            "SELECT id, seq, session_id, extracted_errors, output_excerpt FROM command_runs
             WHERE workspace_id = ?1
               AND (command_fingerprint = ?2 OR (?3 != '' AND command_fingerprint LIKE ?3 ESCAPE '\\'))
               AND id != ?4 AND status = 'failed'
             ORDER BY id DESC LIMIT 1",
            params![m.workspace_id, m.fingerprint, &m.like_pat, m.cmd_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?;
    Ok(row.map(|(id, seq, session_id, errors, excerpt)| {
        let text = mention_text(errors.as_deref(), excerpt.as_deref().unwrap_or(""));
        PrevFail { id, seq, ctx: fail_context(&text, session_id) }
    }))
}

/// Every revision strictly between two command seqs, in order, flagged when it cannot be a fix.
fn fix_candidate_revs(
    tx: &Transaction<'_>,
    workspace_id: i64,
    after_seq: i64,
    before_seq: i64,
) -> rusqlite::Result<Vec<FixCandidate>> {
    let mut stmt = tx.prepare(
        "SELECT r.id, r.rel_path, r.session_id, r.prev_blob_hash, r.new_blob_hash,
                r.reverted_by_rev_id IS NOT NULL OR EXISTS (
                    SELECT 1 FROM causal_links l
                    WHERE l.workspace_id = ?1 AND l.source_type = 'file_rev'
                      AND l.source_id = r.id AND l.relation = 'PRODUCED_BY'
                )
         FROM file_revisions r
         WHERE r.workspace_id = ?1 AND r.seq > ?2 AND r.seq < ?3
         ORDER BY r.seq",
    )?;
    let rows = stmt.query_map(params![workspace_id, after_seq, before_seq], |r| {
        Ok(FixCandidate {
            id: r.get(0)?,
            rel_path: r.get(1)?,
            session_id: r.get(2)?,
            prev_blob_hash: r.get(3)?,
            new_blob_hash: r.get(4)?,
            excluded: r.get(5)?,
        })
    })?;
    rows.collect()
}

/// Marks every matching failure `resolved` and returns their ids.
fn mark_failures_resolved(tx: &Transaction<'_>, m: &FailMatch<'_>) -> rusqlite::Result<Vec<i64>> {
    let failed_ids: Vec<i64> = {
        let mut stmt = tx.prepare(
            "SELECT id FROM command_runs
             WHERE workspace_id = ?1
               AND (command_fingerprint = ?2 OR (?3 != '' AND command_fingerprint LIKE ?3 ESCAPE '\\'))
               AND id != ?4 AND status = 'failed'",
        )?;
        let rows = stmt
            .query_map(params![m.workspace_id, m.fingerprint, &m.like_pat, m.cmd_id], |r| r.get(0))?
            .collect::<Result<Vec<_>, _>>()?;
        rows
    };
    tx.execute(
        "UPDATE command_runs SET status = 'resolved'
         WHERE workspace_id = ?1
           AND (command_fingerprint = ?2 OR (?3 != '' AND command_fingerprint LIKE ?3 ESCAPE '\\'))
           AND id != ?4 AND status = 'failed'",
        params![m.workspace_id, m.fingerprint, &m.like_pat, m.cmd_id],
    )?;
    Ok(failed_ids)
}

#[allow(clippy::too_many_arguments)]
fn insert_causal_link(
    tx: &Transaction<'_>,
    workspace_id: i64,
    source_type: &str,
    source_id: i64,
    target_type: &str,
    target_id: i64,
    relation: &str,
    confidence: f64,
    created_at: i64,
) -> rusqlite::Result<()> {
    tx.execute(
        "INSERT INTO causal_links (
            workspace_id, source_type, source_id, target_type, target_id,
            relation, confidence, created_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            workspace_id,
            source_type,
            source_id,
            target_type,
            target_id,
            relation,
            confidence,
            created_at
        ],
    )?;
    Ok(())
}

/// Captures a workspace file's current revision against its exact previous hash (or `HEAD` baseline),
/// stores text blobs losslessly in CAS (respecting denylist/ignore/binary rules), and detects `REVERTED`.
#[allow(clippy::too_many_arguments)]
pub fn capture_file_revision(
    conn: &mut Connection,
    cas: &CasStore,
    workspace_id: i64,
    workspace_root: &Path,
    session_id: Option<i64>,
    source: &str,
    agent_session_id: Option<&str>,
    rel_path: &str,
    prev_hash_override: Option<String>,
    now_ms: i64,
) -> io::Result<Option<RecordedRevision>> {
    capture_file_revision_with_kind(
        conn,
        cas,
        workspace_id,
        workspace_root,
        session_id,
        source,
        agent_session_id,
        rel_path,
        prev_hash_override,
        None,
        now_ms,
    )
}

/// Same as `capture_file_revision`, allowing an explicit `event_kind` override (e.g. `"offline_change"`).
#[allow(clippy::too_many_arguments)]
pub fn capture_file_revision_with_kind(
    conn: &mut Connection,
    cas: &CasStore,
    workspace_id: i64,
    workspace_root: &Path,
    session_id: Option<i64>,
    source: &str,
    agent_session_id: Option<&str>,
    rel_path: &str,
    prev_hash_override: Option<String>,
    event_kind_override: Option<&str>,
    now_ms: i64,
) -> io::Result<Option<RecordedRevision>> {
    let Some(norm_path) = resolve_safe_workspace_rel_path(workspace_root, rel_path) else {
        return Ok(None);
    };
    if is_sensitive_path(&norm_path) || is_ignored_dir_path(&norm_path) {
        return Ok(None);
    }
    let cwignore = read_cwignore(workspace_root);
    if is_cwignored(&norm_path, &cwignore) {
        return Ok(None);
    }

    let disk_path = workspace_root.join(&norm_path);
    let new_bytes = match crate::cas::read_file_with_retry(&disk_path) {
        Ok(bytes) => Some(bytes),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    let new_blob_hash = match &new_bytes {
        Some(bytes) => cas.put_bytes(&norm_path, bytes)?,
        None => None,
    };

    let prev_blob_hash = resolve_prev_blob_hash(
        conn,
        cas,
        workspace_id,
        workspace_root,
        &norm_path,
        prev_hash_override,
    )?;

    if prev_blob_hash == new_blob_hash {
        return Ok(None);
    }
    if new_bytes.is_some() && new_blob_hash.is_none() && prev_blob_hash.is_none() {
        return Ok(None);
    }

    let prev_bytes = match &prev_blob_hash {
        Some(h) => cas.get_bytes(h).unwrap_or(None),
        None => None,
    };
    let (lines_added, lines_removed) =
        count_line_delta(prev_bytes.as_deref(), new_bytes.as_deref());

    let default_kind = if prev_blob_hash.is_none() && new_blob_hash.is_some() {
        "create"
    } else if prev_blob_hash.is_some() && new_blob_hash.is_none() {
        "delete"
    } else {
        "edit"
    };
    let event_kind = event_kind_override.unwrap_or(default_kind);

    let rev = NewFileRevision {
        workspace_id,
        session_id,
        source,
        agent_session_id,
        rel_path: &norm_path,
        prev_blob_hash: prev_blob_hash.as_deref(),
        new_blob_hash: new_blob_hash.as_deref(),
        lines_added,
        lines_removed,
        event_kind,
        created_at: now_ms,
    };

    record_file_revision(conn, &rev)
        .map(Some)
        .map_err(|e| io::Error::other(e.to_string()))
}

#[derive(Debug, Clone)]
pub struct BatchFileItem {
    pub rel_path: String,
    pub now_ms: i64,
}

#[derive(Debug, Clone, Default)]
pub struct BatchCaptureReport {
    pub recorded: Vec<(String, RecordedRevision)>,
    pub had_errors: bool,
}

struct PreparedBatchEntry<'a> {
    norm_path: String,
    now_ms: i64,
    prev_blob_hash: Option<String>,
    new_blob_hash: Option<String>,
    lines_added: i64,
    lines_removed: i64,
    event_kind: &'a str,
}

/// Captures a batch of file changes using cached `.cwignore`, one batched `git ls-tree` +
/// `git cat-file --batch` call for files lacking prior history, and ONE `BEGIN IMMEDIATE` SQLite
/// transaction. Preserves `now_ms` ordering across the batch and handles per-file I/O errors cleanly.
#[allow(clippy::too_many_arguments)]
pub fn capture_file_revisions_batch(
    conn: &mut Connection,
    cas: &CasStore,
    workspace_id: i64,
    workspace_root: &Path,
    source: &str,
    items: &[BatchFileItem],
    cwignore: &[String],
) -> io::Result<Vec<(String, RecordedRevision)>> {
    Ok(capture_file_revisions_batch_with_kind(
        conn,
        cas,
        workspace_id,
        workspace_root,
        source,
        None,
        items,
        cwignore,
    )?
    .recorded)
}

/// Same as `capture_file_revisions_batch`, with optional `event_kind_override` and partial-error
/// reporting so callers can schedule a targeted rescan on transient per-file failures.
#[allow(clippy::too_many_arguments)]
pub fn capture_file_revisions_batch_with_kind(
    conn: &mut Connection,
    cas: &CasStore,
    workspace_id: i64,
    workspace_root: &Path,
    source: &str,
    event_kind_override: Option<&str>,
    items: &[BatchFileItem],
    cwignore: &[String],
) -> io::Result<BatchCaptureReport> {
    if items.is_empty() {
        return Ok(BatchCaptureReport::default());
    }

    // Keep latest timestamp per unique normalized path and sort by (now_ms, original_index)
    // so seq preserves event arrival chronology rather than alphabetical path order.
    let mut dedup_map: HashMap<String, (i64, usize)> = HashMap::with_capacity(items.len());
    for (idx, item) in items.iter().enumerate() {
        let Some(norm_path) = resolve_safe_workspace_rel_path(workspace_root, &item.rel_path) else {
            continue;
        };
        if is_sensitive_path(&norm_path)
            || is_ignored_dir_path(&norm_path)
            || is_cwignored(&norm_path, cwignore)
        {
            continue;
        }
        let disk_path = workspace_root.join(&norm_path);
        if disk_path.is_dir() {
            continue;
        }
        dedup_map
            .entry(norm_path)
            .and_modify(|e| {
                if item.now_ms >= e.0 {
                    *e = (item.now_ms, idx);
                }
            })
            .or_insert((item.now_ms, idx));
    }

    if dedup_map.is_empty() {
        return Ok(BatchCaptureReport::default());
    }

    let mut ordered: Vec<(String, i64, usize)> = dedup_map
        .into_iter()
        .map(|(p, (ts, idx))| (p, ts, idx))
        .collect();
    ordered.sort_by_key(|(_, ts, idx)| (*ts, *idx));

    // Stage 1: Read disk contents & store new blobs in CAS outside any DB write lock.
    // Per-file I/O errors skip only that file and set `had_errors = true` instead of failing the batch.
    struct StagedBatchFile {
        norm_path: String,
        now_ms: i64,
        new_bytes: Option<Vec<u8>>,
        new_blob_hash: Option<String>,
    }
    let mut staged: Vec<StagedBatchFile> = Vec::with_capacity(ordered.len());
    let mut had_errors = false;
    for (norm_path, now_ms, _) in ordered {
        let disk_path = workspace_root.join(&norm_path);
        let new_bytes = match crate::cas::read_file_with_retry(&disk_path) {
            Ok(bytes) => Some(bytes),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(_) => {
                had_errors = true;
                continue;
            }
        };
        let new_blob_hash = match &new_bytes {
            Some(bytes) => match cas.put_bytes(&norm_path, bytes) {
                Ok(h) => h,
                Err(_) => {
                    had_errors = true;
                    continue;
                }
            },
            None => None,
        };
        staged.push(StagedBatchFile {
            norm_path,
            now_ms,
            new_bytes,
            new_blob_hash,
        });
    }

    if staged.is_empty() {
        return Ok(BatchCaptureReport {
            recorded: Vec::new(),
            had_errors,
        });
    }

    // Stage 2: Query latest recorded hash per path; identify paths needing HEAD baseline.
    let mut prev_hashes: HashMap<String, Option<String>> = HashMap::with_capacity(staged.len());
    let mut need_head: Vec<String> = Vec::new();
    {
        let mut stmt = conn
            .prepare(
                "SELECT new_blob_hash FROM file_revisions
                 WHERE workspace_id = ?1 AND rel_path = ?2
                 ORDER BY id DESC LIMIT 1",
            )
            .map_err(|e| io::Error::other(e.to_string()))?;
        for item in &staged {
            let last_recorded: Option<Option<String>> = stmt
                .query_row(params![workspace_id, &item.norm_path], |r| r.get(0))
                .optional()
                .map_err(|e| io::Error::other(e.to_string()))?;
            match last_recorded {
                Some(h) => {
                    prev_hashes.insert(item.norm_path.clone(), h);
                }
                None => {
                    need_head.push(item.norm_path.clone());
                }
            }
        }
    }

    if !need_head.is_empty() {
        match read_head_baselines_batch_capped(workspace_root, &need_head, cas.max_file_bytes()) {
            Ok(head_map) => {
                for (norm_path, maybe_bytes) in head_map {
                    let h = match maybe_bytes {
                        Some(bytes) => match cas.put_bytes(&norm_path, &bytes) {
                            Ok(opt) => opt,
                            Err(_) => {
                                had_errors = true;
                                None
                            }
                        },
                        None => None,
                    };
                    prev_hashes.insert(norm_path, h);
                }
            }
            Err(_) => {
                had_errors = true;
            }
        }
    }

    // Stage 3: Compute deltas and filter unchanged/binary-only rows outside the DB lock.
    let mut ready: Vec<PreparedBatchEntry> = Vec::with_capacity(staged.len());
    for item in staged {
        let StagedBatchFile {
            norm_path,
            now_ms,
            new_bytes,
            new_blob_hash,
        } = item;
        let prev_blob_hash = prev_hashes.remove(&norm_path).flatten();
        if prev_blob_hash == new_blob_hash {
            continue;
        }
        if new_bytes.is_some() && new_blob_hash.is_none() && prev_blob_hash.is_none() {
            continue;
        }
        let prev_bytes = match &prev_blob_hash {
            Some(h) => cas.get_bytes(h).unwrap_or(None),
            None => None,
        };
        let (lines_added, lines_removed) =
            count_line_delta(prev_bytes.as_deref(), new_bytes.as_deref());
        let default_kind = if prev_blob_hash.is_none() && new_blob_hash.is_some() {
            "create"
        } else if prev_blob_hash.is_some() && new_blob_hash.is_none() {
            "delete"
        } else {
            "edit"
        };
        let event_kind = event_kind_override.unwrap_or(default_kind);
        ready.push(PreparedBatchEntry {
            norm_path,
            now_ms,
            prev_blob_hash,
            new_blob_hash,
            lines_added,
            lines_removed,
            event_kind,
        });
    }

    if ready.is_empty() {
        return Ok(BatchCaptureReport {
            recorded: Vec::new(),
            had_errors,
        });
    }

    // Stage 4: Insert the entire batch atomically inside ONE BEGIN IMMEDIATE transaction.
    let recorded = with_immediate_tx(conn, |tx| {
        let mut recorded = Vec::with_capacity(ready.len());
        for entry in &ready {
            let rev = NewFileRevision {
                workspace_id,
                session_id: None,
                source,
                agent_session_id: None,
                rel_path: &entry.norm_path,
                prev_blob_hash: entry.prev_blob_hash.as_deref(),
                new_blob_hash: entry.new_blob_hash.as_deref(),
                lines_added: entry.lines_added,
                lines_removed: entry.lines_removed,
                event_kind: entry.event_kind,
                created_at: entry.now_ms,
            };
            let res = record_file_revision_in_tx(tx, &rev)?;
            recorded.push((entry.norm_path.clone(), res));
        }
        Ok::<_, rusqlite::Error>(recorded)
    })
    .map_err(|e| io::Error::other(e.to_string()))?;

    Ok(BatchCaptureReport {
        recorded,
        had_errors,
    })
}

/// Collects candidate workspace paths needing offline reconciliation from `git status`
/// and the latest non-deleted `file_revisions` rows, filtered by `.gitignore`.
pub fn collect_reconcile_candidates(
    conn: &Connection,
    workspace_id: i64,
    workspace_root: &Path,
) -> io::Result<Vec<String>> {
    let mut candidates = BTreeSet::new();

    if let Ok(dirty) = crate::git::git_dirty_files(workspace_root) {
        for entry in dirty {
            candidates.insert(normalize_rel_path(&entry.rel_path));
        }
    }

    {
        let mut stmt = conn
            .prepare(
                "SELECT fr.rel_path
                 FROM file_revisions fr
                 INNER JOIN (
                     SELECT rel_path, MAX(id) AS max_id
                     FROM file_revisions
                     WHERE workspace_id = ?1
                     GROUP BY rel_path
                 ) latest ON fr.id = latest.max_id
                 WHERE fr.new_blob_hash IS NOT NULL",
            )
            .map_err(|e| io::Error::other(e.to_string()))?;
        let tracked = stmt
            .query_map(params![workspace_id], |r| r.get::<_, String>(0))
            .map_err(|e| io::Error::other(e.to_string()))?;
        for p in tracked.flatten() {
            candidates.insert(normalize_rel_path(&p));
        }
    }

    let gitignore = crate::git::read_gitignore_rules(workspace_root);
    Ok(candidates
        .into_iter()
        .filter(|rel_path| {
            !rel_path.is_empty()
                && !rel_path.ends_with('/')
                && !crate::git::is_gitignored(rel_path, &gitignore)
                && !workspace_root.join(rel_path).is_dir()
        })
        .collect())
}

/// Reconciles offline working-tree edits, deletions, and reverts against the last recorded
/// `file_revisions` / `HEAD` baseline using batched 64-file transactions (`event_kind = "offline_change"`).
pub fn reconcile_workspace_offline_changes(
    conn: &mut Connection,
    cas: &CasStore,
    workspace_id: i64,
    workspace_root: &Path,
    now_ms: i64,
) -> io::Result<usize> {
    let candidates = collect_reconcile_candidates(conn, workspace_id, workspace_root)?;
    if candidates.is_empty() {
        return Ok(0);
    }

    let cwignore = read_cwignore(workspace_root);
    let mut recorded = 0usize;
    for chunk in candidates.chunks(64) {
        let items: Vec<BatchFileItem> = chunk
            .iter()
            .map(|rel| BatchFileItem {
                rel_path: rel.clone(),
                now_ms,
            })
            .collect();
        let rep = capture_file_revisions_batch_with_kind(
            conn,
            cas,
            workspace_id,
            workspace_root,
            "daemon",
            Some("offline_change"),
            &items,
            &cwignore,
        )?;
        recorded += rep.recorded.len();
    }
    Ok(recorded)
}

fn resolve_prev_blob_hash(
    conn: &Connection,
    cas: &CasStore,
    workspace_id: i64,
    workspace_root: &Path,
    norm_path: &str,
    override_hash: Option<String>,
) -> io::Result<Option<String>> {
    if let Some(h) = override_hash {
        return Ok(Some(h));
    }

    let last_recorded: Option<Option<String>> = conn
        .query_row(
            "SELECT new_blob_hash FROM file_revisions
             WHERE workspace_id = ?1 AND rel_path = ?2
             ORDER BY id DESC LIMIT 1",
            params![workspace_id, norm_path],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| io::Error::other(e.to_string()))?;

    if let Some(hash_opt) = last_recorded {
        return Ok(hash_opt);
    }

    match read_head_baseline_filtered_capped(workspace_root, norm_path, cas.max_file_bytes()) {
        Ok(Some(bytes)) => cas.put_bytes(norm_path, &bytes),
        Ok(None) | Err(_) => Ok(None),
    }
}

fn count_line_delta(prev_bytes: Option<&[u8]>, new_bytes: Option<&[u8]>) -> (i64, i64) {
    let prev_str = prev_bytes
        .and_then(|b| std::str::from_utf8(b).ok())
        .unwrap_or("");
    let new_str = new_bytes
        .and_then(|b| std::str::from_utf8(b).ok())
        .unwrap_or("");
    let diff = TextDiff::from_lines(prev_str, new_str);
    let mut added = 0i64;
    let mut removed = 0i64;
    for change in diff.iter_all_changes() {
        match change.tag() {
            ChangeTag::Insert => added += 1,
            ChangeTag::Delete => removed += 1,
            ChangeTag::Equal => {}
        }
    }
    (added, removed)
}

/// Computes a compact unified diff between two CAS blobs, returning `None` gracefully
/// if either blob is missing/evicted or binary.
pub fn compute_unified_diff(
    cas: &CasStore,
    prev_hash: Option<&str>,
    new_hash: Option<&str>,
    max_lines: usize,
) -> Option<String> {
    if max_lines == 0 {
        return None;
    }
    let prev_bytes = match prev_hash {
        Some(h) => cas.get_bytes(h).ok().flatten()?,
        None => Vec::new(),
    };
    let new_bytes = match new_hash {
        Some(h) => cas.get_bytes(h).ok().flatten()?,
        None => Vec::new(),
    };

    let prev_str = std::str::from_utf8(&prev_bytes).ok()?;
    let new_str = std::str::from_utf8(&new_bytes).ok()?;
    if prev_str == new_str {
        return None;
    }

    let diff = TextDiff::from_lines(prev_str, new_str);
    let unified = diff.unified_diff().context_radius(2).to_string();
    let mut lines: Vec<&str> = unified.lines().collect();
    let truncated = if lines.len() > max_lines {
        let extra = lines.len() - max_lines;
        lines.truncate(max_lines);
        Some(extra)
    } else {
        None
    };

    let mut out = lines.join("\n");
    if let Some(extra) = truncated {
        out.push_str(&format!("\n... (+{extra} diff lines omitted)"));
    }
    Some(out)
}

/// Saves a redacted session handoff (`authored_by`: `'agent' | 'user' | 'auto'`) and indexes in FTS5.
#[allow(clippy::too_many_arguments)]
pub fn save_handoff(
    conn: &mut Connection,
    workspace_id: i64,
    branch: Option<&str>,
    authored_by: &str,
    goal: &str,
    status: &str,
    next_steps: &str,
    created_at: i64,
) -> rusqlite::Result<i64> {
    let redactor = SecretRedactor::global();
    let goal_r = redactor.redact(goal).text;
    let status_r = redactor.redact(status).text;
    let next_r = redactor.redact(next_steps).text;
    let fts = format!("{goal_r}\n{status_r}\n{next_r}");

    with_immediate_tx(conn, |tx| {
        tx.execute(
            "INSERT INTO handoffs (workspace_id, branch, authored_by, goal, status, next_steps, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![workspace_id, branch, authored_by, goal_r, status_r, next_r, created_at],
        )?;
        let id = tx.last_insert_rowid();
        tx.execute(
            "INSERT INTO memory_fts (workspace_id, entity_type, entity_id, content)
             VALUES (?1, 'handoff', ?2, ?3)",
            params![workspace_id, id, fts],
        )?;
        Ok(id)
    })
}

/// Returns the latest handoff, preferring explicit `user`/`agent` handoffs within 12 hours over `auto`.
pub fn latest_handoff(
    conn: &Connection,
    workspace_id: i64,
    now_ms: i64,
) -> rusqlite::Result<Option<HandoffRecord>> {
    let cutoff = now_ms.saturating_sub(TWELVE_HOURS_MS);
    let preferred: Option<HandoffRecord> = conn
        .query_row(
            "SELECT id, branch, authored_by, goal, status, next_steps, created_at
             FROM handoffs
             WHERE workspace_id = ?1 AND authored_by IN ('user', 'agent') AND created_at >= ?2
             ORDER BY id DESC LIMIT 1",
            params![workspace_id, cutoff],
            row_to_handoff,
        )
        .optional()?;

    if preferred.is_some() {
        return Ok(preferred);
    }

    conn.query_row(
        "SELECT id, branch, authored_by, goal, status, next_steps, created_at
         FROM handoffs
         WHERE workspace_id = ?1
         ORDER BY id DESC LIMIT 1",
        params![workspace_id],
        row_to_handoff,
    )
    .optional()
}

fn row_to_handoff(row: &rusqlite::Row<'_>) -> rusqlite::Result<HandoffRecord> {
    Ok(HandoffRecord {
        id: row.get(0)?,
        branch: row.get(1)?,
        authored_by: row.get(2)?,
        goal: row.get(3)?,
        status: row.get(4)?,
        next_steps: row.get(5)?,
        created_at: row.get(6)?,
    })
}

/// Returns summary statistics for `workspace_id`.
pub fn workspace_stats(conn: &Connection, workspace_id: i64) -> rusqlite::Result<WorkspaceStats> {
    let revision_count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM file_revisions WHERE workspace_id = ?1",
        params![workspace_id],
        |r| r.get(0),
    )?;
    let command_count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM command_runs WHERE workspace_id = ?1",
        params![workspace_id],
        |r| r.get(0),
    )?;
    let unresolved_failures: i64 = conn.query_row(
        "SELECT COUNT(*) FROM command_runs WHERE workspace_id = ?1 AND status = 'failed'",
        params![workspace_id],
        |r| r.get(0),
    )?;
    let handoff_count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM handoffs WHERE workspace_id = ?1",
        params![workspace_id],
        |r| r.get(0),
    )?;
    Ok(WorkspaceStats {
        revision_count,
        command_count,
        unresolved_failures,
        handoff_count,
        has_meaningful_state: revision_count > 0 || command_count > 0 || handoff_count > 0,
    })
}
