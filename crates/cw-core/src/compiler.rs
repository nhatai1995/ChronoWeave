use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;

use regex::Regex;
use rusqlite::{params, Connection, OptionalExtension};
use unicode_normalization::UnicodeNormalization;

use crate::cas::CasStore;
use crate::db::normalize_rel_path;
use crate::git::{find_git_root, git_dirty_files};
use crate::graph::{compute_unified_diff, latest_handoff, workspace_stats};
use crate::redactor::{shannon_entropy, SecretRedactor};

static NONCE_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone)]
pub struct CompileOptions {
    pub max_tokens: usize,
    pub now_ms: i64,
    pub nonce: Option<String>,
    pub include_diffs: bool,
}

impl Default for CompileOptions {
    fn default() -> Self {
        Self {
            max_tokens: 1200,
            now_ms: 0,
            nonce: None,
            include_diffs: true,
        }
    }
}

/// Estimates token count using V1.3 rule `ceil(utf8_bytes / 3)`.
pub fn estimate_tokens(text: &str) -> usize {
    if text.is_empty() {
        0
    } else {
        text.len().div_ceil(3)
    }
}

/// Returns `true` if `rel_path` is a lockfile or generated bundle that should be demoted
/// to a single summary line in Capsules.
pub fn is_demoted_file(rel_path: &str) -> bool {
    let low = rel_path.to_ascii_lowercase();
    let filename = low.rsplit(['/', '\\']).next().unwrap_or(&low);
    matches!(
        filename,
        "cargo.lock" | "package-lock.json" | "pnpm-lock.yaml" | "yarn.lock"
    ) || low.contains(".pb.")
        || low.ends_with(".min.js")
        || low.ends_with(".min.css")
        || low.ends_with(".lock")
}

