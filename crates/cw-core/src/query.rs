use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::Path;

use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;

use crate::cas::CasStore;
use crate::compiler::{
    compile_capsule, egress_redact, estimate_tokens, sanitize_branch_name, CompileOptions,
};
use crate::config::SemanticConfig;
use crate::db::{normalize_rel_path, search_memory_filtered};
use crate::graph::WorkspaceInfo;
use crate::semantic::{
    count_workspace_embeddings, ollama_embed, search_semantic_embeddings_filtered,
};

const MAX_TIMELINE_LIMIT: usize = 500;
const MAX_SEARCH_LIMIT: usize = 200;
const MAX_PREVIEW_CHARS: usize = 300;
const MAX_ERROR_PREVIEW_CHARS: usize = 240;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimelineKindFilter {
    All,
    Edits,
    Commands,
    Failures,
    Handoffs,
    Checkpoints,
}

impl TimelineKindFilter {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "all" | "" => Ok(Self::All),
            "edit" | "edits" | "file_rev" | "revisions" => Ok(Self::Edits),
            "cmd" | "cmds" | "command" | "commands" => Ok(Self::Commands),
            "fail" | "failure" | "failures" => Ok(Self::Failures),
            "handoff" | "handoffs" => Ok(Self::Handoffs),
            "checkpoint" | "checkpoints" => Ok(Self::Checkpoints),
            other => Err(format!(
                "unsupported log kind `{other}` (supported: all, edits, commands, failures, handoffs, checkpoints)"
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Edits => "edits",
            Self::Commands => "commands",
            Self::Failures => "failures",
            Self::Handoffs => "handoffs",
            Self::Checkpoints => "checkpoints",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchKindFilter {
    All,
    FileRev,
    Cmd,
    Handoff,
}

impl SearchKindFilter {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "all" | "" => Ok(Self::All),
            "file_rev" | "edit" | "edits" | "file" => Ok(Self::FileRev),
            "cmd" | "command" | "commands" => Ok(Self::Cmd),
            "handoff" | "handoffs" => Ok(Self::Handoff),
            other => Err(format!(
                "unsupported search kind `{other}` (supported: all, file_rev, cmd, handoff)"
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::FileRev => "file_rev",
            Self::Cmd => "cmd",
            Self::Handoff => "handoff",
        }
    }

    fn matches(self, entity_type: &str) -> bool {
        match self {
            Self::All => true,
            Self::FileRev => entity_type == "file_rev",
            Self::Cmd => entity_type == "cmd",
            Self::Handoff => entity_type == "handoff",
        }
    }
}

#[derive(Debug, Clone)]
pub struct TimelineQuery<'a> {
    pub limit: usize,
    pub since_hours: Option<u32>,
    pub now_ms: i64,
    pub kind: TimelineKindFilter,
    pub rel_path: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CausalLinkSummary {
    pub relation: String,
    pub peer_type: String,
    pub peer_id: i64,
    pub confidence: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TimelineEntry {
    pub kind: String,
    pub id: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seq: Option<i64>,
    pub created_at_ms: i64,
    pub created_at_utc: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    pub summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rel_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lines_added: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lines_removed: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reverted_by_rev_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manifest_hash: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_excerpt: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub causal_links: Vec<CausalLinkSummary>,
}

#[derive(Debug, Clone)]
pub struct SearchQuery<'a> {
    pub keyword: &'a str,
    pub limit: usize,
    pub since_hours: Option<u32>,
    pub now_ms: i64,
    pub kind: SearchKindFilter,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SearchHit {
    pub entity_type: String,
    pub entity_id: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at_utc: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    pub preview: String,
    pub score_source: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HybridMode {
    /// Use semantic search if `semantic_cfg.enabled` is true.
    Auto,
    /// Attempt semantic search even if `semantic_cfg.enabled` is false (explicit `--semantic`).
    ForceSemantic,
    /// Use FTS5 only even if `semantic_cfg.enabled` is true (explicit `--fts-only`).
    FtsOnly,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SearchResult {
    pub query: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub since_hours: Option<u32>,
    pub kind: String,
    pub semantic_used: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub semantic_fallback_reason: Option<String>,
    pub count: usize,
    pub hits: Vec<SearchHit>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SourceCount {
    pub source: String,
    pub revisions: i64,
    pub commands: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FileActivity {
    pub rel_path: String,
    pub revisions: i64,
    pub reverted: i64,
    pub lines_added: i64,
    pub lines_removed: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DetailedWorkspaceStats {
    pub workspace_id: i64,
    pub root_path: String,
    pub branch: String,
    pub paused: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub since_hours: Option<u32>,
    pub revisions_total: i64,
    pub reverted_revisions: i64,
    pub commands_total: i64,
    pub commands_passed: i64,
    pub commands_failed: i64,
    pub commands_resolved: i64,
    pub commands_flaky: i64,
    pub causal_links_total: i64,
    pub handoffs_total: i64,
    pub checkpoints_total: i64,
    pub sessions_total: i64,
    pub sources: Vec<SourceCount>,
    pub top_files: Vec<FileActivity>,
    pub cas_bytes: u64,
    pub db_bytes: u64,
    pub capsule_estimated_tokens: usize,
    pub capsule_budget_tokens: usize,
}

/// Formats epoch milliseconds as `YYYY-MM-DD HH:MM:SSZ` using pure integer Gregorian math.
pub fn format_utc_ms(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400);
    let hour = sod / 3600;
    let minute = (sod % 3600) / 60;
    let second = sod % 60;

    // Howard Hinnant's civil_from_days algorithm (exact for proleptic Gregorian calendar).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };

    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}Z")
}

/// Formats a compact human-readable relative age (`just now`, `5s ago`, `12m ago`, `3h ago`, `4d ago`).
pub fn format_relative_age(now_ms: i64, ts_ms: i64) -> String {
    let delta_secs = now_ms.saturating_sub(ts_ms) / 1000;
    if delta_secs < 5 {
        "just now".to_string()
    } else if delta_secs < 60 {
        format!("{delta_secs}s ago")
    } else if delta_secs < 3600 {
        format!("{}m ago", delta_secs / 60)
    } else if delta_secs < 86_400 {
        format!("{}h ago", delta_secs / 3600)
    } else {
        format!("{}d ago", delta_secs / 86_400)
    }
}

fn redact_and_truncate(raw: &str, max_chars: usize) -> String {
    let redacted = egress_redact(raw);
    let single_line = redacted
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" | ");
    truncate_chars(&single_line, max_chars)
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let keep = max_chars.saturating_sub(3);
    let prefix: String = text.chars().take(keep).collect();
    format!("{prefix}...")
}

fn cutoff_ms(now_ms: i64, since_hours: Option<u32>) -> Option<i64> {
    since_hours.map(|h| {
        let clamped = (h as i64).clamp(1, 24 * 365);
        now_ms.saturating_sub(clamped.saturating_mul(3_600_000))
    })
}

/// Queries a unified reverse-chronological causal timeline across edits, commands, handoffs,
/// and checkpoints for `workspace_id`, attaching causal links and redacting all text fields.
pub fn query_timeline(
    conn: &Connection,
    workspace_id: i64,
    query: &TimelineQuery<'_>,
) -> rusqlite::Result<Vec<TimelineEntry>> {
    let limit = query.limit.clamp(1, MAX_TIMELINE_LIMIT);
    let fetch_per_kind = (limit as i64).clamp(1, MAX_TIMELINE_LIMIT as i64);
    let cutoff = cutoff_ms(query.now_ms, query.since_hours).unwrap_or(i64::MIN);
    let file_filter = query.rel_path.map(normalize_rel_path);

    let include_edits = matches!(query.kind, TimelineKindFilter::All | TimelineKindFilter::Edits);
    let include_cmds = matches!(
        query.kind,
        TimelineKindFilter::All | TimelineKindFilter::Commands | TimelineKindFilter::Failures
    );
    let failures_only = query.kind == TimelineKindFilter::Failures;
    let include_handoffs =
        file_filter.is_none() && matches!(query.kind, TimelineKindFilter::All | TimelineKindFilter::Handoffs);
    let include_checkpoints = file_filter.is_none()
        && matches!(
            query.kind,
            TimelineKindFilter::All | TimelineKindFilter::Checkpoints
        );

    let mut entries = Vec::new();
    let mut matched_rev_ids: HashSet<i64> = HashSet::new();

    if include_edits || (include_cmds && file_filter.is_some()) {
        if let Some(ref rel) = file_filter {
            let mut stmt = conn.prepare(
                "SELECT id, seq, source, rel_path, lines_added, lines_removed, event_kind, reverted_by_rev_id, created_at
                 FROM file_revisions
                 WHERE workspace_id = ?1 AND created_at >= ?2 AND rel_path = ?3
                 ORDER BY created_at DESC, seq DESC, id DESC
                 LIMIT ?4",
            )?;
            let rows = stmt.query_map(params![workspace_id, cutoff, rel, fetch_per_kind], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, i64>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, Option<i64>>(7)?,
                    r.get::<_, i64>(8)?,
                ))
            })?;
            for row in rows {
                let (id, seq, source, rel_path, added, removed, event_kind, reverted_by, created_at) = row?;
                matched_rev_ids.insert(id);
                if include_edits {
                    let clean_path = egress_redact(&rel_path);
                    let summary = format!("{event_kind} {clean_path} (+{added}/-{removed})");
                    entries.push(TimelineEntry {
                        kind: "edit".to_string(),
                        id,
                        seq: Some(seq),
                        created_at_ms: created_at,
                        created_at_utc: format_utc_ms(created_at),
                        source: Some(egress_redact(&source)),
                        summary,
                        status: Some(event_kind),
                        rel_path: Some(clean_path),
                        lines_added: Some(added),
                        lines_removed: Some(removed),
                        reverted_by_rev_id: reverted_by,
                        exit_code: None,
                        duration_ms: None,
                        manifest_hash: None,
                        error_excerpt: None,
                        causal_links: Vec::new(),
                    });
                }
            }
        } else if include_edits {
            let mut stmt = conn.prepare(
                "SELECT id, seq, source, rel_path, lines_added, lines_removed, event_kind, reverted_by_rev_id, created_at
                 FROM file_revisions
                 WHERE workspace_id = ?1 AND created_at >= ?2
                 ORDER BY created_at DESC, seq DESC, id DESC
                 LIMIT ?3",
            )?;
            let rows = stmt.query_map(params![workspace_id, cutoff, fetch_per_kind], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, i64>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, Option<i64>>(7)?,
                    r.get::<_, i64>(8)?,
                ))
            })?;
            for row in rows {
                let (id, seq, source, rel_path, added, removed, event_kind, reverted_by, created_at) = row?;
                let clean_path = egress_redact(&rel_path);
                let summary = format!("{event_kind} {clean_path} (+{added}/-{removed})");
                entries.push(TimelineEntry {
                    kind: "edit".to_string(),
                    id,
                    seq: Some(seq),
                    created_at_ms: created_at,
                    created_at_utc: format_utc_ms(created_at),
                    source: Some(egress_redact(&source)),
                    summary,
                    status: Some(event_kind),
                    rel_path: Some(clean_path),
                    lines_added: Some(added),
                    lines_removed: Some(removed),
                    reverted_by_rev_id: reverted_by,
                    exit_code: None,
                    duration_ms: None,
                    manifest_hash: None,
                    error_excerpt: None,
                    causal_links: Vec::new(),
                });
            }
        }
    }

