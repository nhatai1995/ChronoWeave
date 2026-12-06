use std::io;
use std::path::Path;
#[cfg(not(windows))]
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use cw_core::ipc::{pipe_full_path, DaemonRequest, DaemonResponse};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::watch;
use tokio::time::timeout;
use tracing::{debug, warn};

use crate::watcher::WatcherManager;
use crate::writer::WriterHandle;

const MAX_PIPE_LINE_BYTES: usize = 64 * 1024;
const PIPE_READ_TIMEOUT_SECS: u64 = 2;

#[derive(Clone)]
pub struct PipeContext {
    pub pipe_path: String,
    pub started_at: Instant,
    pub watcher: Arc<Mutex<WatcherManager>>,
    pub writer: WriterHandle,
    pub shutdown_tx: watch::Sender<bool>,
}

#[cfg(windows)]
pub async fn serve_pipe(
    ctx: PipeContext,
    mut shutdown_rx: watch::Receiver<bool>,
) -> io::Result<()> {
    use tokio::net::windows::named_pipe::{NamedPipeServer, PipeMode, ServerOptions};

    use crate::security::UserOnlySecurityDescriptor;

    let create_instance = |first: bool| -> io::Result<NamedPipeServer> {
        let mut sd = UserOnlySecurityDescriptor::new()?;
        let mut opts = ServerOptions::new();
        opts.first_pipe_instance(first)
            .reject_remote_clients(true)
            .pipe_mode(PipeMode::Byte)
            .in_buffer_size(65_536)
            .out_buffer_size(16_384);
        unsafe { opts.create_with_security_attributes_raw(&ctx.pipe_path, sd.as_security_attributes_mut_ptr()) }
    };

    let mut server = match create_instance(true) {
        Ok(s) => s,
        Err(e) if is_pipe_already_running(&e) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("daemon pipe already active at {}: {e}", ctx.pipe_path),
            ));
        }
        Err(e) => return Err(e),
    };

    loop {
        tokio::select! {
            biased;
            _ = shutdown_rx.changed() => {
                break;
            }
            conn_res = server.connect() => {
                match conn_res {
                    Ok(()) => {
                        let connected = server;
                        match create_instance(false) {
                            Ok(next) => server = next,
                            Err(e) => {
                                warn!(err = %e, "failed creating next named pipe instance");
                                break;
                            }
                        }
                        let c = ctx.clone();
                        tokio::spawn(async move {
                            handle_stream(connected, c).await;
                        });
                    }
                    Err(e) => {
                        warn!(err = %e, "named pipe accept error");
                        tokio::time::sleep(Duration::from_millis(25)).await;
                    }
                }
            }
        }
    }

    Ok(())
}

#[cfg(windows)]
fn is_pipe_already_running(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::AlreadyExists | io::ErrorKind::PermissionDenied
    ) || matches!(err.raw_os_error(), Some(5 | 183 | 231))
}

#[cfg(not(windows))]
pub async fn serve_pipe(
    ctx: PipeContext,
    mut shutdown_rx: watch::Receiver<bool>,
) -> io::Result<()> {
    use tokio::net::UnixListener;

    let sock_path = PathBuf::from(&ctx.pipe_path);
    if sock_path.exists() {
        let _ = std::fs::remove_file(&sock_path);
    }
    let listener = UnixListener::bind(&sock_path)?;

    loop {
        tokio::select! {
            biased;
            _ = shutdown_rx.changed() => {
                break;
            }
            res = listener.accept() => {
                match res {
                    Ok((stream, _)) => {
                        let c = ctx.clone();
                        tokio::spawn(async move {
                            handle_stream(stream, c).await;
                        });
                    }
                    Err(e) => {
                        warn!(err = %e, "unix socket accept error");
                    }
                }
            }
        }
    }
    let _ = std::fs::remove_file(&sock_path);
    Ok(())
}

pub fn endpoint_for_data_dir(data_dir: &Path) -> String {
    pipe_full_path(data_dir)
}

async fn handle_stream<S>(stream: S, ctx: PipeContext)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (reader_half, mut writer_half) = tokio::io::split(stream);
    let mut reader = BufReader::new(tokio::io::AsyncReadExt::take(
        reader_half,
        MAX_PIPE_LINE_BYTES as u64,
    ));

    let mut line = String::new();
    match timeout(
        Duration::from_secs(PIPE_READ_TIMEOUT_SECS),
        reader.read_line(&mut line),
    )
    .await
    {
        Ok(Ok(0)) | Err(_) => return,
        Ok(Ok(_)) => {}
        Ok(Err(e)) => {
            debug!(err = %e, "pipe client read error");
            return;
        }
    }

    let trimmed = line.trim();
    if trimmed.is_empty() {
        return;
    }

    let resp = match serde_json::from_str::<DaemonRequest>(trimmed) {
        Ok(req) => dispatch_request(req, &ctx).await,
        Err(e) => DaemonResponse {
            ok: false,
            message: format!("invalid request JSON: {e}"),
            pid: Some(std::process::id()),
            watched_workspaces: None,
            uptime_secs: Some(ctx.started_at.elapsed().as_secs()),
        },
    };

    if let Ok(mut out) = serde_json::to_string(&resp) {
        out.push('\n');
        let _ = writer_half.write_all(out.as_bytes()).await;
        let _ = writer_half.flush().await;
    }
}

