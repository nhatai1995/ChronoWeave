use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use cw_core::cas::{is_ignored_dir_path, is_sensitive_path};
use cw_core::git::{
    is_cwignored, is_gitignored, normalize_path, read_cwignore, read_gitignore_rules,
    resolve_git_dir,
};
use cw_core::graph::WorkspaceInfo;
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use tracing::{debug, info, warn};

use crate::debounce::PathDebouncer;
use crate::writer::{RescanReason, WriterHandle};

const DEBOUNCE_MS: u64 = 250;
const RESCAN_COOLDOWN_MS: u64 = 1500;
const ERROR_RESCAN_BASE_MS: u64 = 3000;
const ERROR_RESCAN_MAX_MS: u64 = 60_000;
const ERROR_RESCAN_MAX_RETRIES: u32 = 5;
const ERROR_RESCAN_SLOW_POLL_MS: u64 = 5 * 60 * 1000;
const ACTIVE_CMD_TTL_SECS: u64 = 30 * 60;

/// One backoff schedule step for `ErrorBackoffState` (`A1`): either exponential retry
/// (`3s..48s`) or the bounded 5-minute slow-poll recovery fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ErrorBackoffStep {
    pub delay_ms: u64,
    pub slow_poll: bool,
}

/// Action emitted by `ErrorBackoffState::on_error_retry` so warn logging happens at most once
/// per backoff episode and once when entering slow-poll recovery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorBackoffLog {
    None,
    EnteredBackoff { retry: u32, delay_ms: u64 },
    EnteredSlowPoll { delay_ms: u64 },
    DebugRetry { retry: u32, delay_ms: u64 },
}

/// Computes the next error-rescan step (`3s, 6s, 12s, 24s, 48s`, then steady `5m` slow-poll).
pub fn next_error_backoff_step(attempt_index: u32) -> ErrorBackoffStep {
    if attempt_index >= ERROR_RESCAN_MAX_RETRIES {
        ErrorBackoffStep {
            delay_ms: ERROR_RESCAN_SLOW_POLL_MS,
            slow_poll: true,
        }
    } else {
        ErrorBackoffStep {
            delay_ms: (ERROR_RESCAN_BASE_MS.saturating_mul(1u64 << attempt_index.min(4)))
                .min(ERROR_RESCAN_MAX_MS),
            slow_poll: false,
        }
    }
}

/// Legacy helper preserving exponential backoff schedule visibility (`Some` during fast phase).
pub fn next_error_backoff_delay_ms(attempt_index: u32) -> Option<u64> {
    let step = next_error_backoff_step(attempt_index);
    if step.slow_poll {
        None
    } else {
        Some(step.delay_ms)
    }
}

/// Per-workspace rescan & error-backoff state machine (`A1`).
#[derive(Debug, Default)]
pub struct ErrorBackoffState {
    pub retry_count: u32,
    pub backoff_logged: bool,
    pub slow_poll_logged: bool,
    pub pending_rescan: bool,
    pub next_rescan_at: Option<Instant>,
}

impl ErrorBackoffState {
    pub fn on_error_retry(&mut self, now: Instant) -> ErrorBackoffLog {
        // Keep the existing scheduled retry timer untouched if one is already pending.
        if self.pending_rescan && self.next_rescan_at.is_some() {
            return ErrorBackoffLog::None;
        }
        let step = next_error_backoff_step(self.retry_count);
        self.retry_count = self.retry_count.saturating_add(1);
        self.pending_rescan = true;
        self.next_rescan_at = Some(now + Duration::from_millis(step.delay_ms));
        if step.slow_poll {
            if !self.slow_poll_logged {
                self.slow_poll_logged = true;
                ErrorBackoffLog::EnteredSlowPoll {
                    delay_ms: step.delay_ms,
                }
            } else {
                ErrorBackoffLog::DebugRetry {
                    retry: self.retry_count,
                    delay_ms: step.delay_ms,
                }
            }
        } else if !self.backoff_logged {
            self.backoff_logged = true;
            ErrorBackoffLog::EnteredBackoff {
                retry: self.retry_count,
                delay_ms: step.delay_ms,
            }
        } else {
            ErrorBackoffLog::DebugRetry {
                retry: self.retry_count,
                delay_ms: step.delay_ms,
            }
        }
    }