    if include_cmds {
        let linked_cmd_ids: Option<HashSet<i64>> = if file_filter.is_some() {
            let mut set = HashSet::new();
            if !matched_rev_ids.is_empty() {
                let mut stmt = conn.prepare(
                    "SELECT source_type, source_id, target_type, target_id
                     FROM causal_links
                     WHERE workspace_id = ?1",
                )?;
                let rows = stmt.query_map(params![workspace_id], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, i64>(3)?,
                    ))
                })?;
                for row in rows {
                    let (st, sid, tt, tid) = row?;
                    if st == "file_rev" && tt == "cmd" && matched_rev_ids.contains(&sid) {
                        set.insert(tid);
                    } else if st == "cmd" && tt == "file_rev" && matched_rev_ids.contains(&tid) {
                        set.insert(sid);
                    }
                }
            }
            Some(set)
        } else {
            None
        };

        let sql = if failures_only {
            "SELECT id, seq, source, command_redacted, exit_code, duration_ms, status, extracted_errors, output_excerpt, created_at
             FROM command_runs
             WHERE workspace_id = ?1 AND created_at >= ?2 AND status = 'failed'
             ORDER BY created_at DESC, seq DESC, id DESC
             LIMIT ?3"
        } else {
            "SELECT id, seq, source, command_redacted, exit_code, duration_ms, status, extracted_errors, output_excerpt, created_at
             FROM command_runs
             WHERE workspace_id = ?1 AND created_at >= ?2
             ORDER BY created_at DESC, seq DESC, id DESC
             LIMIT ?3"
        };
        let cmd_fetch = if linked_cmd_ids.is_some() {
            MAX_TIMELINE_LIMIT as i64
        } else {
            fetch_per_kind
        };
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt.query_map(params![workspace_id, cutoff, cmd_fetch], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, Option<i32>>(4)?,
                r.get::<_, i64>(5)?,
                r.get::<_, String>(6)?,
                r.get::<_, Option<String>>(7)?,
                r.get::<_, Option<String>>(8)?,
                r.get::<_, i64>(9)?,
            ))
        })?;
        for row in rows {
            let (id, seq, source, command_raw, exit_code, duration_ms, status, extracted, output_excerpt, created_at) = row?;
            if let Some(ref allow) = linked_cmd_ids {
                if !allow.contains(&id) {
                    continue;
                }
            }
            let summary = redact_and_truncate(&command_raw, 180);
            let error_excerpt = extracted
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| {
                    if status == "failed" {
                        output_excerpt.as_deref().filter(|s| !s.trim().is_empty())
                    } else {
                        None
                    }
                })
                .map(|s| redact_and_truncate(s, MAX_ERROR_PREVIEW_CHARS));
            entries.push(TimelineEntry {
                kind: "cmd".to_string(),
                id,
                seq: Some(seq),
                created_at_ms: created_at,
                created_at_utc: format_utc_ms(created_at),
                source: Some(egress_redact(&source)),
                summary,
                status: Some(status),
                rel_path: None,
                lines_added: None,
                lines_removed: None,
                reverted_by_rev_id: None,
                exit_code,
                duration_ms: Some(duration_ms),
                manifest_hash: None,
                error_excerpt,
                causal_links: Vec::new(),
            });
        }
    }

    if include_handoffs {
        let mut stmt = conn.prepare(
            "SELECT id, branch, authored_by, goal, status, next_steps, created_at
             FROM handoffs
             WHERE workspace_id = ?1 AND created_at >= ?2
             ORDER BY created_at DESC, id DESC
             LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![workspace_id, cutoff, fetch_per_kind], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, i64>(6)?,
            ))
        })?;
        for row in rows {
            let (id, branch, authored_by, goal, status, next_steps, created_at) = row?;
            let clean_goal = redact_and_truncate(&goal, 140);
            let clean_status = redact_and_truncate(&status, 140);
            let clean_next = redact_and_truncate(&next_steps, 120);
            let branch_tag = branch
                .as_deref()
                .map(sanitize_branch_name)
                .map(|b| format!("[{b}] "))
                .unwrap_or_default();
            let summary = format!("{branch_tag}{clean_goal} — {clean_status} (next: {clean_next})");
            entries.push(TimelineEntry {
                kind: "handoff".to_string(),
                id,
                seq: None,
                created_at_ms: created_at,
                created_at_utc: format_utc_ms(created_at),
                source: Some(egress_redact(&authored_by)),
                summary,
                status: Some("saved".to_string()),
                rel_path: None,
                lines_added: None,
                lines_removed: None,
                reverted_by_rev_id: None,
                exit_code: None,
                duration_ms: None,
                manifest_hash: None,
                error_excerpt: None,
                causal_links: Vec::new(),
            });
        }
    }

    if include_checkpoints {
        let mut stmt = conn.prepare(
            "SELECT id, label, manifest_hash, created_at
             FROM checkpoints
             WHERE workspace_id = ?1 AND created_at >= ?2
             ORDER BY created_at DESC, id DESC
             LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![workspace_id, cutoff, fetch_per_kind], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })?;
        for row in rows {
            let (id, label, manifest_hash, created_at) = row?;
            let clean_label = redact_and_truncate(&label, 120);
            let short_hash: String = manifest_hash.chars().take(12).collect();
            let summary = format!("checkpoint `{clean_label}` (manifest {short_hash})");
            entries.push(TimelineEntry {
                kind: "checkpoint".to_string(),
                id,
                seq: None,
                created_at_ms: created_at,
                created_at_utc: format_utc_ms(created_at),
                source: Some("checkpoint".to_string()),
                summary,
                status: Some("saved".to_string()),
                rel_path: None,
                lines_added: None,
                lines_removed: None,
                reverted_by_rev_id: None,
                exit_code: None,
                duration_ms: None,
                manifest_hash: Some(manifest_hash),
                error_excerpt: None,
                causal_links: Vec::new(),
            });
        }
    }

    entries.sort_by(|a, b| {
        b.created_at_ms
            .cmp(&a.created_at_ms)
            .then_with(|| b.seq.unwrap_or(0).cmp(&a.seq.unwrap_or(0)))
            .then_with(|| b.id.cmp(&a.id))
    });
    entries.truncate(limit);

    attach_causal_links(conn, workspace_id, &mut entries)?;
    Ok(entries)
}

