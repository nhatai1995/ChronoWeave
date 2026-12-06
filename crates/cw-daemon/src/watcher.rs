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
const ACTIVE_CMD_TTL_SECS: u64 = 30 * 60;

/// Computes exponential backoff delay (`3s, 6s, 12s, 24s, 48s`) for error-driven rescans,
/// returning `None` once `ERROR_RESCAN_MAX_RETRIES` is exhausted (`F4`).
pub fn next_error_backoff_delay_ms(attempt_index: u32) -> Option<u64> {
    if attempt_index >= ERROR_RESCAN_MAX_RETRIES {
        return None;
    }
    Some((ERROR_RESCAN_BASE_MS.saturating_mul(1u64 << attempt_index.min(4))).min(ERROR_RESCAN_MAX_MS))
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
    pending_rescan: bool,
    error_retry_count: u32,
    error_backoff_logged: bool,
    next_rescan_at: Option<Instant>,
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
                    pending_rescan: true,
                    error_retry_count: 0,
                    error_backoff_logged: false,
                    next_rescan_at: None,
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
                ws.error_retry_count = 0;
                ws.error_backoff_logged = false;
            }
        }

        for (ws_id, reason) in writer.take_rescan_requests() {
            if let Some(ws) = self.workspaces.get_mut(&ws_id) {
                match reason {
                    RescanReason::CatchUp => {
                        ws.pending_rescan = true;
                        ws.error_retry_count = 0;
                        ws.error_backoff_logged = false;
                        ws.next_rescan_at = None;
                    }
                    RescanReason::ErrorRetry => {
                        if let Some(delay_ms) = next_error_backoff_delay_ms(ws.error_retry_count) {
                            ws.error_retry_count += 1;
                            ws.pending_rescan = true;
                            let target = now + Duration::from_millis(delay_ms);
                            ws.next_rescan_at =
                                Some(ws.next_rescan_at.map_or(target, |prev| prev.max(target)));
                            if !ws.error_backoff_logged {
                                warn!(
                                    ws = ws.id,
                                    retry = ws.error_retry_count,
                                    delay_ms,
                                    "file capture error; backing off automatic rescan"
                                );
                                ws.error_backoff_logged = true;
                            } else {
                                debug!(
                                    ws = ws.id,
                                    retry = ws.error_retry_count,
                                    delay_ms,
                                    "scheduling backed-off error rescan"
                                );
                            }
                        } else if !ws.error_backoff_logged {
                            warn!(
                                ws = ws.id,
                                max_retries = ERROR_RESCAN_MAX_RETRIES,
                                "paused automatic error rescans after repeated file lock/permission errors"
                            );
                            ws.error_backoff_logged = true;
                        }
                    }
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
                    ws.pending_rescan = true;
                    ws.next_rescan_at = None;
                    ws.error_retry_count = 0;
                    ws.error_backoff_logged = false;
                }
            }

            if ws.branch_dirty {
                ws.branch_dirty = false;
                writer.send_branch_changed(ws.id, ws.root.clone());
            }

            if ws.pending_rescan {
                let cmd_active = self
                    .active_commands
                    .values()
                    .any(|(cwd, _)| path_starts_with_norm(cwd, &ws.norm_root));
                let ready_time = ws.next_rescan_at.map(|t| now >= t).unwrap_or_else(|| {
                    ws.last_reconcile_at
                        .map(|prev| {
                            now.saturating_duration_since(prev)
                                >= Duration::from_millis(RESCAN_COOLDOWN_MS)
                        })
                        .unwrap_or(true)
                });

                if !cmd_active && ready_time {
                    ws.pending_rescan = false;
                    ws.next_rescan_at = None;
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
                    ws.pending_rescan = true;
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
                    ws.pending_rescan = true;
                    ws.next_rescan_at = None;
                    ws.error_retry_count = 0;
                    ws.error_backoff_logged = false;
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
            ws.pending_rescan = true;
            ws.next_rescan_at = None;
            ws.error_retry_count = 0;
            ws.error_backoff_logged = false;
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

            ws.error_retry_count = 0;
            ws.error_backoff_logged = false;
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