    pub fn on_catch_up(&mut self) {
        self.pending_rescan = true;
        if self.retry_count == 0 {
            self.next_rescan_at = None;
        }
    }

    pub fn on_clean_reconcile(&mut self) {
        self.retry_count = 0;
        self.backoff_logged = false;
        self.slow_poll_logged = false;
    }

    pub fn is_rescan_due(&self, now: Instant, last_reconcile_at: Option<Instant>) -> bool {
        if !self.pending_rescan {
            return false;
        }
        if let Some(t) = self.next_rescan_at {
            now >= t
        } else {
            last_reconcile_at
                .map(|prev| {
                    now.saturating_duration_since(prev) >= Duration::from_millis(RESCAN_COOLDOWN_MS)
                })
                .unwrap_or(true)
        }
    }

    pub fn mark_dispatched(&mut self) {
        self.pending_rescan = false;
        self.next_rescan_at = None;
    }
}

#[derive(Debug)]
struct RawNotifyMsg {
    workspace_id: i64,
    result: notify::Result<Event>,
}

struct WatchedWorkspace {
    id: i64,
    root: PathBuf,
    norm_root: String,
    git_dir: Option<PathBuf>,
    _watcher: RecommendedWatcher,
    debouncer: PathDebouncer,
    cwignore: Vec<String>,
    gitignore: Vec<String>,
    rescan: ErrorBackoffState,
    branch_dirty: bool,
    last_reconcile_at: Option<Instant>,
}

pub struct WatcherManager {
    workspaces: HashMap<i64, WatchedWorkspace>,
    raw_tx: Sender<RawNotifyMsg>,
    raw_rx: Receiver<RawNotifyMsg>,
    active_commands: HashMap<String, (String, Instant)>,
}

impl Default for WatcherManager {
    fn default() -> Self {
        Self::new()
    }
}

impl WatcherManager {
    pub fn new() -> Self {
        let (raw_tx, raw_rx) = mpsc::channel();
        Self {
            workspaces: HashMap::new(),
            raw_tx,
            raw_rx,
            active_commands: HashMap::new(),
        }
    }

    pub fn watched_count(&self) -> usize {
        self.workspaces.len()
    }

    pub fn workspace_id_for_path(&self, raw: &Path) -> Option<(i64, PathBuf)> {
        let norm_target = normalize_path(raw).unwrap_or_else(|_| {
            let s = dunce::simplified(raw).to_string_lossy();
            if cfg!(windows) {
                s.to_lowercase()
            } else {
                s.into_owned()
            }
        });

        let mut best: Option<(usize, i64, PathBuf)> = None;
        for ws in self.workspaces.values() {
            if path_starts_with_norm(&norm_target, &ws.norm_root) {
                let score = ws.norm_root.len();
                if best.as_ref().is_none_or(|(b, _, _)| score > *b) {
                    best = Some((score, ws.id, ws.root.clone()));
                }
            }
        }
        best.map(|(_, id, root)| (id, root))
    }

    pub fn mark_cmd_start(&mut self, cwd: &str, shell_session_id: Option<&str>) {
        let key = shell_session_id.unwrap_or(cwd).to_string();
        let norm_cwd = normalize_for_match(Path::new(cwd));
        self.active_commands.insert(key, (norm_cwd, Instant::now()));
    }

    pub fn mark_cmd_end(&mut self, shell_session_id: Option<&str>, cwd: &str) {
        if let Some(sid) = shell_session_id {
            self.active_commands.remove(sid);
        }
        self.active_commands.remove(cwd);
    }