/// Files a command touched before running (`EDITED_BEFORE`) or named in its output
/// (`MENTIONED_IN_OUTPUT`), one row per path: highest link confidence first, then most recent
/// revision, so `limit` cuts the least likely causes.
/// `MENTIONED_IN_OUTPUT` (1.0 / 0.4) and `EDITED_BEFORE` tiers (1.0 / 0.6 / 0.3) share one scale here.
pub fn linked_files_for_cmd(
    conn: &Connection,
    workspace_id: i64,
    (cmd_id, limit): (i64, usize),
) -> rusqlite::Result<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT r.rel_path FROM causal_links l
         JOIN file_revisions r ON (
             (l.source_type = 'file_rev' AND l.source_id = r.id AND l.target_type = 'cmd' AND l.target_id = ?2 AND l.relation = 'EDITED_BEFORE')
             OR (l.source_type = 'cmd' AND l.source_id = ?2 AND l.target_type = 'file_rev' AND l.target_id = r.id AND l.relation = 'MENTIONED_IN_OUTPUT')
         )
         WHERE l.workspace_id = ?1
         GROUP BY r.rel_path
         ORDER BY MAX(l.confidence) DESC, MAX(r.id) DESC
         LIMIT ?3",
    )?;
    let limit = i64::try_from(limit).unwrap_or(i64::MAX);
    let rows = stmt.query_map(params![workspace_id, cmd_id, limit], |r| r.get(0))?;
    rows.collect()
}