/// Second-layer egress redaction applied before Capsule output leaves ChronoWeave.
pub fn egress_redact(input: &str) -> String {
    static STRAY_PEM_RE: OnceLock<Regex> = OnceLock::new();
    let pem_re = STRAY_PEM_RE.get_or_init(|| {
        Regex::new(r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----[^\r\n]*")
            .expect("valid stray pem regex")
    });

    let first_pass = SecretRedactor::global().redact(input).text;
    let pem_scrubbed = pem_re
        .replace_all(&first_pass, "[REDACTED:egress-pem-header]")
        .into_owned();

    let mut out_lines = Vec::new();
    for line in pem_scrubbed.lines() {
        out_lines.push(scrub_high_entropy_sensitive_line(line));
    }
    let mut joined = out_lines.join("\n");
    if pem_scrubbed.ends_with('\n') && !joined.ends_with('\n') {
        joined.push('\n');
    }
    joined
}

fn scrub_high_entropy_sensitive_line(line: &str) -> String {
    const KEYWORDS: &[&str] = &[
        "secret",
        "token",
        "apikey",
        "api_key",
        "password",
        "passwd",
        "private_key",
        "auth",
        "credential",
        "cookie",
        "session_key",
    ];
    let low = line.to_ascii_lowercase();
    if !KEYWORDS.iter().any(|k| low.contains(k)) {
        return line.to_string();
    }

    let mut replacements: Vec<(usize, usize)> = Vec::new();
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if is_token_delim(bytes[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && !is_token_delim(bytes[i]) {
            i += 1;
        }
        let tok = &line[start..i];
        if is_suspicious_egress_token(tok) {
            replacements.push((start, i));
        }
    }

    if replacements.is_empty() {
        return line.to_string();
    }

    let mut out = String::with_capacity(line.len());
    let mut cursor = 0;
    for (s, e) in replacements {
        out.push_str(&line[cursor..s]);
        out.push_str("[REDACTED:egress-high-entropy]");
        cursor = e;
    }
    out.push_str(&line[cursor..]);
    out
}

fn is_token_delim(b: u8) -> bool {
    b.is_ascii_whitespace()
        || matches!(
            b,
            b'=' | b':' | b'\'' | b'"' | b',' | b';' | b'(' | b')' | b'[' | b']' | b'{' | b'}'
        )
}

fn is_suspicious_egress_token(tok: &str) -> bool {
    if tok.len() < 28 || tok.starts_with("[REDACTED:") {
        return false;
    }
    if (tok.len() == 40 || tok.len() == 64) && tok.bytes().all(|b| b.is_ascii_hexdigit()) {
        return false;
    }
    if is_uuid_like(tok) || looks_like_source_path(tok) {
        return false;
    }
    shannon_entropy(tok) >= 4.2
}

fn is_uuid_like(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 36
        && b.iter().enumerate().all(|(idx, &ch)| {
            if matches!(idx, 8 | 13 | 18 | 23) {
                ch == b'-'
            } else {
                ch.is_ascii_hexdigit()
            }
        })
}

fn looks_like_source_path(tok: &str) -> bool {
    let low = tok.to_ascii_lowercase();
    (tok.contains('/') || tok.contains('\\'))
        && [".rs", ".ts", ".js", ".py", ".md", ".toml", ".json", ".lock"]
            .iter()
            .any(|ext| low.ends_with(ext))
}

/// Sanitizes untrusted text: removes zero-width chars, normalizes NFKC,
/// runs 2nd-layer egress redaction, and escapes all `<` characters against tag injection.
pub fn sanitize_untrusted_text(content: &str) -> String {
    let stripped_zw: String = content
        .chars()
        .filter(|&c| !matches!(c, '\u{200B}' | '\u{200C}' | '\u{200D}' | '\u{FEFF}' | '\u{2060}'))
        .collect();
    let normalized: String = stripped_zw.nfkc().collect();
    let scrubbed = egress_redact(&normalized);
    scrubbed.replace('<', "&lt;")
}

/// Applies NFKC normalization, 2nd-layer egress redaction, `<` escaping, and wraps untrusted data
/// with a per-response nonce boundary.
pub fn wrap_untrusted(source: &str, nonce: &str, content: &str) -> String {
    let safe = sanitize_untrusted_text(content);
    wrap_pre_sanitized(source, nonce, safe.trim())
}

fn wrap_pre_sanitized(source: &str, nonce: &str, safe_trimmed: &str) -> String {
    format!("<cw_untrusted_data nonce=\"{nonce}\" source=\"{source}\">\n{safe_trimmed}\n</cw_untrusted_data>")
}

/// Generates a 128-bit cryptographic nonce (32 lowercase hex chars) using the OS CSPRNG.
pub fn generate_nonce() -> String {
    let mut bytes = [0u8; 16];
    if getrandom::fill(&mut bytes).is_ok() {
        let mut hex = String::with_capacity(32);
        for b in bytes {
            use std::fmt::Write;
            let _ = write!(hex, "{b:02x}");
        }
        return hex;
    }
    let seq = NONCE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let seed = format!("fallback:{}:{seq}", std::process::id());
    blake3::hash(seed.as_bytes()).to_hex()[..32].to_string()
}

/// Restricts a Git branch label to safe identifier characters `[A-Za-z0-9._/@-]`, max 64 chars.
pub fn sanitize_branch_name(branch: &str) -> String {
    let cleaned: String = branch
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '/' | '@' | '-'))
        .take(64)
        .collect();
    if cleaned.is_empty() {
        "unknown".to_string()
    } else {
        cleaned
    }
}

fn sanitize_meta_label(raw: &str, max_chars: usize) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '<' | '>' | '`') {
                '_'
            } else {
                c
            }
        })
        .take(max_chars)
        .collect();
    egress_redact(&cleaned)
}