async fn dispatch_request(req: DaemonRequest, ctx: &PipeContext) -> DaemonResponse {
    let pid = Some(std::process::id());
    let uptime_secs = Some(ctx.started_at.elapsed().as_secs());
    let watched = || ctx.watcher.lock().ok().map(|w| w.watched_count());

    match req {
        DaemonRequest::Ping => DaemonResponse {
            ok: true,
            message: "pong".to_string(),
            pid,
            watched_workspaces: watched(),
            uptime_secs,
        },
        DaemonRequest::Status => DaemonResponse {
            ok: true,
            message: "running".to_string(),
            pid,
            watched_workspaces: watched(),
            uptime_secs,
        },
        DaemonRequest::Flush { workspace } => {
            if let Ok(mut w) = ctx.watcher.lock() {
                w.force_flush(workspace.as_deref(), &ctx.writer);
            }
            ctx.writer.flush_barrier().await;
            DaemonResponse {
                ok: true,
                message: "flushed".to_string(),
                pid,
                watched_workspaces: watched(),
                uptime_secs,
            }
        }
        DaemonRequest::Reconcile { workspace } => {
            let ws_match = ctx
                .watcher
                .lock()
                .ok()
                .and_then(|w| w.workspace_id_for_path(Path::new(&workspace)));
            let Some((ws_id, ws_root)) = ws_match else {
                return DaemonResponse {
                    ok: false,
                    message: format!("workspace not watched: {workspace}"),
                    pid,
                    watched_workspaces: watched(),
                    uptime_secs,
                };
            };
            let now_ms = current_epoch_ms();
            match ctx.writer.reconcile_workspace(ws_id, ws_root, now_ms).await {
                Ok(n) => DaemonResponse {
                    ok: true,
                    message: format!("reconciled {n} offline changes"),
                    pid,
                    watched_workspaces: watched(),
                    uptime_secs,
                },
                Err(e) => DaemonResponse {
                    ok: false,
                    message: e,
                    pid,
                    watched_workspaces: watched(),
                    uptime_secs,
                },
            }
        }
        DaemonRequest::RunGc => {
            let now_ms = current_epoch_ms();
            match ctx.writer.run_gc(now_ms).await {
                Ok(rep) => DaemonResponse {
                    ok: true,
                    message: format!(
                        "gc complete: expired_rev={}, expired_cmd={}, quota_evicted={}, blobs_deleted={}, bytes_after={}",
                        rep.expired_revisions,
                        rep.expired_commands,
                        rep.quota_evicted_revisions,
                        rep.deleted_blobs,
                        rep.total_bytes_after
                    ),
                    pid,
                    watched_workspaces: watched(),
                    uptime_secs,
                },
                Err(e) => DaemonResponse {
                    ok: false,
                    message: e,
                    pid,
                    watched_workspaces: watched(),
                    uptime_secs,
                },
            }
        }
        DaemonRequest::ShellCmdStart {
            cwd,
            shell_session_id,
            ..
        } => {
            if let Ok(mut w) = ctx.watcher.lock() {
                w.mark_cmd_start(&cwd, shell_session_id.as_deref());
            }
            DaemonResponse {
                ok: true,
                message: "started".to_string(),
                pid,
                watched_workspaces: watched(),
                uptime_secs,
            }
        }
        DaemonRequest::ShellCmdEnd {
            cwd,
            command,
            shell_session_id,
            exit_code,
            ok,
            started_at,
            ended_at,
            duration_ms,
            output,
        } => {
            if let Ok(mut w) = ctx.watcher.lock() {
                w.mark_cmd_end(shell_session_id.as_deref(), &cwd);
                w.force_flush(Some(&cwd), &ctx.writer);
            }
            let now_ms = current_epoch_ms();
            match ctx
                .writer
                .record_shell_cmd_end(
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
                )
                .await
            {
                Ok(recorded) => DaemonResponse {
                    ok: true,
                    message: if recorded {
                        "recorded".to_string()
                    } else {
                        "ignored".to_string()
                    },
                    pid,
                    watched_workspaces: watched(),
                    uptime_secs,
                },
                Err(e) => DaemonResponse {
                    ok: false,
                    message: e,
                    pid,
                    watched_workspaces: watched(),
                    uptime_secs,
                },
            }
        }
        DaemonRequest::Stop => {
            if let Ok(mut w) = ctx.watcher.lock() {
                w.force_flush(None, &ctx.writer);
            }
            ctx.writer.flush_barrier().await;
            let _ = ctx.shutdown_tx.send(true);
            DaemonResponse {
                ok: true,
                message: "stopping".to_string(),
                pid,
                watched_workspaces: watched(),
                uptime_secs,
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
