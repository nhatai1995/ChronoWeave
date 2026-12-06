use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use cw_core::cas::CasStore;
use cw_core::compiler::{compile_capsule, wrap_untrusted, CompileOptions};
use cw_core::config::{data_dir, CliOverrides, CwConfig};
use cw_core::db::{init_db, normalize_rel_path, open_db_with_timeout, search_memory};
use cw_core::git::{find_git_root, normalize_path};
use cw_core::graph::{
    compute_unified_diff, find_workspace, save_handoff, WorkspaceInfo,
};
use rusqlite::{params, Connection, OptionalExtension};

static MCP_NONCE_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone)]
pub struct McpConfig {
    pub default_workspace: Option<PathBuf>,
    pub overrides: CliOverrides,
}

pub struct McpContext {
    pub cfg: CwConfig,
    pub conn: Connection,
    pub cas: CasStore,
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn next_nonce(ts: i64) -> String {
    let seq = MCP_NONCE_SEQ.fetch_add(1, Ordering::Relaxed);
    let seed = format!("mcp:{ts}:{}:{seq}", std::process::id());
    blake3::hash(seed.as_bytes()).to_hex()[..12].to_string()
}

pub fn open_ctx(mcp_cfg: &McpConfig) -> Result<McpContext, String> {
    let dir = data_dir().map_err(|e| format!("data_dir error: {e}"))?;
    let cfg =
        CwConfig::load_default(&mcp_cfg.overrides).map_err(|e| format!("config error: {e}"))?;
    let db_path = dir.join("graph.db");
    let mut conn = open_db_with_timeout(&db_path, cfg.busy_timeout_ms)
        .map_err(|e| format!("open db error: {e}"))?;
    init_db(&mut conn).map_err(|e| format!("init db error: {e}"))?;
    let cas = CasStore::new(dir.join("objects"), cfg.max_file_bytes);
    Ok(McpContext { cfg, conn, cas })
}

pub fn resolve_workspace(
    mcp_cfg: &McpConfig,
    explicit_path: Option<&str>,
) -> Result<(PathBuf, String), String> {
    let raw_path = match explicit_path.map(str::trim).filter(|s| !s.is_empty()) {
        Some(p) => PathBuf::from(p),
        None => match &mcp_cfg.default_workspace {
            Some(p) => p.clone(),
            None => std::env::current_dir().map_err(|e| format!("current_dir error: {e}"))?,
        },
    };
    let canonical = dunce::canonicalize(&raw_path)
        .map_err(|e| format!("invalid workspace path `{}`: {e}", raw_path.display()))?;
    let root = find_git_root(&canonical).unwrap_or(canonical);
    let norm = normalize_path(&root)
        .map_err(|e| format!("normalize workspace error: {e}"))?;
    Ok((root, norm))
}

fn require_ws(ctx: &McpContext, root: &Path, norm_root: &str) -> Result<WorkspaceInfo, String> {
    find_workspace(&ctx.conn, norm_root)
        .map_err(|e| format!("db lookup error: {e}"))?
        .ok_or_else(|| {
            format!(
                "workspace `{}` is not initialized in ChronoWeave (run `cw init`)",
                root.display()
            )
        })
}

/// Validates that `raw_path` resolves strictly inside `workspace_root` and returns a normalized
/// workspace-relative path, rejecting path traversal outside the workspace.
pub fn safe_rel_path(workspace_root: &Path, raw_path: &str) -> Option<String> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return None;
    }

    let norm_ws = normalize_path(workspace_root).ok()?;
    let candidate = Path::new(trimmed);

    if candidate.is_absolute() {
        let resolved = if candidate.exists() {
            dunce::canonicalize(candidate).ok()?
        } else {
            let parent = candidate.parent()?;
            let name = candidate.file_name()?;
            if parent.exists() {
                dunce::canonicalize(parent).ok()?.join(name)
            } else {
                candidate.to_path_buf()
            }
        };
        let resolved_norm = normalize_lexical_path(&resolved);
        let ws_prefix = format!("{}/", norm_ws.replace('\\', "/").trim_end_matches('/'));
        let res_fwd = resolved_norm.replace('\\', "/");
        let rel = if cfg!(windows) {
            let low_res = res_fwd.to_ascii_lowercase();
            let low_ws = ws_prefix.to_ascii_lowercase();
            if low_res.starts_with(&low_ws) {
                &res_fwd[low_ws.len()..]
            } else {
                return None;
            }
        } else {
            res_fwd.strip_prefix(&ws_prefix)?
        };
        let norm = normalize_rel_path(rel);
        if norm.is_empty() {
            None
        } else {
            Some(norm)
        }
    } else {
        let mut depth: i32 = 0;
        for comp in candidate.components() {
            match comp {
                Component::ParentDir => {
                    depth -= 1;
                    if depth < 0 {
                        return None;
                    }
                }
                Component::Normal(_) => depth += 1,
                Component::CurDir => {}
                Component::RootDir | Component::Prefix(_) => return None,
            }
        }
        let joined = workspace_root.join(candidate);
        if joined.exists() {
            let canon = normalize_path(&joined).ok()?;
            let ws_slash = norm_ws.replace('\\', "/");
            let c_slash = canon.replace('\\', "/");
            if !c_slash.starts_with(&format!("{}/", ws_slash.trim_end_matches('/'))) {
                return None;
            }
        }
        let norm = normalize_rel_path(trimmed);
        if norm.is_empty() {
            None
        } else {
            Some(norm)
        }
    }
}

