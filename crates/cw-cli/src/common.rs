use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use cw_core::cas::CasStore;
use cw_core::config::{data_dir, CliOverrides, CwConfig};
use cw_core::db::{init_db, normalize_rel_path, open_db_with_timeout};
use cw_core::git::{
    current_branch, find_git_root, git_dirty_files, normalize_path, DirtyKind,
};
use cw_core::graph::{capture_file_revision, find_workspace, WorkspaceInfo};
use rusqlite::Connection;

pub struct WorkspaceCtx {
    pub data_dir: PathBuf,
    pub cfg: CwConfig,
    pub workspace_root: PathBuf,
    pub norm_root: String,
    pub conn: Connection,
    pub cas: CasStore,
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub fn resolve_workspace_root(start: Option<&Path>) -> io::Result<PathBuf> {
    let base = match start {
        Some(p) => dunce::canonicalize(p)?,
        None => dunce::canonicalize(std::env::current_dir()?)?,
    };
    Ok(find_git_root(&base).unwrap_or(base))
}

pub fn open_workspace_ctx(
    start: Option<&Path>,
    overrides: &CliOverrides,
) -> Result<WorkspaceCtx, String> {
    let dir = data_dir().map_err(|e| format!("data_dir error: {e}"))?;
    let cfg = CwConfig::load_default(overrides).map_err(|e| format!("config error: {e}"))?;
    let workspace_root =
        resolve_workspace_root(start).map_err(|e| format!("workspace path error: {e}"))?;
    let norm_root =
        normalize_path(&workspace_root).map_err(|e| format!("normalize workspace error: {e}"))?;

    let db_path = dir.join("graph.db");
    let mut conn = open_db_with_timeout(&db_path, cfg.busy_timeout_ms)
        .map_err(|e| format!("open db error: {e}"))?;
    init_db(&mut conn).map_err(|e| format!("init db error: {e}"))?;

    let cas = CasStore::new(dir.join("objects"), cfg.max_file_bytes);

    Ok(WorkspaceCtx {
        data_dir: dir,
        cfg,
        workspace_root,
        norm_root,
        conn,
        cas,
    })
}

pub fn require_registered_workspace(ctx: &WorkspaceCtx) -> Result<WorkspaceInfo, String> {
    find_workspace(&ctx.conn, &ctx.norm_root)
        .map_err(|e| format!("db lookup error: {e}"))?
        .ok_or_else(|| {
            format!(
                "workspace `{}` is not initialized; run `cw init` first",
                ctx.workspace_root.display()
            )
        })
}

pub fn refresh_branch_if_present(ctx: &mut WorkspaceCtx, ws_id: i64) -> Option<String> {
    let branch = current_branch(&ctx.workspace_root);
    if let Some(ref b) = branch {
        let _ = ctx.conn.execute(
            "UPDATE workspaces SET current_branch = ?1 WHERE id = ?2",
            rusqlite::params![b, ws_id],
        );
    }
    branch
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
        let resolved = resolve_existing_or_lexical(candidate)?;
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

fn resolve_existing_or_lexical(path: &Path) -> Option<PathBuf> {
    if path.exists() {
        return dunce::canonicalize(path).ok();
    }
    let parent = path.parent()?;
    let name = path.file_name()?;
    if parent.exists() {
        let canon_parent = dunce::canonicalize(parent).ok()?;
        return Some(canon_parent.join(name));
    }
    Some(path.to_path_buf())
}

fn normalize_lexical_path(path: &Path) -> String {
    let mut parts: Vec<String> = Vec::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => parts.push(p.as_os_str().to_string_lossy().into_owned()),
            Component::RootDir => {}
            Component::CurDir => {}
            Component::ParentDir => {
                let _ = parts.pop();
            }
            Component::Normal(n) => parts.push(n.to_string_lossy().into_owned()),
        }
    }
    parts.join("/")
}

pub fn file_mtime_and_size(path: &Path) -> Option<(i64, u64)> {
    let meta = fs::metadata(path).ok()?;
    let mtime_ms = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    Some((mtime_ms, meta.len()))
}

pub fn snapshot_dirty_map(workspace_root: &Path) -> HashMap<String, (i64, u64)> {
    let mut map = HashMap::new();
    let Ok(entries) = git_dirty_files(workspace_root) else {
        return map;
    };
    for entry in entries {
        let key = normalize_rel_path(&entry.rel_path);
        let stamp = if entry.kind == DirtyKind::Deleted {
            (-1i64, 0u64)
        } else {
            file_mtime_and_size(&workspace_root.join(&key)).unwrap_or((0, 0))
        };
        map.insert(key, stamp);
    }
    map
}

#[allow(clippy::too_many_arguments)]
pub fn capture_dirty_delta(
    ctx: &mut WorkspaceCtx,
    ws_id: i64,
    session_id: Option<i64>,
    agent_session_id: Option<&str>,
    before: &HashMap<String, (i64, u64)>,
    ended_at: i64,
) {
    let Ok(entries) = git_dirty_files(&ctx.workspace_root) else {
        return;
    };
    for entry in entries {
        let rel = normalize_rel_path(&entry.rel_path);
        let after_stamp = if entry.kind == DirtyKind::Deleted {
            (-1i64, 0u64)
        } else {
            file_mtime_and_size(&ctx.workspace_root.join(&rel)).unwrap_or((0, 0))
        };
        let changed = before.get(&rel).is_none_or(|b| *b != after_stamp);
        if changed {
            let _ = capture_file_revision(
                &mut ctx.conn,
                &ctx.cas,
                ws_id,
                &ctx.workspace_root,
                session_id,
                "git-snap",
                agent_session_id,
                &rel,
                None,
                ended_at,
            );
        }
    }
}

pub fn log_hook_error(data_dir_opt: Option<&Path>, context: &str, err: &str) {
    let dir = match data_dir_opt {
        Some(d) => d.to_path_buf(),
        None => match data_dir() {
            Ok(d) => d,
            Err(_) => return,
        },
    };
    let log_dir = dir.join("logs");
    if fs::create_dir_all(&log_dir).is_err() {
        return;
    }
    let log_path = log_dir.join("hook.log");
    if let Ok(meta) = fs::metadata(&log_path) {
        if meta.len() > 5 * 1024 * 1024 {
            let old = log_dir.join("hook.log.old");
            let _ = fs::remove_file(&old);
            let _ = fs::rename(&log_path, &old);
        }
    }
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(log_path) {
        let _ = writeln!(file, "[{}] {context}: {err}", now_ms());
    }
}