fn attach_causal_links(
    conn: &Connection,
    workspace_id: i64,
    entries: &mut [TimelineEntry],
) -> rusqlite::Result<()> {
    let mut rev_ids = HashSet::new();
    let mut cmd_ids = HashSet::new();
    for e in entries.iter() {
        match e.kind.as_str() {
            "edit" => {
                rev_ids.insert(e.id);
            }
            "cmd" => {
                cmd_ids.insert(e.id);
            }
            _ => {}
        }
    }
    if rev_ids.is_empty() && cmd_ids.is_empty() {
        return Ok(());
    }

    let mut by_entity: HashMap<(String, i64), Vec<CausalLinkSummary>> = HashMap::new();
    let mut stmt = conn.prepare(
        "SELECT source_type, source_id, target_type, target_id, relation, confidence
         FROM causal_links
         WHERE workspace_id = ?1
         ORDER BY confidence DESC, id DESC",
    )?;
    let rows = stmt.query_map(params![workspace_id], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, i64>(3)?,
            r.get::<_, String>(4)?,
            r.get::<_, f64>(5)?,
        ))
    })?;
    for row in rows {
        let (st, sid, tt, tid, relation, confidence) = row?;
        let src_relevant = (st == "file_rev" && rev_ids.contains(&sid))
            || (st == "cmd" && cmd_ids.contains(&sid));
        let tgt_relevant = (tt == "file_rev" && rev_ids.contains(&tid))
            || (tt == "cmd" && cmd_ids.contains(&tid));
        if src_relevant {
            let list = by_entity.entry((st.clone(), sid)).or_default();
            if list.len() < 6 {
                list.push(CausalLinkSummary {
                    relation: relation.clone(),
                    peer_type: tt.clone(),
                    peer_id: tid,
                    confidence,
                });
            }
        }
        if tgt_relevant {
            let list = by_entity.entry((tt, tid)).or_default();
            if list.len() < 6 {
                list.push(CausalLinkSummary {
                    relation,
                    peer_type: st,
                    peer_id: sid,
                    confidence,
                });
            }
        }
    }

    for entry in entries.iter_mut() {
        let key_type = match entry.kind.as_str() {
            "edit" => "file_rev",
            "cmd" => "cmd",
            _ => continue,
        };
        if let Some(links) = by_entity.remove(&(key_type.to_string(), entry.id)) {
            entry.causal_links = links;
        }
    }
    Ok(())
}

/// Searches `memory_fts` with workspace/time/kind filtering and egress redaction before truncation.
pub fn query_search_hits(
    conn: &Connection,
    workspace_id: i64,
    query: &SearchQuery<'_>,
) -> rusqlite::Result<SearchResult> {
    query_hybrid_search_hits(
        conn,
        workspace_id,
        query,
        &SemanticConfig::default(),
        HybridMode::FtsOnly,
    )
}