fn normalize_lexical_path(path: &Path) -> String {
    let mut parts: Vec<String> = Vec::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => parts.push(p.as_os_str().to_string_lossy().into_owned()),
            Component::RootDir | Component::CurDir => {}
            Component::ParentDir => {
                let _ = parts.pop();
            }
            Component::Normal(n) => parts.push(n.to_string_lossy().into_owned()),
        }
    }
    parts.join("/")
}

pub fn op_get_work_capsule(
    mcp_cfg: &McpConfig,
    workspace_path: Option<&str>,
    max_tokens: Option<usize>,
) -> Result<String, String> {
    let ctx = open_ctx(mcp_cfg)?;
    let (root, norm) = resolve_workspace(mcp_cfg, workspace_path)?;
    let ws = require_ws(&ctx, &root, &norm)?;
    let budget = max_tokens
        .unwrap_or(ctx.cfg.default_capsule_tokens)
        .clamp(200, 4000);
    compile_capsule(
        &ctx.conn,
        &ctx.cas,
        ws.id,
        &CompileOptions {
            max_tokens: budget,
            now_ms: now_ms(),
            nonce: None,
            include_diffs: true,
        },
    )
    .map_err(|e| format!("compile_capsule failed: {e}"))
}

type FailureRow = (i64, String, Option<i32>, String, Option<String>, i64);

pub fn op_get_recent_failures(
    mcp_cfg: &McpConfig,
    workspace_path: Option<&str>,
    limit: Option<usize>,
) -> Result<String, String> {
    let ctx = open_ctx(mcp_cfg)?;
    let (root, norm) = resolve_workspace(mcp_cfg, workspace_path)?;
    let ws = require_ws(&ctx, &root, &norm)?;
    let safe_limit = limit.unwrap_or(5).clamp(1, 20) as i64;
    let ts = now_ms();
    let nonce = next_nonce(ts);

    let rows: Vec<FailureRow> = {
        let mut stmt = ctx
            .conn
            .prepare(
                "SELECT id, command_redacted, exit_code, status, extracted_errors, duration_ms
                 FROM command_runs
                 WHERE workspace_id = ?1 AND status IN ('failed', 'resolved_flaky')
                 ORDER BY id DESC LIMIT ?2",
            )
            .map_err(|e| e.to_string())?;
        let collected = stmt
            .query_map(params![ws.id, safe_limit], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            })
            .map_err(|e| e.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?;
        collected
    };

    if rows.is_empty() {
        return Ok(format!(
            "No recent unresolved or flaky failures in `{}`.",
            ws.root_path
        ));
    }

    let mut entries = Vec::new();
    for (cmd_id, cmd, exit_code, status, extracted, dur_ms) in rows {
        let files = query_linked_files(&ctx.conn, ws.id, cmd_id)?;
        let code_str = exit_code.map_or("?".to_string(), |c| c.to_string());
        let mut block = format!("- [{status} exit={code_str} {dur_ms}ms] `{cmd}`");
        if !files.is_empty() {
            block.push_str(&format!("\n  files: {}", files.join(", ")));
        }
        if let Some(err) = extracted {
            if !err.trim().is_empty() {
                block.push('\n');
                block.push_str(err.trim());
            }
        }
        entries.push(block);
    }

    let wrapped = wrap_untrusted("extracted_errors", &nonce, &entries.join("\n\n"));
    Ok(format!(
        "## Recent Failures ({})\n{wrapped}",
        ws.root_path
    ))
}