    /// Reconciles active watchers with the registered non-paused workspaces from SQLite.
    /// Newly attached workspaces trigger one initial `offline_change` reconciliation.
    pub fn sync_workspaces(&mut self, registered: &[WorkspaceInfo], writer: &WriterHandle) {
        let mut active_ids = HashMap::new();
        for ws in registered {
            if !ws.paused {
                active_ids.insert(ws.id, ws);
            }
        }

        // Remove watchers for deleted or paused workspaces.
        self.workspaces.retain(|id, _| active_ids.contains_key(id));

        for ws in active_ids.values() {
            if self.workspaces.contains_key(&ws.id) {
                continue;
            }
            let root = PathBuf::from(&ws.root_path);
            if !root.is_dir() {
                continue;
            }
            let canon_root = dunce::canonicalize(&root).unwrap_or_else(|_| root.clone());
            let ws_id = ws.id;
            let tx = self.raw_tx.clone();
            let mut watcher = match notify::recommended_watcher(move |res| {
                let _ = tx.send(RawNotifyMsg {
                    workspace_id: ws_id,
                    result: res,
                });
            }) {
                Ok(w) => w,
                Err(e) => {
                    warn!(ws = ws_id, root = %canon_root.display(), err = %e, "failed creating watcher");
                    continue;
                }
            };

            if let Err(e) = watcher.watch(&canon_root, RecursiveMode::Recursive) {
                warn!(ws = ws_id, root = %canon_root.display(), err = %e, "failed watching root");
                continue;
            }

            info!(ws = ws_id, root = %canon_root.display(), "attached recursive workspace watcher");
            let git_dir = resolve_git_dir(&canon_root);
            let cwignore = read_cwignore(&canon_root);
            let gitignore = read_gitignore_rules(&canon_root);

            self.workspaces.insert(
                ws_id,
                WatchedWorkspace {
                    id: ws_id,
                    root: canon_root.clone(),
                    norm_root: ws.root_path.clone(),
                    git_dir,
                    _watcher: watcher,
                    debouncer: PathDebouncer::new(Duration::from_millis(DEBOUNCE_MS)),
                    cwignore,
                    gitignore,
                    rescan: ErrorBackoffState {
                        pending_rescan: true,
                        ..ErrorBackoffState::default()
                    },
                    branch_dirty: false,
                    last_reconcile_at: None,
                },
            );

            // Immediately queue initial offline-change reconciliation via writer?
            // Setting `pending_rescan: true` with `last_reconcile_at: None` will run on the very next tick!
            let _ = writer;
        }
    }

    /// Drains all queued notify events, flushes expired debounced paths, and triggers
    /// throttled `Rescan` reconciliation when safe (no active running command).
    pub fn tick(&mut self, writer: &WriterHandle) {
        self.drain_raw_events(writer);

        let now = Instant::now();
        for ws_id in writer.take_clean_reconciles() {
            if let Some(ws) = self.workspaces.get_mut(&ws_id) {
                ws.rescan.on_clean_reconcile();
            }
        }

        for (ws_id, reason) in writer.take_rescan_requests() {
            if let Some(ws) = self.workspaces.get_mut(&ws_id) {
                match reason {
                    RescanReason::CatchUp => {
                        ws.rescan.on_catch_up();
                    }
                    RescanReason::ErrorRetry => match ws.rescan.on_error_retry(now) {
                        ErrorBackoffLog::None => {}
                        ErrorBackoffLog::EnteredBackoff { retry, delay_ms } => {
                            warn!(
                                ws = ws.id,
                                retry,
                                delay_ms,
                                "file capture error; backing off automatic rescan"
                            );
                        }
                        ErrorBackoffLog::EnteredSlowPoll { delay_ms } => {
                            warn!(
                                ws = ws.id,
                                max_retries = ERROR_RESCAN_MAX_RETRIES,
                                slow_poll_ms = delay_ms,
                                "switched automatic error rescans to slow-poll mode after repeated lock/permission failures"
                            );
                        }
                        ErrorBackoffLog::DebugRetry { retry, delay_ms } => {
                            debug!(
                                ws = ws.id,
                                retry,
                                delay_ms,
                                "scheduling backed-off error rescan"
                            );
                        }
                    },
                }
            }
        }

        let now_ms = current_epoch_ms();
        self.active_commands
            .retain(|_, (_, started)| now.saturating_duration_since(*started).as_secs() < ACTIVE_CMD_TTL_SECS);

        for ws in self.workspaces.values_mut() {
            for rel in ws.debouncer.drain_ready(now) {
                if !writer.send_file_changed(
                    ws.id,
                    ws.root.clone(),
                    rel.to_string_lossy().replace('\\', "/"),
                    now_ms,
                ) {
                    ws.rescan.on_catch_up();
                }
            }

            if ws.branch_dirty {
                ws.branch_dirty = false;
                writer.send_branch_changed(ws.id, ws.root.clone());
            }

            let cmd_active = ws.rescan.pending_rescan
                && self
                    .active_commands
                    .values()
                    .any(|(cwd, _)| path_starts_with_norm(cwd, &ws.norm_root));
            if !cmd_active && ws.rescan.is_rescan_due(now, ws.last_reconcile_at) {
                ws.rescan.mark_dispatched();
                ws.last_reconcile_at = Some(now);
                let w = writer.clone();
                let ws_id = ws.id;
                let ws_root = ws.root.clone();
                tokio::spawn(async move {
                    if let Err(e) = w.reconcile_workspace(ws_id, ws_root, now_ms).await {
                        debug!(ws = ws_id, err = %e, "rescan reconciliation error");
                    }
                });
            }
        }
    }

