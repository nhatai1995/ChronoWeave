use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TryRecvError, TrySendError};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cw_core::cas::CasStore;
use cw_core::config::CwConfig;
use cw_core::db::{checkpoint_truncate_with_retry, init_db, open_db_with_timeout};
use cw_core::gc::{run_gc, GcReport};
use cw_core::git::{current_branch, find_git_root, normalize_path, read_cwignore};
use cw_core::graph::{
    capture_file_revisions_batch_with_kind, collect_reconcile_candidates, find_workspace,
    list_workspaces, record_command_run_with_status, update_workspace_branch, upsert_session,
    BatchFileItem, NewCommandRun, WorkspaceInfo,
};
use cw_core::redactor::SecretRedactor;
use rusqlite::{params, Connection, OptionalExtension};
use tokio::sync::oneshot;
use tracing::{debug, error, warn};

const WRITER_CHANNEL_CAP: usize = 4096;
const FILE_BATCH_MAX: usize = 64;
const RECONCILE_SLICE_MAX: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RescanReason {
    CatchUp,
    ErrorRetry,
}

#[derive(Debug)]
enum FileEvent {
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
}

#[derive(Debug)]
enum CtrlCmd {
    ReconcileWorkspace {
        workspace_id: i64,
        workspace_root: PathBuf,
        now_ms: i64,
        reply: oneshot::Sender<Result<usize, String>>,
    },
    RefreshCwignore {
        workspace_id: i64,
        workspace_root: PathBuf,
    },
    ShellCmdEnd {
        cwd: String,
        command: String,
        source: Option<String>,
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

/// Asynchronous handle to the dedicated SQLite Writer Actor thread.
/// File events flow through a bounded queue (`4096`), while control/shell commands and priority
/// shutdown use a separate unbounded wakeable channel so async callers never block Tokio workers.
#[derive(Clone, Debug)]
pub struct WriterHandle {
    file_tx: SyncSender<FileEvent>,
    ctrl_tx: Sender<CtrlCmd>,
    shutdown_flag: Arc<AtomicBool>,
    wake: Arc<(Mutex<()>, Condvar)>,
    rescan_needed: Arc<Mutex<HashMap<i64, RescanReason>>>,
    reconcile_clean: Arc<Mutex<HashSet<i64>>>,
}

impl WriterHandle {
    pub fn spawn(data_dir: PathBuf, cfg: CwConfig) -> Result<Self, String> {
        let (file_tx, file_rx) = mpsc::sync_channel::<FileEvent>(WRITER_CHANNEL_CAP);
        let (ctrl_tx, ctrl_rx) = mpsc::channel::<CtrlCmd>();
        let shutdown_flag = Arc::new(AtomicBool::new(false));
        let wake = Arc::new((Mutex::new(()), Condvar::new()));
        let rescan_needed = Arc::new(Mutex::new(HashMap::new()));
        let reconcile_clean = Arc::new(Mutex::new(HashSet::new()));
        let (init_tx, init_rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);

        let flag_cl = Arc::clone(&shutdown_flag);
        let wake_cl = Arc::clone(&wake);
        let rescan_cl = Arc::clone(&rescan_needed);
        let clean_cl = Arc::clone(&reconcile_clean);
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

                actor_loop(
                    &mut conn,
                    &cas,
                    &cfg,
                    file_rx,
                    ctrl_rx,
                    flag_cl,
                    wake_cl,
                    rescan_cl,
                    clean_cl,
                );
            })
            .map_err(|e| format!("failed spawning writer thread: {e}"))?;

        init_rx
            .recv()
            .map_err(|_| "writer thread exited during startup".to_string())??;

        Ok(Self {
            file_tx,
            ctrl_tx,
            shutdown_flag,
            wake,
            rescan_needed,
            reconcile_clean,
        })
    }

    fn notify_actor(&self) {
        self.wake.1.notify_one();
    }

    pub fn take_rescan_requests(&self) -> Vec<(i64, RescanReason)> {
        if let Ok(mut guard) = self.rescan_needed.lock() {
            guard.drain().collect()
        } else {
            Vec::new()
        }
    }

