use std::io;
use std::path::Path;
#[cfg(not(windows))]
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use cw_core::ipc::{pipe_full_path, DaemonRequest, DaemonResponse};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{watch, Semaphore};
use tokio::time::timeout;
use tracing::warn;

use crate::watcher::WatcherManager;
use crate::writer::WriterHandle;

const MAX_PIPE_LINE_BYTES: usize = 256 * 1024;
const PIPE_READ_TIMEOUT_SECS: u64 = 2;
const MAX_CONCURRENT_PIPE_CLIENTS: usize = 32;

#[derive(Clone)]
pub struct PipeContext {
    pub pipe_path: String,
    pub started_at: Instant,
    pub watcher: Arc<Mutex<WatcherManager>>,
    pub writer: WriterHandle,
    pub shutdown_tx: watch::Sender<bool>,
}

#[cfg(windows)]
pub struct BoundPipeListener {
    pipe_path: String,
    initial_server: tokio::net::windows::named_pipe::NamedPipeServer,
}

#[cfg(not(windows))]
pub struct BoundPipeListener {
    pipe_path: String,
    listener: tokio::net::UnixListener,
    expected_uid: u32,
}

#[cfg(windows)]
fn create_pipe_instance(
    pipe_path: &str,
    first: bool,
) -> io::Result<tokio::net::windows::named_pipe::NamedPipeServer> {
    use tokio::net::windows::named_pipe::{PipeMode, ServerOptions};

    use crate::security::UserOnlySecurityDescriptor;

    let mut sd = UserOnlySecurityDescriptor::new()?;
    let mut opts = ServerOptions::new();
    opts.first_pipe_instance(first)
        .reject_remote_clients(true)
        .pipe_mode(PipeMode::Byte)
        .in_buffer_size(256 * 1024)
        .out_buffer_size(16_384);
    unsafe { opts.create_with_security_attributes_raw(pipe_path, sd.as_security_attributes_mut_ptr()) }
}

/// Binds the singleton IPC listener BEFORE database init or watcher startup.
#[cfg(windows)]
pub fn bind_pipe_listener(pipe_path: &str) -> io::Result<BoundPipeListener> {
    match create_pipe_instance(pipe_path, true) {
        Ok(initial_server) => Ok(BoundPipeListener {
            pipe_path: pipe_path.to_string(),
            initial_server,
        }),
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied || e.raw_os_error() == Some(5) => {
            if crate::security::is_pipe_owned_by_current_user(pipe_path).unwrap_or(false) {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("daemon pipe already active for current user at {pipe_path}"),
                ));
            }
            warn!(
                pipe = %pipe_path,
                err = %e,
                "named pipe singleton bind returned ACCESS_DENIED (pipe held by another principal or elevated process)"
            );
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "daemon pipe access denied at {pipe_path} (held by another principal or elevated process): {e}"
                ),
            ))
        }
        Err(e) if is_pipe_already_running(&e) => {
            Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("daemon pipe already active at {pipe_path}: {e}"),
            ))
        }
        Err(e) => Err(e),
    }
}