/// Hybrid FTS5 + Opt-in Local Ollama semantic search merged via Reciprocal Rank Fusion (RRF).
/// Strictly fail-open: if Ollama is disabled, unreachable, or no embeddings exist, returns FTS5 hits.
pub fn query_hybrid_search_hits(
    conn: &Connection,
    workspace_id: i64,
    query: &SearchQuery<'_>,
    semantic_cfg: &SemanticConfig,
    mode: HybridMode,
) -> rusqlite::Result<SearchResult> {
    const RRF_K: f64 = 60.0;

    let trimmed = query.keyword.trim();
    let limit = query.limit.clamp(1, MAX_SEARCH_LIMIT);
    if trimmed.is_empty() {
        return Ok(SearchResult {
            query: String::new(),
            since_hours: query.since_hours,
            kind: query.kind.as_str().to_string(),
            semantic_used: false,
            semantic_fallback_reason: None,
            count: 0,
            hits: Vec::new(),
        });
    }

    let cutoff = cutoff_ms(query.now_ms, query.since_hours);
    let entity_type_filter = match query.kind {
        SearchKindFilter::All => None,
        SearchKindFilter::FileRev => Some("file_rev"),
        SearchKindFilter::Cmd => Some("cmd"),
        SearchKindFilter::Handoff => Some("handoff"),
    };
    let fetch_limit = limit.saturating_mul(4).clamp(50, 500);
    let fts_raw = search_memory_filtered(
        conn,
        workspace_id,
        trimmed,
        entity_type_filter,
        cutoff,
        fetch_limit,
    )?;

    // Track RRF scores, source provenance, metadata, and raw content keyed by (entity_type, entity_id).
    struct Candidate {
        content: String,
        created_at_ms: Option<i64>,
        source: Option<String>,
        rrf_score: f64,
        from_fts: bool,
        from_semantic: bool,
    }
    let mut merged: HashMap<(String, i64), Candidate> = HashMap::new();
    let mut fts_rank = 0usize;

    for (entity_type, entity_id, content) in fts_raw {
        if !query.kind.matches(&entity_type) {
            continue;
        }
        let (created_at_ms, source) =
            lookup_entity_meta(conn, workspace_id, &entity_type, entity_id)?;
        if let Some(min_ts) = cutoff {
            match created_at_ms {
                Some(ts) if ts >= min_ts => {}
                _ => continue,
            }
        }
        fts_rank += 1;
        let rank_score = 1.0 / (RRF_K + fts_rank as f64);
        let entry = merged
            .entry((entity_type, entity_id))
            .or_insert_with(|| Candidate {
                content,
                created_at_ms,
                source,
                rrf_score: 0.0,
                from_fts: false,
                from_semantic: false,
            });
        entry.rrf_score += rank_score;
        entry.from_fts = true;
    }

    let want_semantic = match mode {
        HybridMode::Auto => semantic_cfg.enabled,
        HybridMode::ForceSemantic => true,
        HybridMode::FtsOnly => false,
    };

    let mut semantic_used = false;
    let mut semantic_fallback_reason = None;

    if want_semantic {
        let indexed_count = count_workspace_embeddings(conn, workspace_id, &semantic_cfg.model);
        if indexed_count == 0 {
            semantic_fallback_reason = Some(format!(
                "no embeddings indexed for model `{}` (run `cw index`)",
                semantic_cfg.model
            ));
        } else {
            match ollama_embed(semantic_cfg, trimmed) {
                Ok(qvec) => {
                    let sem_hits = search_semantic_embeddings_filtered(
                        conn,
                        workspace_id,
                        &semantic_cfg.model,
                        &qvec,
                        entity_type_filter,
                        fetch_limit,
                    )?;
                    semantic_used = true;
                    let mut sem_rank = 0usize;
                    for (entity_type, entity_id, _sim) in sem_hits {
                        if !query.kind.matches(&entity_type) {
                            continue;
                        }
                        if let Some(existing) = merged.get_mut(&(entity_type.clone(), entity_id)) {
                            sem_rank += 1;
                            existing.rrf_score += 1.0 / (RRF_K + sem_rank as f64);
                            existing.from_semantic = true;
                        } else if let Some(content) =
                            lookup_fts_content(conn, workspace_id, &entity_type, entity_id)?
                        {
                            let (created_at_ms, source) =
                                lookup_entity_meta(conn, workspace_id, &entity_type, entity_id)?;
                            if let Some(min_ts) = cutoff {
                                match created_at_ms {
                                    Some(ts) if ts >= min_ts => {}
                                    _ => continue,
                                }
                            }
                            sem_rank += 1;
                            let rank_score = 1.0 / (RRF_K + sem_rank as f64);
                            merged.insert(
                                (entity_type, entity_id),
                                Candidate {
                                    content,
                                    created_at_ms,
                                    source,
                                    rrf_score: rank_score,
                                    from_fts: false,
                                    from_semantic: true,
                                },
                            );
                        }
                    }
                }
                Err(e) => {
                    semantic_fallback_reason = Some(e);
                }
            }
        }
    }

    let mut ranked_hits: Vec<(f64, SearchHit)> = Vec::new();
    for ((entity_type, entity_id), cand) in merged {
        // Always redact full stored content BEFORE building a truncated preview.
        let redacted = egress_redact(&cand.content);
        let preview_lines = redacted
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .take(4)
            .collect::<Vec<_>>()
            .join(" | ");
        let preview = truncate_chars(&preview_lines, MAX_PREVIEW_CHARS);

        let score_source = match (cand.from_fts, cand.from_semantic) {
            (true, true) => "hybrid_rrf",
            (false, true) => "semantic",
            _ => "fts5",
        }
        .to_string();

        ranked_hits.push((
            cand.rrf_score,
            SearchHit {
                entity_type,
                entity_id,
                created_at_ms: cand.created_at_ms,
                created_at_utc: cand.created_at_ms.map(format_utc_ms),
                source: cand.source.map(|s| egress_redact(&s)),
                preview,
                score_source,
            },
        ));
    }

    ranked_hits.sort_by(|a, b| {
        if semantic_used {
            b.0.partial_cmp(&a.0)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| {
                    b.1.created_at_ms
                        .unwrap_or(0)
                        .cmp(&a.1.created_at_ms.unwrap_or(0))
                })
                .then_with(|| b.1.entity_id.cmp(&a.1.entity_id))
        } else {
            b.1.created_at_ms
                .unwrap_or(0)
                .cmp(&a.1.created_at_ms.unwrap_or(0))
                .then_with(|| b.1.entity_id.cmp(&a.1.entity_id))
        }
    });
    ranked_hits.truncate(limit);

    let hits: Vec<SearchHit> = ranked_hits.into_iter().map(|(_, h)| h).collect();

    Ok(SearchResult {
        query: trimmed.to_string(),
        since_hours: query.since_hours,
        kind: query.kind.as_str().to_string(),
        semantic_used,
        semantic_fallback_reason,
        count: hits.len(),
        hits,
    })
}

fn lookup_fts_content(
    conn: &Connection,
    workspace_id: i64,
    entity_type: &str,
    entity_id: i64,
) -> rusqlite::Result<Option<String>> {
    conn.query_row(
        "SELECT content FROM memory_fts
         WHERE workspace_id = ?1 AND entity_type = ?2 AND entity_id = ?3
         LIMIT 1",
        params![workspace_id, entity_type, entity_id],
        |r| r.get(0),
    )
    .optional()
}

fn lookup_entity_meta(
    conn: &Connection,
    workspace_id: i64,
    entity_type: &str,
    entity_id: i64,
) -> rusqlite::Result<(Option<i64>, Option<String>)> {
    let sql = match entity_type {
        "file_rev" => {
            "SELECT created_at, source FROM file_revisions WHERE workspace_id = ?1 AND id = ?2"
        }
        "cmd" => "SELECT created_at, source FROM command_runs WHERE workspace_id = ?1 AND id = ?2",
        "handoff" => {
            "SELECT created_at, authored_by FROM handoffs WHERE workspace_id = ?1 AND id = ?2"
        }
        _ => return Ok((None, None)),
    };
    let row = conn
        .query_row(sql, params![workspace_id, entity_id], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
        })
        .optional()?;
    match row {
        Some((ts, src)) => Ok((Some(ts), Some(src))),
        None => Ok((None, None)),
    }
}