    /// Synchronously drains all buffered notify events and flushes matching workspace debouncers
    /// directly into the writer queue.
    pub fn force_flush(&mut self, target_workspace: Option<&str>, writer: &WriterHandle) {
        self.drain_raw_events(writer);
        let now_ms = current_epoch_ms();
        let target_norm = target_workspace.map(|p| normalize_for_match(Path::new(p)));

        for ws in self.workspaces.values_mut() {
            if let Some(ref t) = target_norm {
                if !path_starts_with_norm(t, &ws.norm_root) && !path_starts_with_norm(&ws.norm_root, t) {
                    continue;
                }
            }
            for rel in ws.debouncer.flush() {
                if !writer.send_file_changed(
                    ws.id,
                    ws.root.clone(),
                    rel.to_string_lossy().replace('\\', "/"),
                    now_ms,
                ) {
                    ws.rescan.on_catch_up();
                }
            }
            if ws.branch_dirty {
                ws.branch_dirty = false;
                writer.send_branch_changed(ws.id, ws.root.clone());
            }
        }
    }

    fn drain_raw_events(&mut self, writer: &WriterHandle) {
        let now = Instant::now();
        while let Ok(msg) = self.raw_rx.try_recv() {
            let Some(ws) = self.workspaces.get_mut(&msg.workspace_id) else {
                continue;
            };
            match msg.result {
                Ok(event) => Self::process_event(ws, &event, now, writer),
                Err(e) => {
                    warn!(ws = msg.workspace_id, err = %e, "notify watcher error; scheduling rescan");
                    ws.rescan.on_catch_up();
                }
            }
        }
    }

    fn process_event(
        ws: &mut WatchedWorkspace,
        event: &Event,
        now: Instant,
        writer: &WriterHandle,
    ) {
        if event.need_rescan() {
            ws.rescan.on_catch_up();
        }

        for path in &event.paths {
            if let Some(ref git_dir) = ws.git_dir {
                if let Some(git_rel) = strip_prefix_norm(git_dir, path) {
                    let g_low = git_rel.to_ascii_lowercase();
                    if g_low == "head"
                        || g_low == "orig_head"
                        || g_low.starts_with("rebase-merge")
                        || g_low.starts_with("rebase-apply")
                    {
                        ws.branch_dirty = true;
                    }
                    continue;
                }
            }

            let Some(rel_path) = strip_prefix_norm(&ws.root, path) else {
                continue;
            };
            if rel_path.is_empty() {
                continue;
            }

            if rel_path.eq_ignore_ascii_case(".cwignore") {
                ws.cwignore = read_cwignore(&ws.root);
                writer.invalidate_cwignore(ws.id, ws.root.clone());
                continue;
            }
            if rel_path.eq_ignore_ascii_case(".gitignore") {
                ws.gitignore = read_gitignore_rules(&ws.root);
            }

            if is_ignored_dir_path(&rel_path)
                || is_sensitive_path(&rel_path)
                || is_cwignored(&rel_path, &ws.cwignore)
                || is_gitignored(&rel_path, &ws.gitignore)
            {
                continue;
            }

            if path.is_dir() {
                continue;
            }

            // A1: Live notify events must NEVER reset `ws.rescan` error backoff; only clean reconciles reset.
            ws.debouncer.push(PathBuf::from(rel_path), now);
        }
    }
}