#[cfg(windows)]
pub async fn serve_pipe(
    bound: BoundPipeListener,
    ctx: PipeContext,
    mut shutdown_rx: watch::Receiver<bool>,
) -> io::Result<()> {
    let sem = Arc::new(Semaphore::new(MAX_CONCURRENT_PIPE_CLIENTS));
    let mut server = bound.initial_server;
    let mut standby = create_pipe_instance(&bound.pipe_path, false).ok();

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
                        server = match standby.take() {
                            Some(next) => next,
                            None => match create_next_instance_with_retry(&bound.pipe_path, &mut shutdown_rx).await {
                                Some(next) => next,
                                None => break,
                            },
                        };
                        if standby.is_none() {
                            standby = create_pipe_instance(&bound.pipe_path, false).ok();
                        }

                        let permit = tokio::select! {
                            biased;
                            _ = shutdown_rx.changed() => break,
                            res = sem.clone().acquire_owned() => match res {
                                Ok(p) => p,
                                Err(_) => break,
                            }
                        };
                        let c = ctx.clone();
                        tokio::spawn(async move {
                            let _permit = permit;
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
async fn create_next_instance_with_retry(
    pipe_path: &str,
    shutdown_rx: &mut watch::Receiver<bool>,
) -> Option<tokio::net::windows::named_pipe::NamedPipeServer> {
    let mut backoff_ms = 25u64;
    loop {
        match create_pipe_instance(pipe_path, false) {
            Ok(next) => return Some(next),
            Err(e) => {
                warn!(
                    pipe = %pipe_path,
                    backoff_ms,
                    err = %e,
                    "failed creating next named pipe instance; retrying"
                );
                tokio::select! {
                    biased;
                    _ = shutdown_rx.changed() => return None,
                    _ = tokio::time::sleep(Duration::from_millis(backoff_ms)) => {}
                }
                backoff_ms = (backoff_ms * 2).min(500);
            }
        }
    }
}

#[cfg(windows)]
fn is_pipe_already_running(err: &io::Error) -> bool {
    matches!(err.kind(), io::ErrorKind::AlreadyExists)
        || matches!(err.raw_os_error(), Some(183 | 231))
}

#[cfg(not(windows))]
pub fn bind_pipe_listener(pipe_path: &str) -> io::Result<BoundPipeListener> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::os::unix::net::UnixStream;
    use tokio::net::UnixListener;

    let sock_path = PathBuf::from(pipe_path);
    if let Some(parent) = sock_path.parent() {
        crate::security::ensure_private_dir(parent)?;
    }

    match std::fs::symlink_metadata(&sock_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("refusing symlink socket path {}", sock_path.display()),
                ));
            }
            match UnixStream::connect(&sock_path) {
                Ok(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        format!("daemon socket `{}` is already active", sock_path.display()),
                    ));
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
                    ) =>
                {
                    let _ = std::fs::remove_file(&sock_path);
                }
                Err(e) => return Err(e),
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }

    let listener = UnixListener::bind(&sock_path)?;
    std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o600))?;
    let expected_uid = std::fs::metadata(&sock_path)?.uid();
    Ok(BoundPipeListener {
        pipe_path: pipe_path.to_string(),
        listener,
        expected_uid,
    })
}

#[cfg(not(windows))]
pub async fn serve_pipe(
    bound: BoundPipeListener,
    ctx: PipeContext,
    mut shutdown_rx: watch::Receiver<bool>,
) -> io::Result<()> {
    let sem = Arc::new(Semaphore::new(MAX_CONCURRENT_PIPE_CLIENTS));
    loop {
        tokio::select! {
            biased;
            _ = shutdown_rx.changed() => {
                break;
            }
            res = bound.listener.accept() => {
                match res {
                    Ok((stream, _)) => {
                        match stream.peer_cred() {
                            Ok(cred) if cred.uid() == bound.expected_uid => {}
                            Ok(cred) => {
                                warn!(
                                    peer_uid = cred.uid(),
                                    expected_uid = bound.expected_uid,
                                    "rejecting unix socket connection from unexpected uid"
                                );
                                continue;
                            }
                            Err(e) => {
                                warn!(err = %e, "failed reading peer credentials on unix socket");
                                continue;
                            }
                        }
                        let permit = tokio::select! {
                            biased;
                            _ = shutdown_rx.changed() => break,
                            res = sem.clone().acquire_owned() => match res {
                                Ok(p) => p,
                                Err(_) => break,
                            }
                        };
                        let c = ctx.clone();
                        tokio::spawn(async move {
                            let _permit = permit;
                            handle_stream(stream, c).await;
                        });
                    }
                    Err(e) => {
                        warn!(err = %e, "unix socket accept error");
                        tokio::select! {
                            biased;
                            _ = shutdown_rx.changed() => break,
                            _ = tokio::time::sleep(Duration::from_millis(50)) => {}
                        }
                    }
                }
            }
        }
    }
    let _ = std::fs::remove_file(&bound.pipe_path);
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
        (MAX_PIPE_LINE_BYTES + 1) as u64,
    ));

    let mut line = String::new();
    match timeout(
        Duration::from_secs(PIPE_READ_TIMEOUT_SECS),
        reader.read_line(&mut line),
    )
    .await
    {
        Ok(Ok(0)) | Err(_) => return,
        Ok(Ok(n)) if n > MAX_PIPE_LINE_BYTES || (n == MAX_PIPE_LINE_BYTES && !line.ends_with('\n')) => {
            warn!(bytes = n, limit = MAX_PIPE_LINE_BYTES, "pipe request exceeded max payload size");
            let resp = make_resp(false, "payload exceeds 256 KiB limit", None, Some(ctx.started_at.elapsed().as_secs()));
            if let Ok(mut out) = serde_json::to_string(&resp) {
                out.push('\n');
                let _ = writer_half.write_all(out.as_bytes()).await;
                let _ = writer_half.flush().await;
            }
            return;
        }
        Ok(Ok(_)) => {}
        Ok(Err(e)) => {
            warn!(err = %e, "pipe client read error");
            return;
        }
    }

    let trimmed = line.trim();
    if trimmed.is_empty() {
        return;
    }

    let resp = match serde_json::from_str::<DaemonRequest>(trimmed) {
        Ok(req) => dispatch_request(req, &ctx).await,
        Err(e) => {
            warn!(err = %e, "rejected invalid JSON request on daemon pipe");
            make_resp(
                false,
                format!("invalid request JSON: {e}"),
                None,
                Some(ctx.started_at.elapsed().as_secs()),
            )
        }
    };

    if let Ok(mut out) = serde_json::to_string(&resp) {
        out.push('\n');
        let _ = writer_half.write_all(out.as_bytes()).await;
        let _ = writer_half.flush().await;
    }
}

