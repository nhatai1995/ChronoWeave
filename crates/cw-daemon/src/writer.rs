use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Sender};
use std::thread;

use cw_core::cas::CasStore;
use cw_core::config::CwConfig;
use cw_core::db::{checkpoint_truncate_with_retry, init_db, open_db_with_timeout};
use cw_core::gc::{run_gc, GcReport};
use cw_core::git::{current_branch, find_git_root, normalize_path};
use cw_core::graph::{
    capture_file_revision, find_workspace, list_workspaces, reconcile_workspace_offline_changes,
    record_command_run_with_status, update_workspace_branch, upsert_session, NewCommandRun,
    WorkspaceInfo,
};
use rusqlite::Connection;
use tokio::sync::oneshot;
use tracing::{debug, error, warn};

#[derive(Debug)]
pub enum WriterCmd {
    FileChanged {
        workspace_id: i64,
        workspace_root: PathBuf,
        rel_path: String,
        now_ms: i64,
    },
    BranchChanged {
        workspace_id: i64,
        workspace_root: PathBuf,
    },
    ReconcileWorkspace {
        workspace_id: i64,
        workspace_root: PathBuf,
        now_ms: i64,
        reply: oneshot::Sender<Result<usize, String>>,
    },
    ShellCmdEnd {
        cwd: String,
        command: String,
        shell_session_id: Option<String>,
        exit_code: Option<i32>,
        ok: Option<bool>,
        started_at: Option<i64>,
        ended_at: Option<i64>,
        duration_ms: Option<i64>,
        output: Option<String>,
        now_ms: i64,
        reply: oneshot::Sender<Result<bool, String>>,
    },
    RunGc {
        now_ms: i64,
        reply: oneshot::Sender<Result<GcReport, String>>,
    },
    ListWorkspaces {
        reply: oneshot::Sender<Result<Vec<WorkspaceInfo>, String>>,
    },
    FlushBarrier {
        reply: oneshot::Sender<()>,
    },
    Shutdown {
        reply: oneshot::Sender<()>,
    },
}

/// Asynchronous handle to the single dedicated SQLite Writer Actor thread.
#[derive(Clone, Debug)]
pub struct WriterHandle {
    tx: Sender<WriterCmd>,
}

impl WriterHandle {
    pub fn spawn(data_dir: PathBuf, cfg: CwConfig) -> Result<Self, String> {
        let (tx, rx) = mpsc::channel::<WriterCmd>();
        let (init_tx, init_rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);

        thread::Builder::new()
            .name("cw-sqlite-writer".to_string())
            .spawn(move || {
                let db_path = data_dir.join("graph.db");
                let mut conn = match open_db_with_timeout(&db_path, cfg.busy_timeout_ms) {
                    Ok(c) => c,
                    Err(e) => {
                        let _ = init_tx.send(Err(format!("open_db failed: {e}")));
                        return;
                    }
                };
                if let Err(e) = init_db(&mut conn) {
                    let _ = init_tx.send(Err(format!("init_db failed: {e}")));
                    return;
                }
                let cas = CasStore::new(data_dir.join("objects"), cfg.max_file_bytes);
                let _ = init_tx.send(Ok(()));

                actor_loop(&mut conn, &cas, &cfg, rx);
            })
            .map_err(|e| format!("failed spawning writer thread: {e}"))?;

        init_rx
            .recv()
            .map_err(|_| "writer thread exited during startup".to_string())??;

        Ok(Self { tx })
    }

    pub fn send_file_changed(
        &self,
        workspace_id: i64,
        workspace_root: PathBuf,
        rel_path: String,
        now_ms: i64,
    ) {
        let _ = self.tx.send(WriterCmd::FileChanged {
            workspace_id,
            workspace_root,
            rel_path,
            now_ms,
        });
    }

    pub fn send_branch_changed(&self, workspace_id: i64, workspace_root: PathBuf) {
        let _ = self.tx.send(WriterCmd::BranchChanged {
            workspace_id,
            workspace_root,
        });
    }