fn current_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn normalize_for_match(path: &Path) -> String {
    normalize_path(path).unwrap_or_else(|_| {
        let s = dunce::simplified(path).to_string_lossy();
        if cfg!(windows) {
            s.to_lowercase()
        } else {
            s.into_owned()
        }
    })
}

fn path_starts_with_norm(path: &str, prefix: &str) -> bool {
    if path == prefix {
        return true;
    }
    if let Some(rest) = path.strip_prefix(prefix) {
        rest.starts_with('\\') || rest.starts_with('/')
    } else {
        false
    }
}

fn strip_prefix_norm(root: &Path, target: &Path) -> Option<String> {
    let clean_target = dunce::simplified(target);
    let clean_root = dunce::simplified(root);
    let r_comps = clean_root.components();
    let mut t_comps = clean_target.components();

    for rc in r_comps {
        let tc = t_comps.next()?;
        if !components_equal(rc, tc) {
            return None;
        }
    }

    let parts: Vec<String> = t_comps
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    Some(parts.join("/"))
}

fn components_equal(a: Component<'_>, b: Component<'_>) -> bool {
    #[cfg(windows)]
    {
        a.as_os_str().to_string_lossy().to_lowercase()
            == b.as_os_str().to_string_lossy().to_lowercase()
    }
    #[cfg(not(windows))]
    {
        a.as_os_str() == b.as_os_str()
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::{Duration, Instant};

    use cw_core::config::CwConfig;
    use cw_core::git::normalize_path;
    use cw_core::graph::WorkspaceInfo;
    use notify::event::{DataChange, EventKind, ModifyKind};
    use notify::Event;
    use tempfile::TempDir;

    use super::{RawNotifyMsg, WatcherManager};
    use crate::writer::WriterHandle;

    #[test]
    fn process_event_does_not_reset_error_backoff_and_catch_up_preserves_slow_poll() {
        let data = TempDir::new().unwrap();
        let repo = TempDir::new().unwrap();
        fs::create_dir_all(repo.path().join("src")).unwrap();
        let live_file = repo.path().join("src/live.rs");
        fs::write(&live_file, "pub fn a() {}\n").unwrap();

        let writer = WriterHandle::spawn(data.path().to_path_buf(), CwConfig::default()).unwrap();
        let mut mgr = WatcherManager::new();
        let norm_root = normalize_path(repo.path()).unwrap();
        mgr.sync_workspaces(
            &[WorkspaceInfo {
                id: 1,
                root_path: norm_root,
                current_branch: None,
                paused: false,
                created_at: 0,
            }],
            &writer,
        );

        let t0 = Instant::now();
        {
            let ws = mgr.workspaces.get_mut(&1).expect("workspace attached");
            ws.rescan.mark_dispatched();
            let _ = ws.rescan.on_error_retry(t0);
            assert_eq!(ws.rescan.retry_count, 1);
            let scheduled = ws.rescan.next_rescan_at.expect("retry timer set");

            // Feed real notify file-modify event through process_event: must NOT reset retry_count or timer.
            let ev = Event::new(EventKind::Modify(ModifyKind::Data(DataChange::Content)))
                .add_path(live_file.clone());
            WatcherManager::process_event(ws, &ev, t0 + Duration::from_millis(500), &writer);
            assert_eq!(ws.rescan.retry_count, 1);
            assert_eq!(ws.rescan.next_rescan_at, Some(scheduled));
        }

        // Feed notify error through drain_raw_events -> on_catch_up(): must keep active backoff timer.
        let scheduled_before = mgr.workspaces.get(&1).unwrap().rescan.next_rescan_at;
        mgr.raw_tx
            .send(RawNotifyMsg {
                workspace_id: 1,
                result: Err(notify::Error::generic("overflow")),
            })
            .unwrap();
        mgr.drain_raw_events(&writer);

        let ws_after = mgr.workspaces.get(&1).unwrap();
        assert!(ws_after.rescan.pending_rescan);
        assert_eq!(ws_after.rescan.retry_count, 1);
        assert_eq!(ws_after.rescan.next_rescan_at, scheduled_before);

        drop(mgr);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(writer.shutdown());
    }
}