fn query_linked_files(
    conn: &Connection,
    workspace_id: i64,
    cmd_id: i64,
) -> Result<Vec<String>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT DISTINCT r.rel_path FROM causal_links l
             JOIN file_revisions r ON (
                 (l.source_type = 'file_rev' AND l.source_id = r.id AND l.target_type = 'cmd' AND l.target_id = ?2 AND l.relation = 'EDITED_BEFORE')
                 OR (l.source_type = 'cmd' AND l.source_id = ?2 AND l.target_type = 'file_rev' AND l.target_id = r.id AND l.relation = 'MENTIONED_IN_OUTPUT')
             )
             WHERE l.workspace_id = ?1
             LIMIT 6",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(params![workspace_id, cmd_id], |r| r.get(0))
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<String>, _>>()
        .map_err(|e| e.to_string())?;
    Ok(rows)
}

type RevRow = (
    i64,
    i64,
    String,
    String,
    Option<String>,
    Option<String>,
    i64,
    i64,
    Option<i64>,
);

pub fn op_trace_file_history(
    mcp_cfg: &McpConfig,
    file_path: &str,
    workspace_path: Option<&str>,
    limit: Option<usize>,
) -> Result<String, String> {
    let ctx = open_ctx(mcp_cfg)?;
    let (root, norm) = resolve_workspace(mcp_cfg, workspace_path)?;
    let ws = require_ws(&ctx, &root, &norm)?;
    let rel_path = safe_rel_path(&root, file_path).ok_or_else(|| {
        format!(
            "rejected file_path `{file_path}`: must stay inside workspace `{}`",
            root.display()
        )
    })?;
    let safe_limit = limit.unwrap_or(3).clamp(1, 20) as i64;
    let ts = now_ms();
    let nonce = next_nonce(ts);

    let revs: Vec<RevRow> = {
        let mut stmt = ctx
            .conn
            .prepare(
                "SELECT id, seq, source, event_kind, prev_blob_hash, new_blob_hash,
                        lines_added, lines_removed, reverted_by_rev_id
                 FROM file_revisions
                 WHERE workspace_id = ?1 AND rel_path = ?2
                 ORDER BY id DESC LIMIT ?3",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params![ws.id, &rel_path, safe_limit], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                    r.get(8)?,
                ))
            })
            .map_err(|e| e.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?;
        rows
    };

    if revs.is_empty() {
        return Ok(format!("No recorded history for `{rel_path}` in `{}`.", ws.root_path));
    }

    let mut sections = Vec::new();
    for (rev_id, seq, source, event_kind, prev_h, new_h, added, removed, rev_by) in revs {
        let rev_flag = match rev_by {
            Some(by_id) => format!(" [REVERTED by rev #{by_id}]"),
            None => String::new(),
        };
        let cmds = query_cmds_for_rev(&ctx.conn, ws.id, rev_id)?;
        let cmd_str = if cmds.is_empty() {
            String::new()
        } else {
            format!("\n  linked_cmds: {}", cmds.join("; "))
        };
        let diff_str = match compute_unified_diff(&ctx.cas, prev_h.as_deref(), new_h.as_deref(), 20) {
            Some(d) => format!("\n```diff\n{d}\n```"),
            None => String::new(),
        };
        sections.push(format!(
            "- seq #{seq} ({source}, {event_kind}, +{added}/-{removed}){rev_flag}{cmd_str}{diff_str}"
        ));
    }

    let wrapped = wrap_untrusted("diff", &nonce, &sections.join("\n\n"));
    Ok(format!("## File History: `{rel_path}`\n{wrapped}"))
}

fn query_cmds_for_rev(
    conn: &Connection,
    workspace_id: i64,
    rev_id: i64,
) -> Result<Vec<String>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT c.status, c.command_redacted, l.relation FROM causal_links l
             JOIN command_runs c ON (
                 (l.source_type = 'file_rev' AND l.source_id = ?2 AND l.target_type = 'cmd' AND l.target_id = c.id)
                 OR (l.target_type = 'file_rev' AND l.target_id = ?2 AND l.source_type = 'cmd' AND l.source_id = c.id)
             )
             WHERE l.workspace_id = ?1
             ORDER BY c.id DESC LIMIT 4",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(params![workspace_id, rev_id], |r| {
            let st: String = r.get(0)?;
            let cmd: String = r.get(1)?;
            let rel: String = r.get(2)?;
            Ok(format!("[{rel}/{st}] `{cmd}`"))
        })
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    Ok(rows)
}