fn resolve_nonce(opts: &CompileOptions) -> String {
    if let Some(n) = &opts.nonce {
        let trimmed = n.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    generate_nonce()
}

/// Compiles a deterministic 0-token Work Capsule formatted in Markdown within `opts.max_tokens`.
pub fn compile_capsule(
    conn: &Connection,
    cas: &CasStore,
    workspace_id: i64,
    opts: &CompileOptions,
) -> rusqlite::Result<String> {
    let nonce = resolve_nonce(opts);
    let max_tokens = opts.max_tokens;
    if max_tokens == 0 {
        return Ok(String::new());
    }

    let b1 = max_tokens * 10 / 100;
    let b2 = max_tokens * 12 / 100;
    let b3 = max_tokens * 28 / 100;
    let b4 = max_tokens * 15 / 100;
    let b5 = max_tokens * 27 / 100;
    let b6 = max_tokens.saturating_sub(b1 + b2 + b3 + b4 + b5);

    let mut sections: Vec<String> = Vec::new();
    let mut rollover = 0usize;

    let meta = render_metadata_section(conn, workspace_id, b1 + rollover)?;
    apply_section_budget(&mut sections, &mut rollover, b1, meta);

    let handoff = render_handoff_section(conn, workspace_id, opts.now_ms, &nonce, b2 + rollover)?;
    apply_section_budget(&mut sections, &mut rollover, b2, handoff);

    let failures = render_failures_section(conn, workspace_id, &nonce, b3 + rollover)?;
    apply_section_budget(&mut sections, &mut rollover, b3, failures);

    let reverted = render_reverted_section(conn, workspace_id, &nonce, b4 + rollover)?;
    apply_section_budget(&mut sections, &mut rollover, b4, reverted);

    let active_files = render_files_section(conn, cas, workspace_id, opts, &nonce, b5 + rollover)?;
    apply_section_budget(&mut sections, &mut rollover, b5, active_files);

    let timeline = render_timeline_section(conn, workspace_id, &nonce, b6 + rollover)?;
    apply_section_budget(&mut sections, &mut rollover, b6, timeline);

    let mut combined = sections.join("\n\n");
    while estimate_tokens(&combined) > max_tokens && sections.len() > 1 {
        sections.pop();
        combined = sections.join("\n\n");
    }
    if estimate_tokens(&combined) > max_tokens {
        combined = truncate_utf8_bytes(&combined, max_tokens.saturating_mul(3));
    }
    Ok(combined)
}

fn apply_section_budget(
    sections: &mut Vec<String>,
    rollover: &mut usize,
    base_budget: usize,
    rendered: Option<String>,
) {
    let avail = base_budget.saturating_add(*rollover);
    if let Some(text) = rendered {
        let used = estimate_tokens(&text);
        *rollover = avail.saturating_sub(used);
        sections.push(text);
    } else {
        *rollover = avail;
    }
}

fn render_metadata_section(
    conn: &Connection,
    workspace_id: i64,
    budget: usize,
) -> rusqlite::Result<Option<String>> {
    let row: Option<(String, Option<String>, i64)> = conn
        .query_row(
            "SELECT root_path, current_branch, paused FROM workspaces WHERE id = ?1",
            params![workspace_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((root_path, branch, paused)) = row else {
        return Ok(None);
    };

    let clients: Vec<String> = {
        let mut stmt = conn.prepare(
            "SELECT DISTINCT client FROM work_sessions
             WHERE workspace_id = ?1 AND client IS NOT NULL
             ORDER BY last_active_at DESC LIMIT 4",
        )?;
        let rows = stmt
            .query_map(params![workspace_id], |r| r.get(0))?
            .collect::<Result<Vec<_>, _>>()?;
        rows
    };

    let stats = workspace_stats(conn, workspace_id)?;
    let ws_name_raw = Path::new(&root_path)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(&root_path);
    let ws_name = sanitize_meta_label(ws_name_raw, 80);
    let safe_root = sanitize_meta_label(&root_path, 200);
    let branch_str = branch
        .as_deref()
        .map(sanitize_branch_name)
        .unwrap_or_else(|| "unknown".to_string());
    let clients_str = if clients.is_empty() {
        "none".to_string()
    } else {
        sanitize_meta_label(&clients.join(", "), 80)
    };
    let paused_str = if paused != 0 { " | PAUSED" } else { "" };

    let text = format!(
        "## ChronoWeave Capsule: {ws_name} (`{branch_str}`{paused_str})\n- Path: `{safe_root}` | Clients: {clients_str} | Revs: {}, Cmds: {}, Open errors: {}",
        stats.revision_count, stats.command_count, stats.unresolved_failures
    );
    Ok(Some(fit_plain_to_budget(&text, budget)))
}

fn render_handoff_section(
    conn: &Connection,
    workspace_id: i64,
    now_ms: i64,
    nonce: &str,
    budget: usize,
) -> rusqlite::Result<Option<String>> {
    let Some(h) = latest_handoff(conn, workspace_id, now_ms)? else {
        return Ok(None);
    };
    let body = format!(
        "authored_by: {}\ngoal: {}\nstatus: {}\nnext_steps: {}",
        h.authored_by, h.goal, h.status, h.next_steps
    );
    Ok(Some(fit_wrapped_section(
        "### Latest Handoff",
        "handoff",
        nonce,
        &body,
        budget,
    )))
}

fn render_failures_section(
    conn: &Connection,
    workspace_id: i64,
    nonce: &str,
    budget: usize,
) -> rusqlite::Result<Option<String>> {
    let failures: Vec<(i64, String, Option<i32>, Option<String>)> = {
        let mut stmt = conn.prepare(
            "SELECT id, command_redacted, exit_code, extracted_errors
             FROM command_runs
             WHERE workspace_id = ?1 AND status = 'failed'
             ORDER BY id DESC LIMIT 3",
        )?;
        let rows = stmt
            .query_map(params![workspace_id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        rows
    };

    let flaky: Vec<(String, i64)> = {
        let mut stmt = conn.prepare(
            "SELECT command_redacted, COUNT(*) FROM command_runs
             WHERE workspace_id = ?1 AND status = 'resolved_flaky'
             GROUP BY command_fingerprint ORDER BY MAX(id) DESC LIMIT 2",
        )?;
        let rows = stmt
            .query_map(params![workspace_id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        rows
    };

    if failures.is_empty() && flaky.is_empty() {
        return Ok(None);
    }

    let mut blocks = Vec::new();
    for (cmd_id, cmd, exit_code, extracted) in failures {
        let linked = linked_files_for_cmd(conn, workspace_id, cmd_id)?;
        let code_str = exit_code.map_or("?".to_string(), |c| c.to_string());
        let mut entry = format!("[failed exit={code_str}] `{cmd}`");
        if !linked.is_empty() {
            entry.push_str(&format!("\nfiles: {}", linked.join(", ")));
        }
        if let Some(err) = extracted {
            if !err.trim().is_empty() {
                entry.push('\n');
                entry.push_str(err.trim());
            }
        }
        blocks.push(entry);
    }

    for (cmd, count) in flaky {
        blocks.push(format!(
            "[flaky warning x{count}] `{cmd}` passed on retry without code edits"
        ));
    }

    Ok(Some(fit_wrapped_section(
        "### Unresolved Failures",
        "extracted_errors",
        nonce,
        &blocks.join("\n\n"),
        budget,
    )))
}

fn linked_files_for_cmd(
    conn: &Connection,
    workspace_id: i64,
    cmd_id: i64,
) -> rusqlite::Result<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT DISTINCT r.rel_path FROM causal_links l
         JOIN file_revisions r ON (
             (l.source_type = 'file_rev' AND l.source_id = r.id AND l.target_type = 'cmd' AND l.target_id = ?2 AND l.relation = 'EDITED_BEFORE')
             OR (l.source_type = 'cmd' AND l.source_id = ?2 AND l.target_type = 'file_rev' AND l.target_id = r.id AND l.relation = 'MENTIONED_IN_OUTPUT')
         )
         WHERE l.workspace_id = ?1
         LIMIT 5",
    )?;
    let rows = stmt
        .query_map(params![workspace_id, cmd_id], |r| r.get(0))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

fn render_reverted_section(
    conn: &Connection,
    workspace_id: i64,
    nonce: &str,
    budget: usize,
) -> rusqlite::Result<Option<String>> {
    let rows: Vec<(String, i64, i64, i64, i64)> = {
        let mut stmt = conn.prepare(
            "SELECT rel_path, seq, reverted_by_rev_id, lines_added, lines_removed
             FROM file_revisions
             WHERE workspace_id = ?1 AND reverted_by_rev_id IS NOT NULL
             ORDER BY id DESC LIMIT 12",
        )?;
        let collected = stmt
            .query_map(params![workspace_id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        collected
    };

    if rows.is_empty() {
        return Ok(None);
    }

    let mut by_path: HashMap<String, (usize, i64, i64, i64, i64)> = HashMap::new();
    let mut order = Vec::new();
    for (path, seq, rev_by_id, added, removed) in rows {
        let revert_seq: i64 = conn
            .query_row(
                "SELECT seq FROM file_revisions WHERE id = ?1",
                params![rev_by_id],
                |r| r.get(0),
            )
            .unwrap_or(seq);
        let entry = by_path.entry(path.clone()).or_insert_with(|| {
            order.push(path);
            (0, 0, 0, seq, revert_seq)
        });
        entry.0 += 1;
        entry.1 += added;
        entry.2 += removed;
        entry.3 = entry.3.min(seq);
        entry.4 = entry.4.max(revert_seq);
    }

    let mut lines = Vec::new();
    for path in order {
        let (count, added, removed, min_seq, max_seq) = by_path[&path];
        let failed_cmd: Option<String> = conn
            .query_row(
                "SELECT command_redacted FROM command_runs
                 WHERE workspace_id = ?1 AND status IN ('failed', 'resolved', 'resolved_flaky')
                   AND exit_code != 0 AND seq >= ?2 AND seq <= ?3
                 ORDER BY id DESC LIMIT 1",
                params![workspace_id, min_seq, max_seq],
                |r| r.get(0),
            )
            .optional()?;
        let cmd_note = match failed_cmd {
            Some(c) => format!(" (failed during attempt: `{c}`)"),
            None => String::new(),
        };
        lines.push(format!(
            "- `{path}`: {count} revision(s) (+{added}/-{removed}) reverted{cmd_note}"
        ));
    }

    Ok(Some(fit_wrapped_section(
        "### Tried and Reverted (Dead Ends)",
        "reverted",
        nonce,
        &lines.join("\n"),
        budget,
    )))
}

struct ActiveFileSummary {
    rel_path: String,
    prev_blob_hash: Option<String>,
    new_blob_hash: Option<String>,
    lines_added: i64,
    lines_removed: i64,
    score: i64,
}

type ActiveFileRow = (i64, String, Option<String>, Option<String>, i64, i64);

fn render_files_section(
    conn: &Connection,
    cas: &CasStore,
    workspace_id: i64,
    opts: &CompileOptions,
    nonce: &str,
    budget: usize,
) -> rusqlite::Result<Option<String>> {
    let rows: Vec<ActiveFileRow> = {
        let mut stmt = conn.prepare(
            "SELECT r.id, r.rel_path, r.prev_blob_hash, r.new_blob_hash, r.lines_added, r.lines_removed
             FROM file_revisions r
             WHERE r.workspace_id = ?1
               AND r.reverted_by_rev_id IS NULL
               AND NOT EXISTS (
                   SELECT 1 FROM causal_links l
                   WHERE l.workspace_id = ?1 AND l.source_type = 'file_rev'
                     AND l.source_id = r.id AND l.relation = 'PRODUCED_BY'
               )
             ORDER BY r.id DESC LIMIT 40",
        )?;
        let collected = stmt
            .query_map(params![workspace_id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        collected
    };

    if rows.is_empty() {
        return Ok(None);
    }

    let root_path: Option<String> = conn
        .query_row(
            "SELECT root_path FROM workspaces WHERE id = ?1",
            params![workspace_id],
            |r| r.get(0),
        )
        .optional()?;
    let dirty_set: Option<HashSet<String>> = root_path
        .as_deref()
        .map(Path::new)
        .filter(|p| p.exists() && find_git_root(p).is_some())
        .and_then(|p| git_dirty_files(p).ok())
        .map(|entries| {
            entries
                .into_iter()
                .map(|e| normalize_rel_path(&e.rel_path))
                .collect()
        });

    let mut latest_by_path: HashMap<String, ActiveFileSummary> = HashMap::new();
    let mut recency_rank = 0i64;
    for (rev_id, rel_path, prev_hash, new_hash, added, removed) in rows {
        if latest_by_path.contains_key(&rel_path) {
            continue;
        }
        let mentioned: i64 = conn.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM causal_links l
                JOIN command_runs c ON c.id = l.source_id
                WHERE l.workspace_id = ?1 AND l.target_type = 'file_rev'
                  AND l.target_id = ?2 AND l.relation = 'MENTIONED_IN_OUTPUT'
                  AND c.status = 'failed'
            )",
            params![workspace_id, rev_id],
            |r| r.get(0),
        )?;
        let edited_before_fail: i64 = conn.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM causal_links l
                JOIN command_runs c ON c.id = l.target_id
                WHERE l.workspace_id = ?1 AND l.source_type = 'file_rev' AND l.source_id = ?2
                  AND l.relation = 'EDITED_BEFORE' AND c.status = 'failed'
            )",
            params![workspace_id, rev_id],
            |r| r.get(0),
        )?;

        if let Some(ref dirty) = dirty_set {
            if !dirty.contains(&rel_path) && mentioned == 0 && edited_before_fail == 0 {
                continue;
            }
        }

        let demoted = if is_demoted_file(&rel_path) { -500 } else { 0 };
        let score = mentioned * 100 + edited_before_fail * 50 + (40 - recency_rank) + demoted;
        recency_rank += 1;

        latest_by_path.insert(
            rel_path.clone(),
            ActiveFileSummary {
                rel_path,
                prev_blob_hash: prev_hash,
                new_blob_hash: new_hash,
                lines_added: added,
                lines_removed: removed,
                score,
            },
        );
    }

    if latest_by_path.is_empty() {
        return Ok(None);
    }

    let mut files: Vec<ActiveFileSummary> = latest_by_path.into_values().collect();
    files.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.rel_path.cmp(&b.rel_path)));
    files.truncate(4);

    let stats = workspace_stats(conn, workspace_id)?;
    let has_reverted: i64 = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM file_revisions WHERE workspace_id = ?1 AND reverted_by_rev_id IS NOT NULL)",
        params![workspace_id],
        |r| r.get(0),
    )?;
    // Eval v2 lean rule: avoid duplicating small git diffs on clean single-file sessions.
    let embed_diffs =
        opts.include_diffs && (stats.unresolved_failures > 0 || has_reverted != 0 || files.len() > 1);

    let mut parts = Vec::new();
    for file in &files {
        if is_demoted_file(&file.rel_path) || !embed_diffs {
            parts.push(format!(
                "- `{}` (+{}/-{})",
                file.rel_path, file.lines_added, file.lines_removed
            ));
            continue;
        }
        let diff = compute_unified_diff(
            cas,
            file.prev_blob_hash.as_deref(),
            file.new_blob_hash.as_deref(),
            20,
        );
        match diff {
            Some(d) => parts.push(format!(
                "#### `{}` (+{}/-{})\n```diff\n{}\n```",
                file.rel_path, file.lines_added, file.lines_removed, d
            )),
            None => parts.push(format!(
                "- `{}` (+{}/-{})",
                file.rel_path, file.lines_added, file.lines_removed
            )),
        }
    }

    Ok(Some(fit_wrapped_section(
        "### Key Active Files",
        "diff",
        nonce,
        &parts.join("\n"),
        budget,
    )))
}

fn is_readonly_inspection_cmd(cmd: &str) -> bool {
    let trimmed = cmd.trim();
    let low = trimmed.to_ascii_lowercase();
    let first = low.split_whitespace().next().unwrap_or("");
    let first_base = first
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(first)
        .strip_suffix(".exe")
        .unwrap_or(first);

    if matches!(
        first_base,
        "cat" | "head" | "tail" | "wc" | "ls" | "dir" | "pwd" | "echo" | "rg" | "grep"
            | "find" | "which" | "where" | "type" | "get-content" | "get-childitem"
            | "select-string" | "test-path" | "gc" | "gci" | "sls"
    ) {
        return true;
    }
    if first_base == "git" {
        let sub = low.split_whitespace().skip(1).find(|t| !t.starts_with('-')).unwrap_or("");
        return matches!(
            sub,
            "status" | "log" | "diff" | "show" | "branch" | "rev-parse"
        );
    }
    false
}

fn render_timeline_section(
    conn: &Connection,
    workspace_id: i64,
    nonce: &str,
    budget: usize,
) -> rusqlite::Result<Option<String>> {
    let cmds: Vec<(String, String, Option<i32>, i64)> = {
        let mut stmt = conn.prepare(
            "SELECT status, command_redacted, exit_code, duration_ms
             FROM command_runs WHERE workspace_id = ?1
             ORDER BY id DESC LIMIT 20",
        )?;
        let rows = stmt
            .query_map(params![workspace_id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        rows
    };

    if cmds.is_empty() {
        return Ok(None);
    }

    let mut meaningful: Vec<_> = cmds
        .iter()
        .filter(|(st, cmd, _, _)| st != "ok" || !is_readonly_inspection_cmd(cmd))
        .take(5)
        .cloned()
        .collect();
    if meaningful.is_empty() {
        meaningful = cmds.into_iter().take(5).collect();
    }

    let mut lines = Vec::new();
    for (status, cmd, exit_code, dur) in meaningful.into_iter().rev() {
        let code_str = exit_code.map_or("-".to_string(), |c| c.to_string());
        lines.push(format!("- [{status} exit={code_str} {dur}ms] `{cmd}`"));
    }

    Ok(Some(fit_wrapped_section(
        "### Recent Commands",
        "timeline",
        nonce,
        &lines.join("\n"),
        budget,
    )))
}

fn fit_plain_to_budget(text: &str, budget_tokens: usize) -> String {
    if estimate_tokens(text) <= budget_tokens {
        return text.to_string();
    }
    truncate_utf8_bytes(text, budget_tokens.saturating_mul(3))
}

fn fit_wrapped_section(
    heading: &str,
    source: &str,
    nonce: &str,
    body: &str,
    budget_tokens: usize,
) -> String {
    // S1 fix: ALWAYS sanitize & redact the full body BEFORE truncating to budget!
    let safe_body = sanitize_untrusted_text(body);
    let trimmed_safe = safe_body.trim();
    let wrapped = wrap_pre_sanitized(source, nonce, trimmed_safe);
    let full = format!("{heading}\n{wrapped}");
    if estimate_tokens(&full) <= budget_tokens {
        return full;
    }

    let empty_shell = format!(
        "{heading}\n{}",
        wrap_pre_sanitized(source, nonce, "... [truncated]")
    );
    let shell_tokens = estimate_tokens(&empty_shell);
    let inner_budget_bytes = budget_tokens.saturating_sub(shell_tokens).saturating_mul(3);
    let truncated_safe = if inner_budget_bytes == 0 {
        "... [truncated]".to_string()
    } else {
        let prefix = truncate_redacted_safely(trimmed_safe, inner_budget_bytes);
        if prefix.is_empty() {
            "... [truncated]".to_string()
        } else {
            format!("{prefix}\n... [truncated]")
        }
    };

    format!(
        "{heading}\n{}",
        wrap_pre_sanitized(source, nonce, &truncated_safe)
    )
}

fn truncate_redacted_safely(safe_text: &str, max_bytes: usize) -> String {
    if safe_text.len() <= max_bytes {
        return safe_text.to_string();
    }
    let slice = truncate_utf8_bytes(safe_text, max_bytes);
    if let Some(last_nl) = slice.rfind('\n') {
        if last_nl > 0 {
            return safe_text[..last_nl].to_string();
        }
    }
    // Single-line fallback: avoid cutting inside a `[REDACTED:...]` marker.
    if let Some(open_idx) = slice.rfind("[REDACTED:") {
        if !slice[open_idx..].contains(']') {
            return slice[..open_idx].trim_end().to_string();
        }
    }
    slice
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes.min(s.len());
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}
