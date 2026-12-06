pub mod debounce;
pub mod pipe;
#[cfg(windows)]
pub mod security;
#[cfg(not(windows))]
#[path = "security_unix.rs"]
pub mod security;
pub mod watcher;
pub mod writer;

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use cw_core::config::CwConfig;
use tokio::sync::watch;
use tracing::{info, warn};

use crate::pipe::{bind_pipe_listener, endpoint_for_data_dir, serve_pipe, PipeContext};
use crate::watcher::WatcherManager;
use crate::writer::WriterHandle;

const LOG_QUOTA_BYTES: u64 = 20 * 1024 * 1024;
const WORKSPACE_SYNC_SECS: u64 = 10;
const GC_INTERVAL_SECS: u64 = 30 * 60;

/// Runs `chronoweave-daemon` until `shutdown_rx` turns `true` or Ctrl+C arrives.
pub async fn run_daemon_with_shutdown(
    data_dir: PathBuf,
    cfg: CwConfig,
    shutdown_tx: watch::Sender<bool>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> io::Result<()> {
    let pipe_path = endpoint_for_data_dir(&data_dir);
    // R1 + F5: Acquire singleton lock FIRST and keep it alive until SQLite WAL shutdown finishes.
    let _singleton_lock = crate::security::acquire_singleton_lock(&data_dir, &pipe_path)?;
    // Bind singleton IPC endpoint BEFORE opening SQLite WAL or starting watchers.
    let bound_pipe = bind_pipe_listener(&pipe_path)?;

    let logs_dir = data_dir.join("logs");
    let _ = fs::create_dir_all(&logs_dir);
    prune_logs_over_quota(&logs_dir, LOG_QUOTA_BYTES);

    let writer = WriterHandle::spawn(data_dir.clone(), cfg.clone())
        .map_err(|e| io::Error::other(format!("writer startup failed: {e}")))?;
    let watcher = Arc::new(Mutex::new(WatcherManager::new()));

    if let Ok(initial_ws) = writer.list_workspaces().await {
        if let Ok(mut w) = watcher.lock() {
            w.sync_workspaces(&initial_ws, &writer);
        }
    }

    let ctx = PipeContext {
        pipe_path: pipe_path.clone(),
        started_at: Instant::now(),
        watcher: Arc::clone(&watcher),
        writer: writer.clone(),
        shutdown_tx: shutdown_tx.clone(),
    };

    let mut pipe_handle = tokio::spawn({
        let rx = shutdown_rx.clone();
        async move { serve_pipe(bound_pipe, ctx, rx).await }
    });

    let mut fast_tick = tokio::time::interval(Duration::from_millis(100));
    fast_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut sync_tick = tokio::time::interval(Duration::from_secs(WORKSPACE_SYNC_SECS));
    sync_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut gc_tick = tokio::time::interval(Duration::from_secs(GC_INTERVAL_SECS));
    gc_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Consume immediate first ticks so initial sync/GC wait cleanly.
    sync_tick.tick().await;
    gc_tick.tick().await;

    let mut pipe_err: Option<io::Error> = None;
    let mut pipe_finished = false;

    loop {
        tokio::select! {
            biased;
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
            pipe_res = &mut pipe_handle => {
                pipe_finished = true;
                match pipe_res {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => {
                        pipe_err = Some(e);
                    }
                    Err(e) => {
                        pipe_err = Some(io::Error::other(format!("pipe task panicked: {e}")));
                    }
                }
                let _ = shutdown_tx.send(true);
                break;
            }
            _ = fast_tick.tick() => {
                if let Ok(mut w) = watcher.lock() {
                    w.tick(&writer);
                }
            }
            _ = sync_tick.tick() => {
                if let Ok(ws_list) = writer.list_workspaces().await {
                    if let Ok(mut w) = watcher.lock() {
                        w.sync_workspaces(&ws_list, &writer);
                    }
                }
            }
            _ = gc_tick.tick() => {
                prune_logs_over_quota(&logs_dir, LOG_QUOTA_BYTES);
                let now_ms = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_millis() as i64)
                    .unwrap_or(0);
                if let Err(e) = writer.run_gc(now_ms).await {
                    warn!(err = %e, "periodic GC failed");
                }
            }
        }
    }

    let _ = shutdown_tx.send(true);
    if !pipe_finished {
        let _ = (&mut pipe_handle).await;
    }

    writer.shutdown().await;
    info!(pipe = %pipe_path, "chronoweave-daemon stopped cleanly");

    if let Some(err) = pipe_err {
        return Err(err);
    }
    Ok(())
}

/// Removes oldest log files in `logs_dir` when total size exceeds `max_bytes`.
pub fn prune_logs_over_quota(logs_dir: &Path, max_bytes: u64) {
    let Ok(entries) = fs::read_dir(logs_dir) else {
        return;
    };
    let mut files = Vec::new();
    let mut total = 0u64;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        if let Ok(meta) = entry.metadata() {
            let len = meta.len();
            let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            total = total.saturating_add(len);
            files.push((mtime, len, path));
        }
    }
    if total <= max_bytes {
        return;
    }
    files.sort_by_key(|(mtime, _, _)| *mtime);
    for (_, len, path) in files {
        if total <= max_bytes {
            break;
        }
        if fs::remove_file(&path).is_ok() {
            total = total.saturating_sub(len);
        }
    }
}