    pub async fn reconcile_workspace(
        &self,
        workspace_id: i64,
        workspace_root: PathBuf,
        now_ms: i64,
    ) -> Result<usize, String> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(WriterCmd::ReconcileWorkspace {
                workspace_id,
                workspace_root,
                now_ms,
                reply,
            })
            .map_err(|_| "writer thread stopped".to_string())?;
        rx.await.map_err(|_| "writer dropped reply".to_string())?
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn record_shell_cmd_end(
        &self,
        cwd: String,
        command: String,
        shell_session_id: Option<String>,
        exit_code: Option<i32>,
        ok: Option<bool>,
        started_at: Option<i64>,
        ended_at: Option<i64>,
        duration_ms: Option<i64>,
        output: Option<String>,
        now_ms: i64,
    ) -> Result<bool, String> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(WriterCmd::ShellCmdEnd {
                cwd,
                command,
                shell_session_id,
                exit_code,
                ok,
                started_at,
                ended_at,
                duration_ms,
                output,
                now_ms,
                reply,
            })
            .map_err(|_| "writer thread stopped".to_string())?;
        rx.await.map_err(|_| "writer dropped reply".to_string())?
    }

    pub async fn run_gc(&self, now_ms: i64) -> Result<GcReport, String> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(WriterCmd::RunGc { now_ms, reply })
            .map_err(|_| "writer thread stopped".to_string())?;
        rx.await.map_err(|_| "writer dropped reply".to_string())?
    }

    pub async fn list_workspaces(&self) -> Result<Vec<WorkspaceInfo>, String> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(WriterCmd::ListWorkspaces { reply })
            .map_err(|_| "writer thread stopped".to_string())?;
        rx.await.map_err(|_| "writer dropped reply".to_string())?
    }

    pub async fn flush_barrier(&self) {
        let (reply, rx) = oneshot::channel();
        if self.tx.send(WriterCmd::FlushBarrier { reply }).is_ok() {
            let _ = rx.await;
        }
    }

    pub async fn shutdown(&self) {
        let (reply, rx) = oneshot::channel();
        if self.tx.send(WriterCmd::Shutdown { reply }).is_ok() {
            let _ = rx.await;
        }
    }
}

fn actor_loop(
    conn: &mut Connection,
    cas: &CasStore,
    cfg: &CwConfig,
    rx: mpsc::Receiver<WriterCmd>,
) {
    while let Ok(cmd) = rx.recv() {
        match cmd {
            WriterCmd::FileChanged {
                workspace_id,
                workspace_root,
                rel_path,
                now_ms,
            } => {
                if is_workspace_paused(conn, workspace_id) {
                    continue;
                }
                match capture_file_revision(
                    conn,
                    cas,
                    workspace_id,
                    &workspace_root,
                    None,
                    "daemon",
                    None,
                    &rel_path,
                    None,
                    now_ms,
                ) {
                    Ok(Some(rev)) => {
                        debug!(ws = workspace_id, rel = %rel_path, seq = rev.seq, "daemon captured file revision");
                    }
                    Ok(None) => {}
                    Err(e) => {
                        warn!(ws = workspace_id, rel = %rel_path, err = %e, "daemon file capture failed");
                    }
                }
            }
            WriterCmd::BranchChanged {
                workspace_id,
                workspace_root,
            } => {
                let branch = current_branch(&workspace_root);
                if let Err(e) = update_workspace_branch(conn, workspace_id, branch.as_deref()) {
                    warn!(ws = workspace_id, err = %e, "branch update failed");
                }
            }
            WriterCmd::ReconcileWorkspace {
                workspace_id,
                workspace_root,
                now_ms,
                reply,
            } => {
                let res = if is_workspace_paused(conn, workspace_id) {
                    Ok(0)
                } else {
                    let branch = current_branch(&workspace_root);
                    let _ = update_workspace_branch(conn, workspace_id, branch.as_deref());
                    reconcile_workspace_offline_changes(
                        conn,
                        cas,
                        workspace_id,
                        &workspace_root,
                        now_ms,
                    )
                    .map_err(|e| e.to_string())
                };
                let _ = reply.send(res);
            }
            WriterCmd::ShellCmdEnd {
                cwd,
                command,
                shell_session_id,
                exit_code,
                ok,
                started_at,
                ended_at,
                duration_ms,
                output,
                now_ms,
                reply,
            } => {
                let res = handle_shell_cmd_end(
                    conn,
                    &cwd,
                    &command,
                    shell_session_id.as_deref(),
                    exit_code,
                    ok,
                    started_at,
                    ended_at,
                    duration_ms,
                    output.as_deref(),
                    now_ms,
                );
                let _ = reply.send(res);
            }
            WriterCmd::RunGc { now_ms, reply } => {
                let res = run_gc(conn, cas, cfg, now_ms).map_err(|e| e.to_string());
                let _ = reply.send(res);
            }
            WriterCmd::ListWorkspaces { reply } => {
                let res = list_workspaces(conn).map_err(|e| e.to_string());
                let _ = reply.send(res);
            }
            WriterCmd::FlushBarrier { reply } => {
                let _ = reply.send(());
            }
            WriterCmd::Shutdown { reply } => {
                if let Err(e) = checkpoint_truncate_with_retry(conn) {
                    error!(err = %e, "shutdown checkpoint failed");
                }
                let _ = reply.send(());
                break;
            }
        }
    }
}