    pub fn take_clean_reconciles(&self) -> Vec<i64> {
        if let Ok(mut guard) = self.reconcile_clean.lock() {
            guard.drain().collect()
        } else {
            Vec::new()
        }
    }

    pub fn invalidate_cwignore(&self, workspace_id: i64, workspace_root: PathBuf) {
        if self
            .ctrl_tx
            .send(CtrlCmd::RefreshCwignore {
                workspace_id,
                workspace_root,
            })
            .is_ok()
        {
            self.notify_actor();
        }
    }

    pub fn send_file_changed(
        &self,
        workspace_id: i64,
        workspace_root: PathBuf,
        rel_path: String,
        now_ms: i64,
    ) -> bool {
        match self.file_tx.try_send(FileEvent::FileChanged {
            workspace_id,
            workspace_root,
            rel_path,
            now_ms,
        }) {
            Ok(()) => {
                self.notify_actor();
                true
            }
            Err(TrySendError::Full(_)) => {
                warn!(
                    ws = workspace_id,
                    "writer channel full; scheduling workspace rescan to catch up"
                );
                false
            }
            Err(TrySendError::Disconnected(_)) => true,
        }
    }

    pub fn send_branch_changed(&self, workspace_id: i64, workspace_root: PathBuf) {
        if self
            .file_tx
            .try_send(FileEvent::BranchChanged {
                workspace_id,
                workspace_root,
            })
            .is_ok()
        {
            self.notify_actor();
        }
    }