fn make_resp(
    ok: bool,
    message: impl Into<String>,
    watched_workspaces: Option<usize>,
    uptime_secs: Option<u64>,
) -> DaemonResponse {
    DaemonResponse {
        ok,
        message: message.into(),
        pid: Some(std::process::id()),
        watched_workspaces,
        uptime_secs,
        version: Some(env!("CARGO_PKG_VERSION").to_string()),
    }
}

async fn dispatch_request(req: DaemonRequest, ctx: &PipeContext) -> DaemonResponse {
    let uptime_secs = Some(ctx.started_at.elapsed().as_secs());
    let watched = || ctx.watcher.lock().ok().map(|w| w.watched_count());

    match req {
        DaemonRequest::Ping => make_resp(true, "pong", watched(), uptime_secs),
        DaemonRequest::Status => make_resp(true, "running", watched(), uptime_secs),
        DaemonRequest::Flush { workspace } => {
            if let Ok(mut w) = ctx.watcher.lock() {
                w.force_flush(workspace.as_deref(), &ctx.writer);
            }
            ctx.writer.flush_barrier().await;
            make_resp(true, "flushed", watched(), uptime_secs)
        }
        DaemonRequest::Reconcile { workspace } => {
            let ws_match = ctx
                .watcher
                .lock()
                .ok()
                .and_then(|w| w.workspace_id_for_path(Path::new(&workspace)));
            let Some((ws_id, ws_root)) = ws_match else {
                return make_resp(
                    false,
                    format!("workspace not watched: {workspace}"),
                    watched(),
                    uptime_secs,
                );
            };
            let now_ms = current_epoch_ms();
            match ctx.writer.reconcile_workspace(ws_id, ws_root, now_ms).await {
                Ok(n) => make_resp(true, format!("reconciled {n} offline changes"), watched(), uptime_secs),
                Err(e) => make_resp(false, e, watched(), uptime_secs),
            }
        }
        DaemonRequest::RunGc => {
            let now_ms = current_epoch_ms();
            match ctx.writer.run_gc(now_ms).await {
                Ok(rep) => make_resp(
                    true,
                    format!(
                        "gc complete: expired_rev={}, expired_cmd={}, quota_evicted={}, blobs_deleted={}, bytes_after={}, corrupt_checkpoints={}",
                        rep.expired_revisions,
                        rep.expired_commands,
                        rep.quota_evicted_revisions,
                        rep.deleted_blobs,
                        rep.total_bytes_after,
                        rep.corrupt_checkpoints
                    ),
                    watched(),
                    uptime_secs,
                ),
                Err(e) => make_resp(false, e, watched(), uptime_secs),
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
            make_resp(true, "started", watched(), uptime_secs)
        }
        DaemonRequest::ShellCmdEnd {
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
                    source,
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
                Ok(recorded) => make_resp(
                    true,
                    if recorded { "recorded" } else { "ignored" },
                    watched(),
                    uptime_secs,
                ),
                Err(e) => make_resp(false, e, watched(), uptime_secs),
            }
        }
        DaemonRequest::Stop => {
            let _ = ctx.shutdown_tx.send(true);
            make_resp(true, "stopping", watched(), uptime_secs)
        }
    }
}

fn current_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}