/// Computes detailed workspace activity, negative memory, storage, and capsule token statistics.
pub fn query_detailed_stats(
    conn: &Connection,
    cas: &CasStore,
    db_path: &Path,
    ws: &WorkspaceInfo,
    since_hours: Option<u32>,
    now_ms: i64,
    capsule_budget_tokens: usize,
) -> rusqlite::Result<DetailedWorkspaceStats> {
    let cutoff = cutoff_ms(now_ms, since_hours).unwrap_or(i64::MIN);

    let revisions_total: i64 = conn.query_row(
        "SELECT COUNT(*) FROM file_revisions WHERE workspace_id = ?1 AND created_at >= ?2",
        params![ws.id, cutoff],
        |r| r.get(0),
    )?;
    let reverted_revisions: i64 = conn.query_row(
        "SELECT COUNT(*) FROM file_revisions WHERE workspace_id = ?1 AND created_at >= ?2 AND reverted_by_rev_id IS NOT NULL",
        params![ws.id, cutoff],
        |r| r.get(0),
    )?;

    let mut commands_total = 0i64;
    let mut commands_passed = 0i64;
    let mut commands_failed = 0i64;
    let mut commands_resolved = 0i64;
    let mut commands_flaky = 0i64;
    {
        let mut stmt = conn.prepare(
            "SELECT status, COUNT(*) FROM command_runs WHERE workspace_id = ?1 AND created_at >= ?2 GROUP BY status",
        )?;
        let rows = stmt.query_map(params![ws.id, cutoff], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })?;
        for row in rows {
            let (status, cnt) = row?;
            commands_total += cnt;
            match status.as_str() {
                "ok" | "passed" => commands_passed += cnt,
                "failed" => commands_failed += cnt,
                "resolved" => commands_resolved += cnt,
                "resolved_flaky" => commands_flaky += cnt,
                _ => {}
            }
        }
    }

    let causal_links_total: i64 = conn.query_row(
        "SELECT COUNT(*) FROM causal_links WHERE workspace_id = ?1 AND created_at >= ?2",
        params![ws.id, cutoff],
        |r| r.get(0),
    )?;
    let handoffs_total: i64 = conn.query_row(
        "SELECT COUNT(*) FROM handoffs WHERE workspace_id = ?1 AND created_at >= ?2",
        params![ws.id, cutoff],
        |r| r.get(0),
    )?;
    let checkpoints_total: i64 = conn.query_row(
        "SELECT COUNT(*) FROM checkpoints WHERE workspace_id = ?1 AND created_at >= ?2",
        params![ws.id, cutoff],
        |r| r.get(0),
    )?;
    let sessions_total: i64 = conn.query_row(
        "SELECT COUNT(*) FROM work_sessions WHERE workspace_id = ?1 AND last_active_at >= ?2",
        params![ws.id, cutoff],
        |r| r.get(0),
    )?;

    let mut source_map: BTreeMap<String, (i64, i64)> = BTreeMap::new();
    {
        let mut stmt = conn.prepare(
            "SELECT source, COUNT(*) FROM file_revisions WHERE workspace_id = ?1 AND created_at >= ?2 GROUP BY source",
        )?;
        let rows = stmt.query_map(params![ws.id, cutoff], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })?;
        for row in rows {
            let (src, cnt) = row?;
            source_map.entry(egress_redact(&src)).or_default().0 += cnt;
        }
    }
    {
        let mut stmt = conn.prepare(
            "SELECT source, COUNT(*) FROM command_runs WHERE workspace_id = ?1 AND created_at >= ?2 GROUP BY source",
        )?;
        let rows = stmt.query_map(params![ws.id, cutoff], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })?;
        for row in rows {
            let (src, cnt) = row?;
            source_map.entry(egress_redact(&src)).or_default().1 += cnt;
        }
    }
    let mut sources: Vec<SourceCount> = source_map
        .into_iter()
        .map(|(source, (revisions, commands))| SourceCount {
            source,
            revisions,
            commands,
        })
        .collect();
    sources.sort_by(|a, b| {
        (b.revisions + b.commands)
            .cmp(&(a.revisions + a.commands))
            .then_with(|| a.source.cmp(&b.source))
    });

    let mut top_files = Vec::new();
    {
        let mut stmt = conn.prepare(
            "SELECT rel_path,
                    COUNT(*) AS rev_cnt,
                    SUM(CASE WHEN reverted_by_rev_id IS NOT NULL THEN 1 ELSE 0 END) AS rev_reverted,
                    SUM(lines_added),
                    SUM(lines_removed)
             FROM file_revisions
             WHERE workspace_id = ?1 AND created_at >= ?2
             GROUP BY rel_path
             ORDER BY rev_cnt DESC, rel_path ASC
             LIMIT 5",
        )?;
        let rows = stmt.query_map(params![ws.id, cutoff], |r| {
            Ok(FileActivity {
                rel_path: egress_redact(&r.get::<_, String>(0)?),
                revisions: r.get(1)?,
                reverted: r.get(2)?,
                lines_added: r.get(3)?,
                lines_removed: r.get(4)?,
            })
        })?;
        for row in rows {
            top_files.push(row?);
        }
    }

    let cas_bytes = cas.total_size_bytes().unwrap_or(0);
    let db_bytes = file_len_or_zero(db_path)
        .saturating_add(file_len_or_zero(&with_suffix(db_path, "-wal")))
        .saturating_add(file_len_or_zero(&with_suffix(db_path, "-shm")));

    let capsule_estimated_tokens = compile_capsule(
        conn,
        cas,
        ws.id,
        &CompileOptions {
            max_tokens: capsule_budget_tokens,
            now_ms,
            nonce: Some("stats".to_string()),
            include_diffs: true,
        },
    )
    .map(|c| estimate_tokens(&c))
    .unwrap_or(0);

    let branch = ws
        .current_branch
        .as_deref()
        .map(sanitize_branch_name)
        .unwrap_or_else(|| "unknown".to_string());

    Ok(DetailedWorkspaceStats {
        workspace_id: ws.id,
        root_path: ws.root_path.clone(),
        branch,
        paused: ws.paused,
        since_hours,
        revisions_total,
        reverted_revisions,
        commands_total,
        commands_passed,
        commands_failed,
        commands_resolved,
        commands_flaky,
        causal_links_total,
        handoffs_total,
        checkpoints_total,
        sessions_total,
        sources,
        top_files,
        cas_bytes,
        db_bytes,
        capsule_estimated_tokens,
        capsule_budget_tokens,
    })
}