    pub async fn reconcile_workspace(
        &self,
        workspace_id: i64,
        workspace_root: PathBuf,
        now_ms: i64,
    ) -> Result<usize, String> {
        let (reply, rx) = oneshot::channel();
        self.ctrl_tx
            .send(CtrlCmd::ReconcileWorkspace {
                workspace_id,
                workspace_root,
                now_ms,
                reply,
            })
            .map_err(|_| "writer thread stopped".to_string())?;
        self.notify_actor();
        rx.await.map_err(|_| "writer dropped reply".to_string())?
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn record_shell_cmd_end(
        &self,
        cwd: String,
        command: String,
        source: Option<String>,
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
        self.ctrl_tx
            .send(CtrlCmd::ShellCmdEnd {
                cwd,
                command,
                source,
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
        self.notify_actor();
        rx.await.map_err(|_| "writer dropped reply".to_string())?
    }

    pub async fn run_gc(&self, now_ms: i64) -> Result<GcReport, String> {
        let (reply, rx) = oneshot::channel();
        self.ctrl_tx
            .send(CtrlCmd::RunGc { now_ms, reply })
            .map_err(|_| "writer thread stopped".to_string())?;
        self.notify_actor();
        rx.await.map_err(|_| "writer dropped reply".to_string())?
    }

    pub async fn list_workspaces(&self) -> Result<Vec<WorkspaceInfo>, String> {
        let (reply, rx) = oneshot::channel();
        self.ctrl_tx
            .send(CtrlCmd::ListWorkspaces { reply })
            .map_err(|_| "writer thread stopped".to_string())?;
        self.notify_actor();
        rx.await.map_err(|_| "writer dropped reply".to_string())?
    }

    pub async fn flush_barrier(&self) {
        let (reply, rx) = oneshot::channel();
        if self.ctrl_tx.send(CtrlCmd::FlushBarrier { reply }).is_ok() {
            self.notify_actor();
            let _ = rx.await;
        }
    }

    pub async fn shutdown(&self) {
        self.shutdown_flag.store(true, Ordering::Release);
        let (reply, rx) = oneshot::channel();
        if self.ctrl_tx.send(CtrlCmd::Shutdown { reply }).is_ok() {
            self.wake.1.notify_all();
            let _ = rx.await;
        }
    }
}

struct ActiveReconcile {
    workspace_id: i64,
    workspace_root: PathBuf,
    now_ms: i64,
    cwignore: Vec<String>,
    remaining: VecDeque<String>,
    recorded_total: usize,
    rescan_after_finish: bool,
    had_errors: bool,
    reply: Option<oneshot::Sender<Result<usize, String>>>,
}

fn record_rescan(
    map: &Arc<Mutex<HashMap<i64, RescanReason>>>,
    ws_id: i64,
    reason: RescanReason,
) {
    if let Ok(mut g) = map.lock() {
        match g.get_mut(&ws_id) {
            Some(existing) if reason == RescanReason::CatchUp => {
                *existing = RescanReason::CatchUp;
            }
            Some(_) => {}
            None => {
                g.insert(ws_id, reason);
            }
        }
    }
}

fn current_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn finish_shutdown(
    conn: &mut Connection,
    ctrl_rx: &Receiver<CtrlCmd>,
    active_reconcile: &mut Option<ActiveReconcile>,
    pending_reconciles: &mut VecDeque<ActiveReconcile>,
) {
    if let Some(mut rec) = active_reconcile.take() {
        if let Some(r) = rec.reply.take() {
            let _ = r.send(Ok(rec.recorded_total));
        }
    }
    while let Some(mut rec) = pending_reconciles.pop_front() {
        if let Some(r) = rec.reply.take() {
            let _ = r.send(Ok(0));
        }
    }
    if let Err(e) = checkpoint_truncate_with_retry(conn) {
        error!(err = %e, "shutdown checkpoint failed");
    }
    while let Ok(cmd) = ctrl_rx.try_recv() {
        match cmd {
            CtrlCmd::Shutdown { reply } => {
                let _ = reply.send(());
            }
            CtrlCmd::ReconcileWorkspace { reply, .. } => {
                let _ = reply.send(Err("daemon shutting down".to_string()));
            }
            CtrlCmd::RefreshCwignore { .. } => {}
            CtrlCmd::ShellCmdEnd { reply, .. } => {
                let _ = reply.send(Err("daemon shutting down".to_string()));
            }
            CtrlCmd::RunGc { reply, .. } => {
                let _ = reply.send(Err("daemon shutting down".to_string()));
            }
            CtrlCmd::ListWorkspaces { reply } => {
                let _ = reply.send(Err("daemon shutting down".to_string()));
            }
            CtrlCmd::FlushBarrier { reply } => {
                let _ = reply.send(());
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn actor_loop(
    conn: &mut Connection,
    cas: &CasStore,
    cfg: &CwConfig,
    file_rx: Receiver<FileEvent>,
    ctrl_rx: Receiver<CtrlCmd>,
    shutdown_flag: Arc<AtomicBool>,
    wake: Arc<(Mutex<()>, Condvar)>,
    rescan_needed: Arc<Mutex<HashMap<i64, RescanReason>>>,
    reconcile_clean: Arc<Mutex<HashSet<i64>>>,
) {
    let mut cwignore_cache: HashMap<i64, Vec<String>> = HashMap::new();
    let mut paused_cache: HashMap<i64, bool> = HashMap::new();
    let mut active_reconcile: Option<ActiveReconcile> = None;
    let mut pending_reconciles: VecDeque<ActiveReconcile> = VecDeque::new();

    loop {
        if shutdown_flag.load(Ordering::Acquire) {
            finish_shutdown(
                conn,
                &ctrl_rx,
                &mut active_reconcile,
                &mut pending_reconciles,
            );
            break;
        }

        let mut did_work = false;
        let mut ctrl_disconnected = false;

        // 1. Always prioritize control/shell commands ahead of burst file events and reconcile slices.
        loop {
            if shutdown_flag.load(Ordering::Acquire) {
                finish_shutdown(
                    conn,
                    &ctrl_rx,
                    &mut active_reconcile,
                    &mut pending_reconciles,
                );
                return;
            }
            match ctrl_rx.try_recv() {
                Ok(cmd) => {
                    did_work = true;
                    match cmd {
                        CtrlCmd::ReconcileWorkspace {
                            workspace_id,
                            workspace_root,
                            now_ms,
                            reply,
                        } => {
                            while !shutdown_flag.load(Ordering::Acquire)
                                && drain_and_process_file_batch(
                                    conn,
                                    cas,
                                    &file_rx,
                                    &shutdown_flag,
                                    &mut cwignore_cache,
                                    &mut paused_cache,
                                    &rescan_needed,
                                )
                            {}
                            if shutdown_flag.load(Ordering::Acquire) {
                                let _ = reply.send(Err("daemon shutting down".to_string()));
                                finish_shutdown(
                                    conn,
                                    &ctrl_rx,
                                    &mut active_reconcile,
                                    &mut pending_reconciles,
                                );
                                return;
                            }
                            let mut queued_match = false;
                            if let Some(active) = active_reconcile.as_mut() {
                                if active.workspace_id == workspace_id {
                                    active.rescan_after_finish = true;
                                    queued_match = true;
                                }
                            }
                            if !queued_match {
                                for pending in pending_reconciles.iter_mut() {
                                    if pending.workspace_id == workspace_id {
                                        pending.rescan_after_finish = true;
                                        queued_match = true;
                                        break;
                                    }
                                }
                            }
                            if queued_match {
                                let _ = reply.send(Ok(0));
                            } else {
                                paused_cache.remove(&workspace_id);
                                let cw = read_cwignore(&workspace_root);
                                cwignore_cache.insert(workspace_id, cw.clone());
                                if is_workspace_paused(conn, workspace_id) {
                                    paused_cache.insert(workspace_id, true);
                                    let _ = reply.send(Ok(0));
                                } else {
                                    paused_cache.insert(workspace_id, false);
                                    let branch = current_branch(&workspace_root);
                                    let _ = update_workspace_branch(
                                        conn,
                                        workspace_id,
                                        branch.as_deref(),
                                    );
                                    match collect_reconcile_candidates(
                                        conn,
                                        workspace_id,
                                        &workspace_root,
                                    ) {
                                        Ok(candidates) if candidates.is_empty() => {
                                            if let Ok(mut g) = reconcile_clean.lock() {
                                                g.insert(workspace_id);
                                            }
                                            let _ = reply.send(Ok(0));
                                        }
                                        Ok(candidates) => {
                                            pending_reconciles.push_back(ActiveReconcile {
                                                workspace_id,
                                                workspace_root,
                                                now_ms,
                                                cwignore: cw,
                                                remaining: VecDeque::from(candidates),
                                                recorded_total: 0,
                                                rescan_after_finish: false,
                                                had_errors: false,
                                                reply: Some(reply),
                                            });
                                        }
                                        Err(e) => {
                                            let _ = reply.send(Err(e.to_string()));
                                        }
                                    }
                                }
                            }
                        }
                        CtrlCmd::RefreshCwignore {
                            workspace_id,
                            workspace_root,
                        } => {
                            let fresh = read_cwignore(&workspace_root);
                            cwignore_cache.insert(workspace_id, fresh.clone());
                            if let Some(active) = active_reconcile.as_mut() {
                                if active.workspace_id == workspace_id {
                                    active.cwignore = fresh.clone();
                                }
                            }
                            for pending in pending_reconciles.iter_mut() {
                                if pending.workspace_id == workspace_id {
                                    pending.cwignore = fresh.clone();
                                }
                            }
                        }
                        CtrlCmd::ShellCmdEnd {
                            cwd,
                            command,
                            source,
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
                            while !shutdown_flag.load(Ordering::Acquire)
                                && drain_and_process_file_batch(
                                    conn,
                                    cas,
                                    &file_rx,
                                    &shutdown_flag,
                                    &mut cwignore_cache,
                                    &mut paused_cache,
                                    &rescan_needed,
                                )
                            {}
                            let res = handle_shell_cmd_end(
                                conn,
                                &cwd,
                                &command,
                                source.as_deref(),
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
                        CtrlCmd::RunGc { now_ms, reply } => {
                            let res = run_gc(conn, cas, cfg, now_ms).map_err(|e| e.to_string());
                            let _ = reply.send(res);
                        }
                        CtrlCmd::ListWorkspaces { reply } => {
                            let res = list_workspaces(conn).map_err(|e| e.to_string());
                            let _ = reply.send(res);
                        }
                        CtrlCmd::FlushBarrier { reply } => {
                            while !shutdown_flag.load(Ordering::Acquire)
                                && drain_and_process_file_batch(
                                    conn,
                                    cas,
                                    &file_rx,
                                    &shutdown_flag,
                                    &mut cwignore_cache,
                                    &mut paused_cache,
                                    &rescan_needed,
                                )
                            {}
                            let _ = reply.send(());
                        }
                        CtrlCmd::Shutdown { reply } => {
                            finish_shutdown(
                                conn,
                                &ctrl_rx,
                                &mut active_reconcile,
                                &mut pending_reconciles,
                            );
                            let _ = reply.send(());
                            return;
                        }
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    ctrl_disconnected = true;
                    break;
                }
            }
        }

        if shutdown_flag.load(Ordering::Acquire) {
            finish_shutdown(
                conn,
                &ctrl_rx,
                &mut active_reconcile,
                &mut pending_reconciles,
            );
            break;
        }

        // 2. Process 1 batch of live file events (ahead of slow offline reconcile slices).
        if drain_and_process_file_batch(
            conn,
            cas,
            &file_rx,
            &shutdown_flag,
            &mut cwignore_cache,
            &mut paused_cache,
            &rescan_needed,
        ) {
            did_work = true;
        } else {
            // 3. Process ONE 64-file slice of active offline reconcile, then yield back to ctrl/shutdown.
            if active_reconcile.is_none() {
                active_reconcile = pending_reconciles.pop_front();
            }
            if let Some(mut rec) = active_reconcile.take() {
                did_work = true;
                if is_workspace_paused(conn, rec.workspace_id) {
                    paused_cache.insert(rec.workspace_id, true);
                    if let Some(reply) = rec.reply.take() {
                        let _ = reply.send(Ok(rec.recorded_total));
                    }
                } else {
                    let slice_now_ms = current_epoch_ms().max(rec.now_ms);
                    let mut slice = Vec::with_capacity(RECONCILE_SLICE_MAX);
                    while slice.len() < RECONCILE_SLICE_MAX {
                        match rec.remaining.pop_front() {
                            Some(rel) => slice.push(BatchFileItem {
                                rel_path: rel,
                                now_ms: slice_now_ms,
                            }),
                            None => break,
                        }
                    }
                    if !slice.is_empty() {
                        match capture_file_revisions_batch_with_kind(
                            conn,
                            cas,
                            rec.workspace_id,
                            &rec.workspace_root,
                            "daemon",
                            Some("offline_change"),
                            &slice,
                            &rec.cwignore,
                        ) {
                            Ok(rep) => {
                                rec.recorded_total += rep.recorded.len();
                                if rep.had_errors {
                                    rec.had_errors = true;
                                    record_rescan(
                                        &rescan_needed,
                                        rec.workspace_id,
                                        RescanReason::ErrorRetry,
                                    );
                                }
                            }
                            Err(e) => {
                                warn!(
                                    ws = rec.workspace_id,
                                    err = %e,
                                    "reconcile slice failed; scheduling rescan"
                                );
                                rec.had_errors = true;
                                record_rescan(
                                    &rescan_needed,
                                    rec.workspace_id,
                                    RescanReason::ErrorRetry,
                                );
                            }
                        }
                    }
                    if shutdown_flag.load(Ordering::Acquire) {
                        if let Some(reply) = rec.reply.take() {
                            let _ = reply.send(Ok(rec.recorded_total));
                        }
                    } else if rec.remaining.is_empty() {
                        if let Some(reply) = rec.reply.take() {
                            let _ = reply.send(Ok(rec.recorded_total));
                        }
                        if rec.rescan_after_finish {
                            record_rescan(
                                &rescan_needed,
                                rec.workspace_id,
                                RescanReason::CatchUp,
                            );
                        } else if !rec.had_errors {
                            if let Ok(mut g) = reconcile_clean.lock() {
                                g.insert(rec.workspace_id);
                            }
                        }
                    } else {
                        active_reconcile = Some(rec);
                    }
                }
            }
        }

        if ctrl_disconnected && !did_work {
            break;
        }

        if !did_work {
            let guard = wake.0.lock().unwrap_or_else(|e| e.into_inner());
            let _ = wake.1.wait_timeout(guard, Duration::from_millis(100));
        }
    }
}

fn drain_and_process_file_batch(
    conn: &mut Connection,
    cas: &CasStore,
    file_rx: &Receiver<FileEvent>,
    shutdown_flag: &AtomicBool,
    cwignore_cache: &mut HashMap<i64, Vec<String>>,
    paused_cache: &mut HashMap<i64, bool>,
    rescan_needed: &Arc<Mutex<HashMap<i64, RescanReason>>>,
) -> bool {
    let mut file_events: Vec<(i64, PathBuf, String, i64)> = Vec::new();
    let mut branch_updates: HashMap<i64, PathBuf> = HashMap::new();
    let mut count = 0usize;

    while count < FILE_BATCH_MAX && !shutdown_flag.load(Ordering::Acquire) {
        match file_rx.try_recv() {
            Ok(FileEvent::FileChanged {
                workspace_id,
                workspace_root,
                rel_path,
                now_ms,
            }) => {
                file_events.push((workspace_id, workspace_root, rel_path, now_ms));
                count += 1;
            }
            Ok(FileEvent::BranchChanged {
                workspace_id,
                workspace_root,
            }) => {
                branch_updates.insert(workspace_id, workspace_root);
                count += 1;
            }
            Err(_) => break,
        }
    }

    if count == 0 {
        return false;
    }

    for (ws_id, ws_root) in branch_updates {
        let branch = current_branch(&ws_root);
        if let Err(e) = update_workspace_branch(conn, ws_id, branch.as_deref()) {
            warn!(ws = ws_id, err = %e, "branch update failed");
        }
    }

    if !file_events.is_empty() && !shutdown_flag.load(Ordering::Acquire) {
        process_file_batch(
            conn,
            cas,
            file_events,
            cwignore_cache,
            paused_cache,
            rescan_needed,
        );
    }
    true
}

fn process_file_batch(
    conn: &mut Connection,
    cas: &CasStore,
    batch: Vec<(i64, PathBuf, String, i64)>,
    cwignore_cache: &mut HashMap<i64, Vec<String>>,
    paused_cache: &mut HashMap<i64, bool>,
    rescan_needed: &Arc<Mutex<HashMap<i64, RescanReason>>>,
) {
    // Group unique latest file events per workspace preserving (now_ms, original_index) order.
    struct WorkspaceFileGroup {
        ws_root: PathBuf,
        paths: HashMap<String, (i64, usize)>,
    }
    let mut grouped: HashMap<i64, WorkspaceFileGroup> = HashMap::new();
    let mut order_vec: Vec<i64> = Vec::new();
    for (idx, (ws_id, ws_root, rel_path, now_ms)) in batch.into_iter().enumerate() {
        if rel_path.eq_ignore_ascii_case(".cwignore") {
            cwignore_cache.insert(ws_id, read_cwignore(&ws_root));
        }
        let entry = grouped.entry(ws_id).or_insert_with(|| {
            order_vec.push(ws_id);
            WorkspaceFileGroup {
                ws_root,
                paths: HashMap::new(),
            }
        });
        entry
            .paths
            .entry(rel_path)
            .and_modify(|prev| {
                if now_ms >= prev.0 {
                    *prev = (now_ms, idx);
                }
            })
            .or_insert((now_ms, idx));
    }

    // Refresh paused cache once per batch run for accuracy after `cw pause/resume`.
    paused_cache.clear();

    for ws_id in order_vec {
        let Some(group) = grouped.remove(&ws_id) else {
            continue;
        };
        let ws_root = group.ws_root;
        let paths_map = group.paths;
        let paused = *paused_cache
            .entry(ws_id)
            .or_insert_with(|| is_workspace_paused(conn, ws_id));
        if paused {
            continue;
        }
        let cwignore = cwignore_cache
            .entry(ws_id)
            .or_insert_with(|| read_cwignore(&ws_root));
        let mut sorted: Vec<(String, i64, usize)> = paths_map
            .into_iter()
            .map(|(rel_path, (now_ms, idx))| (rel_path, now_ms, idx))
            .collect();
        sorted.sort_by_key(|(_, ts, idx)| (*ts, *idx));
        let items: Vec<BatchFileItem> = sorted
            .into_iter()
            .map(|(rel_path, now_ms, _)| BatchFileItem { rel_path, now_ms })
            .collect();

        match capture_file_revisions_batch_with_kind(
            conn,
            cas,
            ws_id,
            &ws_root,
            "daemon",
            None,
            &items,
            cwignore,
        ) {
            Ok(rep) => {
                if rep.had_errors {
                    record_rescan(rescan_needed, ws_id, RescanReason::ErrorRetry);
                }
                for (rel_path, rev) in rep.recorded {
                    debug!(
                        ws = ws_id,
                        rel = %rel_path,
                        seq = rev.seq,
                        "daemon captured batched file revision"
                    );
                }
            }
            Err(e) => {
                warn!(ws = ws_id, err = %e, "daemon batch file capture failed; scheduling rescan");
                record_rescan(rescan_needed, ws_id, RescanReason::ErrorRetry);
            }
        }
    }
}

fn is_workspace_paused(conn: &Connection, workspace_id: i64) -> bool {
    conn.query_row(
        "SELECT paused FROM workspaces WHERE id = ?1",
        params![workspace_id],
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
    source: Option<&str>,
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

    let src = source.map(str::trim).filter(|s| !s.is_empty()).unwrap_or("powershell");
    let ws_root = PathBuf::from(&ws.root_path);
    let branch = current_branch(&ws_root);
    let ts_end = ended_at.unwrap_or(now_ms);
    let dur = duration_ms.unwrap_or(0).max(0);
    let ts_start = started_at.unwrap_or_else(|| ts_end.saturating_sub(dur));

    // Server-side duplicate suppression (safety net for wrapped commands + prompt hook).
    let cmd_redacted = SecretRedactor::global().redact(command).text;
    let dup: Option<(String, Option<i64>, Option<String>)> = conn
        .query_row(
            "SELECT command_redacted, ended_at, output_excerpt
             FROM command_runs
             WHERE workspace_id = ?1
               AND source = ?2
               AND COALESCE(shell_session_id, '') = COALESCE(?3, '')
             ORDER BY id DESC LIMIT 1",
            params![ws.id, src, shell_session_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .map_err(|e| e.to_string())?;
    if let Some((prev_cmd, prev_end, prev_excerpt)) = dup {
        let within_window = prev_end
            .map(|pe| (ts_end - pe).abs() <= 2000)
            .unwrap_or(false);
        let incoming_has_output = !output.unwrap_or("").trim().is_empty();
        let prev_has_output = prev_excerpt.is_some_and(|s| !s.trim().is_empty());
        // Only suppress when one event has output (wrapper) and the companion prompt-hook event
        // is empty (never suppress two consecutive quick empty-output commands).
        if within_window && prev_cmd == cmd_redacted && (prev_has_output != incoming_has_output) {
            return Ok(false);
        }
    }

    let session_id = upsert_session(
        conn,
        ws.id,
        Some(src),
        shell_session_id,
        branch.as_deref(),
        ts_end,
    )
    .map_err(|e| e.to_string())?;

    let effective_exit = exit_code.or_else(|| ok.map(|passed| if passed { 0 } else { 1 }));
    let run = NewCommandRun {
        workspace_id: ws.id,
        session_id: Some(session_id),
        source: src,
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