pub fn op_search_causal_memory(
    mcp_cfg: &McpConfig,
    keyword: &str,
    workspace_path: Option<&str>,
    since_hours: Option<u64>,
) -> Result<String, String> {
    let trimmed = keyword.trim();
    if trimmed.is_empty() {
        return Err("keyword must not be empty".to_string());
    }
    let ctx = open_ctx(mcp_cfg)?;
    let (root, norm) = resolve_workspace(mcp_cfg, workspace_path)?;
    let ws = require_ws(&ctx, &root, &norm)?;

    let hours = since_hours.unwrap_or(48).clamp(1, 2160) as i64;
    let ts = now_ms();
    let cutoff = ts.saturating_sub(hours * 3_600_000);
    let nonce = next_nonce(ts);

    let hits = search_memory(&ctx.conn, ws.id, trimmed, 25)
        .map_err(|e| format!("search_memory failed: {e}"))?;

    let mut lines = Vec::new();
    for (entity_type, entity_id, content) in hits {
        let created_at = lookup_entity_created_at(&ctx.conn, &entity_type, entity_id)?;
        if let Some(t) = created_at {
            if t < cutoff {
                continue;
            }
        }
        let preview = content.lines().take(4).collect::<Vec<_>>().join(" | ");
        lines.push(format!("- [{entity_type} #{entity_id}] {preview}"));
    }

    if lines.is_empty() {
        return Ok(format!(
            "No causal memory matches for `{trimmed}` in the last {hours}h."
        ));
    }

    let wrapped = wrap_untrusted("memory_search", &nonce, &lines.join("\n"));
    Ok(format!(
        "## Causal Memory Search: `{trimmed}` (last {hours}h)\n{wrapped}"
    ))
}

fn lookup_entity_created_at(
    conn: &Connection,
    entity_type: &str,
    entity_id: i64,
) -> Result<Option<i64>, String> {
    let sql = match entity_type {
        "file_rev" => "SELECT created_at FROM file_revisions WHERE id = ?1",
        "cmd" => "SELECT created_at FROM command_runs WHERE id = ?1",
        "handoff" => "SELECT created_at FROM handoffs WHERE id = ?1",
        _ => return Ok(None),
    };
    conn.query_row(sql, params![entity_id], |r| r.get(0))
        .optional()
        .map_err(|e| e.to_string())
}

pub fn op_save_session_handoff(
    mcp_cfg: &McpConfig,
    goal: &str,
    status: &str,
    next_steps: &str,
    workspace_path: Option<&str>,
) -> Result<String, String> {
    if goal.trim().is_empty() {
        return Err("goal must not be empty".to_string());
    }
    let mut ctx = open_ctx(mcp_cfg)?;
    let (root, norm) = resolve_workspace(mcp_cfg, workspace_path)?;
    let ws = require_ws(&ctx, &root, &norm)?;

    let id = save_handoff(
        &mut ctx.conn,
        ws.id,
        ws.current_branch.as_deref(),
        "agent",
        goal.trim(),
        status.trim(),
        next_steps.trim(),
        now_ms(),
    )
    .map_err(|e| format!("save_handoff failed: {e}"))?;

    Ok(format!(
        "Saved agent handoff #{id} for workspace `{}`.",
        ws.root_path
    ))
}

pub fn op_list_workspaces(mcp_cfg: &McpConfig) -> Result<Vec<(i64, String, Option<String>)>, String> {
    let ctx = open_ctx(mcp_cfg)?;
    let mut stmt = ctx
        .conn
        .prepare("SELECT id, root_path, current_branch FROM workspaces ORDER BY id ASC")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    Ok(rows)
}

pub fn op_read_capsule_by_id(mcp_cfg: &McpConfig, ws_id: i64) -> Result<String, String> {
    let ctx = open_ctx(mcp_cfg)?;
    let exists: i64 = ctx
        .conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM workspaces WHERE id = ?1)",
            params![ws_id],
            |r| r.get(0),
        )
        .map_err(|e| e.to_string())?;
    if exists == 0 {
        return Err(format!("workspace #{ws_id} not found"));
    }
    compile_capsule(
        &ctx.conn,
        &ctx.cas,
        ws_id,
        &CompileOptions {
            max_tokens: ctx.cfg.default_capsule_tokens,
            now_ms: now_ms(),
            nonce: None,
            include_diffs: true,
        },
    )
    .map_err(|e| format!("compile_capsule failed: {e}"))
}

pub fn op_read_current_capsule(mcp_cfg: &McpConfig) -> Result<String, String> {
    op_get_work_capsule(mcp_cfg, None, None)
}