fn file_len_or_zero(path: &Path) -> u64 {
    fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

fn with_suffix(path: &Path, suffix: &str) -> std::path::PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    os.into()
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use crate::cas::CasStore;
    use crate::db::{init_db, open_db, record_file_revision, register_workspace, NewFileRevision};
    use crate::graph::{
        find_workspace, record_command_run, save_handoff, NewCommandRun,
    };

    use super::{
        format_utc_ms, query_detailed_stats, query_search_hits, query_timeline, SearchKindFilter,
        SearchQuery, TimelineKindFilter, TimelineQuery,
    };

    #[test]
    fn format_utc_ms_produces_exact_iso_timestamps() {
        assert_eq!(format_utc_ms(0), "1970-01-01 00:00:00Z");
        assert_eq!(format_utc_ms(1_700_000_000_000), "2023-11-14 22:13:20Z");
        assert_eq!(format_utc_ms(1_709_164_800_000), "2024-02-29 00:00:00Z");
    }

    #[test]
    fn timeline_search_and_stats_cover_reverts_links_and_redaction() {
        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("graph.db");
        let cas = CasStore::new(tmp.path().join("objects"), 2 * 1024 * 1024);
        let mut conn = open_db(&db_path).unwrap();
        init_db(&mut conn).unwrap();

        let base_ts = 1_750_000_000_000i64;
        let ws_id = register_workspace(&mut conn, "/tmp/demo-repo", Some("main"), base_ts).unwrap();

        let h0 = cas
            .put_bytes("src/main.rs", b"fn main() { println!(\"v0\"); }\n")
            .unwrap()
            .unwrap();
        let h1 = cas
            .put_bytes("src/main.rs", b"fn main() { broken(); }\n")
            .unwrap()
            .unwrap();

        let rev1 = record_file_revision(
            &mut conn,
            &NewFileRevision {
                workspace_id: ws_id,
                session_id: None,
                source: "claude-code",
                agent_session_id: None,
                rel_path: "src/main.rs",
                prev_blob_hash: Some(&h0),
                new_blob_hash: Some(&h1),
                lines_added: 1,
                lines_removed: 1,
                event_kind: "edit",
                created_at: base_ts + 1_000,
            },
        )
        .unwrap();

        let fail_cmd = record_command_run(
            &mut conn,
            &NewCommandRun {
                workspace_id: ws_id,
                session_id: None,
                source: "bash",
                agent_session_id: None,
                shell_session_id: Some("bash-1"),
                command_raw: "cargo test --token ghp_abcdefghijklmnopqrstuvwxyz0123456789",
                cwd: "/tmp/demo-repo",
                exit_code: Some(101),
                started_at: base_ts + 2_000,
                ended_at: Some(base_ts + 2_500),
                duration_ms: 500,
                raw_output: "error[E0425]: cannot find function `broken` in `src/main.rs:1`",
            },
        )
        .unwrap();
        assert_eq!(fail_cmd.status, "failed");

        // Revert src/main.rs back to h0.
        let rev2 = record_file_revision(
            &mut conn,
            &NewFileRevision {
                workspace_id: ws_id,
                session_id: None,
                source: "antigravity",
                agent_session_id: None,
                rel_path: "src/main.rs",
                prev_blob_hash: Some(&h1),
                new_blob_hash: Some(&h0),
                lines_added: 1,
                lines_removed: 1,
                event_kind: "edit",
                created_at: base_ts + 3_000,
            },
        )
        .unwrap();
        assert!(rev2.reverted_ids.contains(&rev1.id));

        save_handoff(
            &mut conn,
            ws_id,
            Some("main"),
            "agent",
            "Investigate E0425 with sk-ant-api03-1234567890abcdefghijklmnopqrstuvwxyz1234567890",
            "reverted broken edit",
            "add proper helper",
            base_ts + 4_000,
        )
        .unwrap();

        let timeline = query_timeline(
            &conn,
            ws_id,
            &TimelineQuery {
                limit: 20,
                since_hours: None,
                now_ms: base_ts + 5_000,
                kind: TimelineKindFilter::All,
                rel_path: None,
            },
        )
        .unwrap();
        assert_eq!(timeline.len(), 4);
        assert_eq!(timeline[0].kind, "handoff");
        assert!(
            !timeline[0].summary.contains("sk-ant-api03"),
            "secret leaked in handoff timeline summary: {}",
            timeline[0].summary
        );

        let rev1_entry = timeline
            .iter()
            .find(|e| e.kind == "edit" && e.id == rev1.id)
            .expect("rev1 missing");
        assert_eq!(rev1_entry.reverted_by_rev_id, Some(rev2.id));

        let cmd_entry = timeline
            .iter()
            .find(|e| e.kind == "cmd" && e.id == fail_cmd.id)
            .expect("fail_cmd missing");
        assert!(
            !cmd_entry.summary.contains("ghp_abcdef"),
            "secret leaked in command timeline summary: {}",
            cmd_entry.summary
        );
        assert!(
            !cmd_entry.causal_links.is_empty(),
            "expected causal link on failing command"
        );

        // File filter should include both edits and the causally linked failing command.
        let file_tl = query_timeline(
            &conn,
            ws_id,
            &TimelineQuery {
                limit: 20,
                since_hours: None,
                now_ms: base_ts + 5_000,
                kind: TimelineKindFilter::All,
                rel_path: Some("src/main.rs"),
            },
        )
        .unwrap();
        assert!(file_tl.iter().any(|e| e.kind == "edit" && e.id == rev1.id));
        assert!(file_tl.iter().any(|e| e.kind == "cmd" && e.id == fail_cmd.id));

        // Search (>= 3 chars FTS5 + < 3 chars LIKE + kind filter + redaction).
        let search = query_search_hits(
            &conn,
            ws_id,
            &SearchQuery {
                keyword: "E0425",
                limit: 10,
                since_hours: Some(24),
                now_ms: base_ts + 5_000,
                kind: SearchKindFilter::All,
            },
        )
        .unwrap();
        assert!(search.count >= 1);
        assert!(search
            .hits
            .iter()
            .all(|h| !h.preview.contains("sk-ant-api03") && !h.preview.contains("ghp_abcdef")));

        let short_search = query_search_hits(
            &conn,
            ws_id,
            &SearchQuery {
                keyword: "rs",
                limit: 10,
                since_hours: None,
                now_ms: base_ts + 5_000,
                kind: SearchKindFilter::FileRev,
            },
        )
        .unwrap();
        assert!(short_search.count >= 1);
        assert!(short_search.hits.iter().all(|h| h.entity_type == "file_rev"));

        // Detailed stats.
        let ws = find_workspace(&conn, "/tmp/demo-repo").unwrap().unwrap();
        let stats = query_detailed_stats(
            &conn,
            &cas,
            &db_path,
            &ws,
            Some(24),
            base_ts + 5_000,
            1200,
        )
        .unwrap();
        assert_eq!(stats.revisions_total, 2);
        assert_eq!(stats.reverted_revisions, 1);
        assert_eq!(stats.commands_total, 1);
        assert_eq!(stats.commands_failed, 1);
        assert_eq!(stats.handoffs_total, 1);
        assert!(stats.cas_bytes > 0);
        assert!(stats.db_bytes > 0);
        assert!(stats.capsule_estimated_tokens > 0);
        assert!(stats.sources.iter().any(|s| s.source == "claude-code" && s.revisions == 1));
        assert!(stats.sources.iter().any(|s| s.source == "bash" && s.commands == 1));
        assert_eq!(stats.top_files[0].rel_path, "src/main.rs");
        assert_eq!(stats.top_files[0].reverted, 1);
    }

    #[test]
    fn search_returns_newest_matches_above_fetch_limit_and_pushes_filters_to_sql() {
        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("many.db");
        let mut conn = open_db(&db_path).unwrap();
        init_db(&mut conn).unwrap();

        let base_ts = 1_750_000_000_000i64;
        let ws_id = register_workspace(&mut conn, "/tmp/many-repo", Some("main"), base_ts).unwrap();

        // Insert 600 commands matching "kwtest" (exceeding fetch_limit=500):
        // first 550 are old (10h ago), last 50 are recent (within 10m).
        let tx = conn.transaction().unwrap();
        for i in 1..=600i64 {
            let ts = if i <= 550 {
                base_ts - 10 * 3_600_000 + i * 1_000
            } else {
                base_ts - 300_000 + i * 1_000
            };
            let cmd = format!("cargo test kwtest #{i}");
            tx.execute(
                "INSERT INTO command_runs
                 (workspace_id, session_id, seq, source, agent_session_id, shell_session_id,
                  command_redacted, command_fingerprint, cwd, exit_code, started_at, ended_at,
                  duration_ms, output_excerpt, extracted_errors, status, created_at)
                 VALUES (?1, NULL, ?2, 'bash', NULL, NULL, ?3, 'fp', '/tmp/many-repo', 0, ?4, ?4, 10, NULL, NULL, 'ok', ?4)",
                rusqlite::params![ws_id, i, cmd, ts],
            )
            .unwrap();
            let id = tx.last_insert_rowid();
            tx.execute(
                "INSERT INTO memory_fts (workspace_id, entity_type, entity_id, content)
                 VALUES (?1, 'cmd', ?2, ?3)",
                rusqlite::params![ws_id, id, cmd],
            )
            .unwrap();
        }
        // Also add a dangling FTS row with missing parent metadata (created_at_ms == None)
        // and a newer handoff matching "kwtest" to test kind + cutoff pushdown.
        tx.execute(
            "INSERT INTO memory_fts (workspace_id, entity_type, entity_id, content)
             VALUES (?1, 'cmd', 999999, 'cargo test kwtest orphan')",
            rusqlite::params![ws_id],
        )
        .unwrap();
        tx.commit().unwrap();

        save_handoff(
            &mut conn,
            ws_id,
            Some("main"),
            "agent",
            "kwtest latest handoff",
            "done",
            "none",
            base_ts + 5_000_000,
        )
        .unwrap();

        // 1. All kinds, no time cutoff: newest hit must be the handoff, then #600..#597.
        let res_all = query_search_hits(
            &conn,
            ws_id,
            &SearchQuery {
                keyword: "kwtest",
                limit: 5,
                since_hours: None,
                now_ms: base_ts + 5_000_000,
                kind: SearchKindFilter::All,
            },
        )
        .unwrap();
        assert_eq!(res_all.count, 5);
        assert_eq!(res_all.hits[0].entity_type, "handoff");
        assert!(res_all.hits[1].preview.contains("#600"));
        assert!(res_all.hits[4].preview.contains("#597"));

        // 2. Kind=Cmd + since_hours=1: returns #600..#596, excluding handoff, old <=550, and orphan None row.
        let res_cmd = query_search_hits(
            &conn,
            ws_id,
            &SearchQuery {
                keyword: "kwtest",
                limit: 5,
                since_hours: Some(1),
                now_ms: base_ts + 1_000_000,
                kind: SearchKindFilter::Cmd,
            },
        )
        .unwrap();
        assert_eq!(res_cmd.count, 5);
        assert!(res_cmd.hits.iter().all(|h| h.entity_type == "cmd" && h.created_at_ms.is_some()));
        assert!(res_cmd.hits[0].preview.contains("#600"));
        assert!(res_cmd.hits[4].preview.contains("#596"));
    }
}