fn is_workspace_paused(conn: &Connection, workspace_id: i64) -> bool {
    conn.query_row(
        "SELECT paused FROM workspaces WHERE id = ?1",
        rusqlite::params![workspace_id],
        |r| r.get::<_, i64>(0),
    )
    .map(|v| v != 0)
    .unwrap_or(true)
}

#[allow(clippy::too_many_arguments)]
fn handle_shell_cmd_end(
    conn: &mut Connection,
    cwd: &str,
    command: &str,
    shell_session_id: Option<&str>,
    exit_code: Option<i32>,
    ok: Option<bool>,
    started_at: Option<i64>,
    ended_at: Option<i64>,
    duration_ms: Option<i64>,
    output: Option<&str>,
    now_ms: i64,
) -> Result<bool, String> {
    if command.trim().is_empty() {
        return Ok(false);
    }

    let cwd_path = Path::new(cwd);
    let Some(ws) = resolve_registered_workspace(conn, cwd_path)? else {
        return Ok(false);
    };
    if ws.paused {
        return Ok(false);
    }

    let ws_root = PathBuf::from(&ws.root_path);
    let branch = current_branch(&ws_root);
    let ts_end = ended_at.unwrap_or(now_ms);
    let dur = duration_ms.unwrap_or(0).max(0);
    let ts_start = started_at.unwrap_or_else(|| ts_end.saturating_sub(dur));

    let session_id = upsert_session(
        conn,
        ws.id,
        Some("powershell"),
        shell_session_id,
        branch.as_deref(),
        ts_end,
    )
    .map_err(|e| e.to_string())?;

    let effective_exit = exit_code.or_else(|| ok.map(|passed| if passed { 0 } else { 1 }));
    let run = NewCommandRun {
        workspace_id: ws.id,
        session_id: Some(session_id),
        source: "powershell",
        agent_session_id: shell_session_id,
        shell_session_id,
        command_raw: command,
        cwd,
        exit_code: effective_exit,
        started_at: ts_start,
        ended_at: Some(ts_end),
        duration_ms: dur,
        raw_output: output.unwrap_or(""),
    };

    record_command_run_with_status(conn, &run, None).map_err(|e| e.to_string())?;
    Ok(true)
}

fn resolve_registered_workspace(
    conn: &Connection,
    cwd: &Path,
) -> Result<Option<WorkspaceInfo>, String> {
    if let Some(git_root) = find_git_root(cwd) {
        if let Ok(norm) = normalize_path(&git_root) {
            if let Some(ws) = find_workspace(conn, &norm).map_err(|e| e.to_string())? {
                return Ok(Some(ws));
            }
        }
    }

    for ancestor in cwd.ancestors() {
        let Ok(norm) = normalize_path(ancestor) else {
            continue;
        };
        if let Some(ws) = find_workspace(conn, &norm).map_err(|e| e.to_string())? {
            return Ok(Some(ws));
        }
    }
    Ok(None)
}
