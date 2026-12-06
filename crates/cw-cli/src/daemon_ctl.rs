use std::fmt;
use std::fs::{self, File};
#[cfg(windows)]
use std::fs::OpenOptions;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
#[cfg(not(windows))]
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use cw_core::cas::CasStore;
use cw_core::config::{data_dir, CliOverrides, CwConfig};
use cw_core::db::{init_db, open_db_with_timeout};
use cw_core::gc::run_gc;
use cw_core::ipc::{pipe_full_path, DaemonRequest, DaemonResponse};

#[derive(Debug, Clone)]
pub enum DaemonIpcError {
    NotRunning(String),
    AccessDenied(String),
    TimedOut(String),
    Other(String),
}

impl fmt::Display for DaemonIpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DaemonIpcError::NotRunning(m)
            | DaemonIpcError::AccessDenied(m)
            | DaemonIpcError::TimedOut(m)
            | DaemonIpcError::Other(m) => f.write_str(m),
        }
    }
}

/// Sends a single NDJSON request to `chronoweave-daemon` with a bounded worker timeout
/// and returns its response after validating server identity on Windows, distinguishing
/// not-running, access-denied, and timeout failures.
pub fn send_daemon_request_detailed(
    dir: &Path,
    req: &DaemonRequest,
    timeout_ms: u64,
) -> Result<DaemonResponse, DaemonIpcError> {
    let endpoint = pipe_full_path(dir);
    let mut payload =
        serde_json::to_string(req).map_err(|e| DaemonIpcError::Other(e.to_string()))?;
    payload.push('\n');

    let wait_ms = timeout_ms.max(200);
    let (tx, rx) = mpsc::sync_channel::<Result<DaemonResponse, DaemonIpcError>>(1);

    thread::spawn(move || {
        let res = send_blocking(&endpoint, &payload, wait_ms);
        let _ = tx.send(res);
    });

    rx.recv_timeout(Duration::from_millis(wait_ms.saturating_add(250)))
        .map_err(|_| DaemonIpcError::TimedOut(format!("daemon IPC timed out after {wait_ms} ms")))?
}

/// Sends a single NDJSON request to `chronoweave-daemon` and collapses errors to strings.
pub fn send_daemon_request(
    dir: &Path,
    req: &DaemonRequest,
    timeout_ms: u64,
) -> Result<DaemonResponse, String> {
    send_daemon_request_detailed(dir, req, timeout_ms).map_err(|e| e.to_string())
}

#[cfg(windows)]
fn send_blocking(
    endpoint: &str,
    payload: &str,
    timeout_ms: u64,
) -> Result<DaemonResponse, DaemonIpcError> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;

    use windows_sys::Win32::Storage::FileSystem::{SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT};

    let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(10));
    let mut file = loop {
        match OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION)
            .open(endpoint)
        {
            Ok(f) => break f,
            Err(e) if is_pipe_busy(&e) => {
                if Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(10));
                } else {
                    return Err(DaemonIpcError::TimedOut(format!(
                        "daemon pipe `{endpoint}` busy past {timeout_ms} ms deadline"
                    )));
                }
            }
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied || e.raw_os_error() == Some(5) => {
                return Err(DaemonIpcError::AccessDenied(format!(
                    "daemon pipe `{endpoint}` access denied (held by another principal or elevated process): {e}"
                )));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound || e.raw_os_error() == Some(2) => {
                return Err(DaemonIpcError::NotRunning(format!(
                    "daemon pipe `{endpoint}` not found: {e}"
                )));
            }
            Err(e) => {
                return Err(DaemonIpcError::Other(format!(
                    "daemon pipe `{endpoint}` unavailable: {e}"
                )));
            }
        }
    };

    let server_pid = verify_pipe_server_same_user(file.as_raw_handle() as _)
        .map_err(DaemonIpcError::AccessDenied)?;
    let _ = server_pid;

    file.write_all(payload.as_bytes())
        .map_err(|e| DaemonIpcError::Other(format!("failed writing daemon request: {e}")))?;
    file.flush()
        .map_err(|e| DaemonIpcError::Other(format!("failed flushing daemon request: {e}")))?;

    let mut reader = BufReader::new(file);
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .map_err(|e| DaemonIpcError::Other(format!("failed reading daemon response: {e}")))?;
    if line.trim().is_empty() {
        return Err(DaemonIpcError::Other(
            "daemon closed connection without response".to_string(),
        ));
    }
    serde_json::from_str::<DaemonResponse>(line.trim())
        .map_err(|e| DaemonIpcError::Other(format!("invalid daemon response JSON: {e}")))
}

#[cfg(windows)]
fn verify_pipe_server_same_user(pipe_handle: windows_sys::Win32::Foundation::HANDLE) -> Result<u32, String> {
    use std::ffi::c_void;
    use std::ptr;

    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_INSUFFICIENT_BUFFER, HANDLE};
    use windows_sys::Win32::Security::{EqualSid, GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER};
    use windows_sys::Win32::System::Pipes::GetNamedPipeServerProcessId;
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    struct HandleGuard(HANDLE);
    impl Drop for HandleGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
    }

    fn read_token_user_buf(token: HANDLE) -> Result<Vec<u64>, String> {
        let mut needed = 0u32;
        let ok1 = unsafe { GetTokenInformation(token, TokenUser, ptr::null_mut(), 0, &mut needed) };
        if ok1 == 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32) {
                return Err(format!("GetTokenInformation size failed: {err}"));
            }
        }
        if needed == 0 {
            return Err("GetTokenInformation returned empty TokenUser".to_string());
        }
        let mut buf = vec![0u64; (needed as usize).div_ceil(std::mem::size_of::<u64>())];
        let ok2 = unsafe {
            GetTokenInformation(
                token,
                TokenUser,
                buf.as_mut_ptr().cast::<c_void>(),
                needed,
                &mut needed,
            )
        };
        if ok2 == 0 {
            return Err(format!(
                "GetTokenInformation failed: {}",
                io::Error::last_os_error()
            ));
        }
        Ok(buf)
    }

    let mut server_pid = 0u32;
    let ok_pid = unsafe { GetNamedPipeServerProcessId(pipe_handle, &mut server_pid) };
    if ok_pid == 0 || server_pid == 0 {
        return Err(format!(
            "refusing daemon pipe: GetNamedPipeServerProcessId failed: {}",
            io::Error::last_os_error()
        ));
    }

    let server_proc =
        unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, server_pid) };
    if server_proc.is_null() {
        return Err(format!(
            "refusing daemon pipe (pid={server_pid}): cannot verify server identity ({})",
            io::Error::last_os_error()
        ));
    }
    let _proc_guard = HandleGuard(server_proc);

    let mut server_tok: HANDLE = ptr::null_mut();
    if unsafe { OpenProcessToken(server_proc, TOKEN_QUERY, &mut server_tok) } == 0 {
        return Err(format!(
            "refusing daemon pipe (pid={server_pid}): OpenProcessToken failed ({})",
            io::Error::last_os_error()
        ));
    }
    let _srv_tok_guard = HandleGuard(server_tok);

    let mut my_tok: HANDLE = ptr::null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut my_tok) } == 0 {
        return Err(format!(
            "cannot query current process token: {}",
            io::Error::last_os_error()
        ));
    }
    let _my_tok_guard = HandleGuard(my_tok);

    let srv_buf = read_token_user_buf(server_tok)?;
    let my_buf = read_token_user_buf(my_tok)?;
    let srv_user = unsafe { &*(srv_buf.as_ptr().cast::<TOKEN_USER>()) };
    let my_user = unsafe { &*(my_buf.as_ptr().cast::<TOKEN_USER>()) };

    let same = unsafe { EqualSid(srv_user.User.Sid, my_user.User.Sid) };
    if same == 0 {
        return Err(format!(
            "SECURITY VIOLATION: refusing named pipe server (pid={server_pid}) owned by another user"
        ));
    }
    Ok(server_pid)
}

#[cfg(windows)]
struct ProcHandleGuard(windows_sys::Win32::Foundation::HANDLE);

#[cfg(windows)]
unsafe impl Send for ProcHandleGuard {}

#[cfg(windows)]
impl Drop for ProcHandleGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                windows_sys::Win32::Foundation::CloseHandle(self.0);
            }
        }
    }
}

#[cfg(windows)]
fn send_stop_with_proc_handle(
    dir: &Path,
    timeout_ms: u64,
) -> Result<(DaemonResponse, u32, Option<ProcHandleGuard>), DaemonIpcError> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;

    use windows_sys::Win32::Storage::FileSystem::{SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT};
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE};

    let endpoint = pipe_full_path(dir);
    let mut payload = serde_json::to_string(&DaemonRequest::Stop)
        .map_err(|e| DaemonIpcError::Other(e.to_string()))?;
    payload.push('\n');

    let wait_ms = timeout_ms.max(200);
    let (tx, rx) =
        mpsc::sync_channel::<Result<(DaemonResponse, u32, Option<ProcHandleGuard>), DaemonIpcError>>(1);

    thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_millis(wait_ms);
        let res = (|| {
            let mut file = loop {
                match OpenOptions::new()
                    .read(true)
                    .write(true)
                    .custom_flags(SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION)
                    .open(&endpoint)
                {
                    Ok(f) => break f,
                    Err(e) if is_pipe_busy(&e) => {
                        if Instant::now() < deadline {
                            thread::sleep(Duration::from_millis(10));
                        } else {
                            return Err(DaemonIpcError::TimedOut(format!(
                                "daemon pipe `{endpoint}` busy past {wait_ms} ms deadline"
                            )));
                        }
                    }
                    Err(e)
                        if e.kind() == io::ErrorKind::PermissionDenied
                            || e.raw_os_error() == Some(5) =>
                    {
                        return Err(DaemonIpcError::AccessDenied(format!(
                            "daemon pipe `{endpoint}` access denied (held by another principal or elevated process): {e}"
                        )));
                    }
                    Err(e) if e.kind() == io::ErrorKind::NotFound || e.raw_os_error() == Some(2) => {
                        return Err(DaemonIpcError::NotRunning(format!(
                            "daemon pipe `{endpoint}` not found: {e}"
                        )));
                    }
                    Err(e) => {
                        return Err(DaemonIpcError::Other(format!(
                            "daemon pipe `{endpoint}` unavailable: {e}"
                        )));
                    }
                }
            };

            let server_pid = verify_pipe_server_same_user(file.as_raw_handle() as _)
                .map_err(DaemonIpcError::AccessDenied)?;

            // Acquire SYNCHRONIZE handle BEFORE sending Stop so PID reuse or fast exit cannot race.
            let raw_proc = if server_pid != 0 {
                unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, server_pid) }
            } else {
                std::ptr::null_mut()
            };
            let proc_guard = if raw_proc.is_null() {
                None
            } else {
                Some(ProcHandleGuard(raw_proc))
            };

            file.write_all(payload.as_bytes())
                .map_err(|e| DaemonIpcError::Other(format!("failed writing daemon request: {e}")))?;
            file.flush()
                .map_err(|e| DaemonIpcError::Other(format!("failed flushing daemon request: {e}")))?;

            let mut reader = BufReader::new(file);
            let mut line = String::new();
            reader
                .read_line(&mut line)
                .map_err(|e| DaemonIpcError::Other(format!("failed reading daemon response: {e}")))?;
            if line.trim().is_empty() {
                return Err(DaemonIpcError::Other(
                    "daemon closed connection without response".to_string(),
                ));
            }
            let resp = serde_json::from_str::<DaemonResponse>(line.trim())
                .map_err(|e| DaemonIpcError::Other(format!("invalid daemon response JSON: {e}")))?;
            Ok((resp, server_pid, proc_guard))
        })();
        let _ = tx.send(res);
    });

    rx.recv_timeout(Duration::from_millis(wait_ms.saturating_add(250)))
        .map_err(|_| DaemonIpcError::TimedOut(format!("daemon IPC timed out after {wait_ms} ms")))?
}

#[cfg(not(windows))]
fn send_blocking(
    endpoint: &str,
    payload: &str,
    timeout_ms: u64,
) -> Result<DaemonResponse, DaemonIpcError> {
    use std::os::unix::net::UnixStream;
    let mut stream = UnixStream::connect(endpoint).map_err(|e| match e.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => {
            DaemonIpcError::NotRunning(format!("daemon socket `{endpoint}` not active: {e}"))
        }
        io::ErrorKind::PermissionDenied => {
            DaemonIpcError::AccessDenied(format!("daemon socket `{endpoint}` access denied: {e}"))
        }
        _ => DaemonIpcError::Other(format!("daemon socket `{endpoint}` unavailable: {e}")),
    })?;
    stream
        .set_read_timeout(Some(Duration::from_millis(timeout_ms.max(100))))
        .ok();
    stream
        .write_all(payload.as_bytes())
        .map_err(|e| DaemonIpcError::Other(format!("failed writing daemon request: {e}")))?;
    stream
        .flush()
        .map_err(|e| DaemonIpcError::Other(format!("failed flushing daemon request: {e}")))?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).map_err(|e| {
        if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) {
            DaemonIpcError::TimedOut(format!("timed out reading daemon response: {e}"))
        } else {
            DaemonIpcError::Other(format!("failed reading daemon response: {e}"))
        }
    })?;
    serde_json::from_str::<DaemonResponse>(line.trim())
        .map_err(|e| DaemonIpcError::Other(format!("invalid daemon response JSON: {e}")))
}

#[cfg(windows)]
fn is_pipe_busy(err: &io::Error) -> bool {
    // 231 = ERROR_PIPE_BUSY
    matches!(err.raw_os_error(), Some(231))
}

/// Resolves the `chronoweave-daemon` binary alongside `cw` (or sibling target dir during tests).
pub fn find_daemon_binary() -> Option<PathBuf> {
    let bin_name = if cfg!(windows) {
        "chronoweave-daemon.exe"
    } else {
        "chronoweave-daemon"
    };
    let exe = std::env::current_exe().ok()?;
    let parent = exe.parent()?;
    let direct = parent.join(bin_name);
    if direct.exists() {
        return Some(direct);
    }
    if parent.file_name().is_some_and(|n| n == "deps") {
        let up = parent.parent()?.join(bin_name);
        if up.exists() {
            return Some(up);
        }
    }
    None
}

/// Spawns `chronoweave-daemon` detached/hidden (zero console window & zero inherited handles on Windows)
/// and waits until its Named Pipe answers `Ping`.
pub fn spawn_daemon_hidden(dir: &Path) -> Result<DaemonResponse, String> {
    match send_daemon_request_detailed(dir, &DaemonRequest::Ping, 200) {
        Ok(resp) if resp.ok => {
            warn_if_version_mismatch(&resp);
            return Ok(resp);
        }
        Err(DaemonIpcError::AccessDenied(e)) => {
            return Err(format!("cannot start chronoweave-daemon: {e}"));
        }
        _ => {}
    }

    fs::create_dir_all(dir).map_err(|e| format!("create data_dir failed: {e}"))?;
    let bin = find_daemon_binary()
        .ok_or_else(|| "chronoweave-daemon binary not found alongside cw".to_string())?;

    let spawned_at = SystemTime::now();

    #[cfg(windows)]
    let proc_guard = spawn_detached_zero_handles(&bin, dir)?;

    #[cfg(not(windows))]
    let mut child = {
        use std::os::unix::process::CommandExt;

        let mut cmd = Command::new(&bin);
        cmd.arg("--data-dir")
            .arg(dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0);
        cmd.spawn()
            .map_err(|e| format!("failed launching {}: {e}", bin.display()))?
    };

    let deadline = Instant::now() + Duration::from_millis(3000);
    let mut child_exited_zero = false;
    while Instant::now() < deadline {
        match send_daemon_request_detailed(dir, &DaemonRequest::Ping, 200) {
            Ok(resp) if resp.ok => {
                warn_if_version_mismatch(&resp);
                return Ok(resp);
            }
            Err(DaemonIpcError::AccessDenied(e)) => {
                return Err(format!("cannot start chronoweave-daemon: {e}"));
            }
            _ => {}
        }

        if !child_exited_zero {
            #[cfg(windows)]
            let exited = check_proc_exited(&proc_guard);
            #[cfg(not(windows))]
            let exited = child
                .try_wait()
                .ok()
                .flatten()
                .map(|st| st.code().unwrap_or(1) as u32);

            if let Some(exit_code) = exited {
                if exit_code == 0 {
                    // Singleton peer may still be binding its pipe; keep polling until `deadline`.
                    child_exited_zero = true;
                } else {
                    thread::sleep(Duration::from_millis(20));
                    let detail = read_latest_daemon_error_line(dir, spawned_at)
                        .map(|line| format!(" ({line})"))
                        .unwrap_or_default();
                    return Err(format!(
                        "chronoweave-daemon exited early with exit code {exit_code}{detail}; check logs in {}",
                        dir.join("logs").display()
                    ));
                }
            }
        }

        thread::sleep(Duration::from_millis(50));
    }

    if child_exited_zero {
        return Err(format!(
            "chronoweave-daemon exited early with exit code 0 but pipe {} did not respond; check logs in {}",
            pipe_full_path(dir),
            dir.join("logs").display()
        ));
    }

    Err(format!(
        "timed out waiting for chronoweave-daemon pipe at {}",
        pipe_full_path(dir)
    ))
}

#[cfg(windows)]
fn check_proc_exited(guard: &ProcHandleGuard) -> Option<u32> {
    use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
    use windows_sys::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};

    let wait_res = unsafe { WaitForSingleObject(guard.0, 0) };
    if wait_res != WAIT_OBJECT_0 {
        return None;
    }
    let mut exit_code = 1u32;
    let ok = unsafe { GetExitCodeProcess(guard.0, &mut exit_code) };
    if ok != 0 {
        Some(exit_code)
    } else {
        Some(1)
    }
}

fn read_latest_daemon_error_line(dir: &Path, spawned_at: SystemTime) -> Option<String> {
    const MAX_LOG_TAIL_BYTES: u64 = 64 * 1024;
    let cutoff = spawned_at
        .checked_sub(Duration::from_secs(2))
        .unwrap_or(UNIX_EPOCH);
    let logs_dir = dir.join("logs");
    let newest = fs::read_dir(&logs_dir)
        .ok()?
        .flatten()
        .filter(|e| e.path().is_file())
        .filter_map(|e| {
            let mtime = e.metadata().ok()?.modified().ok()?;
            if mtime >= cutoff {
                Some((mtime, e.path()))
            } else {
                None
            }
        })
        .max_by_key(|(mtime, _)| *mtime)?
        .1;

    let mut file = File::open(newest).ok()?;
    let len = file.metadata().ok()?.len();
    let start = len.saturating_sub(MAX_LOG_TAIL_BYTES);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut bytes = Vec::with_capacity((len - start) as usize);
    file.read_to_end(&mut bytes).ok()?;

    let raw = String::from_utf8_lossy(&bytes);
    let scope = match raw.rfind("starting chronoweave-daemon") {
        Some(pos) => &raw[pos..],
        None => &raw,
    };
    let line = scope
        .lines()
        .rev()
        .find(|l| l.contains(" ERROR ") || l.contains("error:"))?;
    let trimmed = line.trim();
    if trimmed.chars().count() > 240 {
        let truncated: String = trimmed.chars().take(240).collect();
        Some(format!("{truncated}..."))
    } else {
        Some(trimmed.to_string())
    }
}

fn warn_if_version_mismatch(resp: &DaemonResponse) {
    let expected = env!("CARGO_PKG_VERSION");
    match resp.version.as_deref() {
        Some(running_ver) if running_ver == expected => {}
        Some(running_ver) => {
            eprintln!(
                "WARNING: running chronoweave-daemon version ({running_ver}) differs from cw ({expected}); run `cw daemon stop` and restart."
            );
        }
        None => {
            eprintln!(
                "WARNING: running chronoweave-daemon did not report a version (expected {expected}); run `cw daemon stop` and restart."
            );
        }
    }
}

#[cfg(windows)]
fn spawn_detached_zero_handles(bin: &Path, data_dir: &Path) -> Result<ProcHandleGuard, String> {
    use std::ptr;

    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        CreateProcessW, CREATE_NO_WINDOW, DETACHED_PROCESS, PROCESS_INFORMATION, STARTUPINFOW,
    };

    let cmdline = format!(
        "{} --data-dir {}",
        quote_win_arg(bin.as_os_str()),
        quote_win_arg(data_dir.as_os_str())
    );
    let mut cmdline_w: Vec<u16> = cmdline.encode_utf16().chain(std::iter::once(0)).collect();

    let mut si: STARTUPINFOW = unsafe { std::mem::zeroed() };
    si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };

    let ok = unsafe {
        CreateProcessW(
            ptr::null(),
            cmdline_w.as_mut_ptr(),
            ptr::null(),
            ptr::null(),
            0, // bInheritHandles = FALSE: never inherit caller's stdout/stderr pipes
            CREATE_NO_WINDOW | DETACHED_PROCESS,
            ptr::null(),
            ptr::null(),
            &si,
            &mut pi,
        )
    };
    if ok == 0 {
        return Err(format!(
            "CreateProcessW failed launching {}: {}",
            bin.display(),
            io::Error::last_os_error()
        ));
    }
    unsafe {
        if !pi.hThread.is_null() {
            CloseHandle(pi.hThread);
        }
    }
    Ok(ProcHandleGuard(pi.hProcess))
}

#[cfg(windows)]
fn quote_win_arg(arg: &std::ffi::OsStr) -> String {
    let raw = arg.to_string_lossy();
    let mut out = String::with_capacity(raw.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in raw.chars() {
        if ch == '\\' {
            backslashes += 1;
        } else if ch == '"' {
            for _ in 0..(backslashes * 2 + 1) {
                out.push('\\');
            }
            out.push('"');
            backslashes = 0;
        } else {
            for _ in 0..backslashes {
                out.push('\\');
            }
            backslashes = 0;
            out.push(ch);
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

pub fn cmd_daemon_start(overrides: &CliOverrides) -> Result<(), String> {
    let dir = data_dir().map_err(|e| format!("data_dir error: {e}"))?;
    let _cfg = CwConfig::load_default(overrides).map_err(|e| format!("config error: {e}"))?;
    let resp = spawn_daemon_hidden(&dir)?;
    println!(
        "chronoweave-daemon running (pid={}, watched_workspaces={}).",
        resp.pid.unwrap_or(0),
        resp.watched_workspaces.unwrap_or(0)
    );
    Ok(())
}

#[cfg(windows)]
fn wait_for_handle_exit(
    handle: windows_sys::Win32::Foundation::HANDLE,
    pid: u32,
    timeout_ms: u32,
) -> Result<(), String> {
    use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
    use windows_sys::Win32::System::Threading::WaitForSingleObject;

    let wait_res = unsafe { WaitForSingleObject(handle, timeout_ms) };
    if wait_res == WAIT_OBJECT_0 {
        Ok(())
    } else {
        Err(format!(
            "timed out waiting {timeout_ms} ms for chronoweave-daemon process (pid={pid}) to exit; process may still be running"
        ))
    }
}

#[cfg(windows)]
fn wait_for_pid_exit(pid: u32, timeout_ms: u32) -> Result<(), String> {
    use windows_sys::Win32::Foundation::ERROR_INVALID_PARAMETER;
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE};

    if pid == 0 {
        return Err("invalid daemon pid 0".to_string());
    }

    let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if handle.is_null() {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) {
            // Process already exited before OpenProcess ran.
            return Ok(());
        }
        return Err(format!("OpenProcess(SYNCHRONIZE, pid={pid}) failed: {err}"));
    }
    let guard = ProcHandleGuard(handle);
    wait_for_handle_exit(guard.0, pid, timeout_ms)
}

fn poll_pipe_until_stopped(dir: &Path, pid: u32, timeout_ms: u64) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    while Instant::now() < deadline {
        match send_daemon_request_detailed(dir, &DaemonRequest::Ping, 200) {
            Err(DaemonIpcError::NotRunning(_)) => return Ok(()),
            Err(DaemonIpcError::AccessDenied(e)) => {
                return Err(format!("cannot verify daemon shutdown: {e}"));
            }
            Ok(_) | Err(DaemonIpcError::TimedOut(_)) | Err(DaemonIpcError::Other(_)) => {
                thread::sleep(Duration::from_millis(50));
            }
        }
    }
    Err(format!(
        "timed out waiting for chronoweave-daemon (pid={pid}) to stop; binary may still be running"
    ))
}

pub fn cmd_daemon_stop() -> Result<(), String> {
    let dir = data_dir().map_err(|e| format!("data_dir error: {e}"))?;
    #[cfg(windows)]
    {
        match send_stop_with_proc_handle(&dir, 1500) {
            Ok((resp, server_pid, proc_handle)) => {
                if !resp.ok {
                    return Err(format!("daemon rejected stop request: {}", resp.message));
                }
                let pid = if server_pid != 0 {
                    server_pid
                } else {
                    resp.pid.unwrap_or(0)
                };
                if let Some(guard) = proc_handle {
                    wait_for_handle_exit(guard.0, pid, 5000)?;
                } else if pid == 0 || wait_for_pid_exit(pid, 5000).is_err() {
                    poll_pipe_until_stopped(&dir, pid, 5000)?;
                }
                println!("Stopped chronoweave-daemon cleanly (pid={pid}).");
                Ok(())
            }
            Err(DaemonIpcError::NotRunning(_)) => {
                println!("chronoweave-daemon is not running.");
                Ok(())
            }
            Err(DaemonIpcError::AccessDenied(e)) => {
                Err(format!("cannot stop chronoweave-daemon: {e}"))
            }
            Err(DaemonIpcError::TimedOut(e)) => Err(format!(
                "timed out communicating with chronoweave-daemon ({e}); daemon may still be running"
            )),
            Err(DaemonIpcError::Other(e)) => Err(format!("failed stopping chronoweave-daemon: {e}")),
        }
    }
    #[cfg(not(windows))]
    {
        match send_daemon_request_detailed(&dir, &DaemonRequest::Stop, 1500) {
            Ok(resp) => {
                if !resp.ok {
                    return Err(format!("daemon rejected stop request: {}", resp.message));
                }
                let pid = resp.pid.unwrap_or(0);
                poll_pipe_until_stopped(&dir, pid, 5000)?;
                println!("Stopped chronoweave-daemon cleanly (pid={pid}).");
                Ok(())
            }
            Err(DaemonIpcError::NotRunning(_)) => {
                println!("chronoweave-daemon is not running.");
                Ok(())
            }
            Err(DaemonIpcError::AccessDenied(e)) => {
                Err(format!("cannot stop chronoweave-daemon: {e}"))
            }
            Err(DaemonIpcError::TimedOut(e)) => Err(format!(
                "timed out communicating with chronoweave-daemon ({e}); daemon may still be running"
            )),
            Err(DaemonIpcError::Other(e)) => Err(format!("failed stopping chronoweave-daemon: {e}")),
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::wait_for_pid_exit;

    #[test]
    fn wait_for_pid_exit_rejects_zero_and_waits_for_child_process() {
        assert!(wait_for_pid_exit(0, 100).is_err());

        let self_timeout = wait_for_pid_exit(std::process::id(), 50).unwrap_err();
        assert!(
            self_timeout.contains("timed out"),
            "expected timeout message for active PID, got: {self_timeout}"
        );

        let mut child = std::process::Command::new("cmd")
            .args(["/c", "exit", "0"])
            .spawn()
            .expect("spawn cmd");
        let pid = child.id();
        let wait_res = wait_for_pid_exit(pid, 5000);
        let _ = child.wait();
        assert!(wait_res.is_ok(), "wait_for_pid_exit failed: {wait_res:?}");
    }
}

pub fn cmd_daemon_status() -> Result<(), String> {
    let dir = data_dir().map_err(|e| format!("data_dir error: {e}"))?;
    match send_daemon_request_detailed(&dir, &DaemonRequest::Status, 500) {
        Ok(resp) => {
            warn_if_version_mismatch(&resp);
            println!(
                "status={} pid={} watched_workspaces={} uptime_secs={} version={}",
                resp.message,
                resp.pid.unwrap_or(0),
                resp.watched_workspaces.unwrap_or(0),
                resp.uptime_secs.unwrap_or(0),
                resp.version.as_deref().unwrap_or("unknown")
            );
            Ok(())
        }
        Err(DaemonIpcError::NotRunning(_)) => {
            println!("status=stopped");
            Ok(())
        }
        Err(DaemonIpcError::AccessDenied(e)) => {
            println!("status=access_denied error={e}");
            Ok(())
        }
        Err(DaemonIpcError::TimedOut(e)) => {
            println!("status=unresponsive error={e}");
            Ok(())
        }
        Err(DaemonIpcError::Other(e)) => {
            println!("status=error error={e}");
            Ok(())
        }
    }
}

pub fn cmd_daemon_gc(overrides: &CliOverrides) -> Result<(), String> {
    let dir = data_dir().map_err(|e| format!("data_dir error: {e}"))?;
    if let Ok(resp) = send_daemon_request_detailed(&dir, &DaemonRequest::RunGc, 10_000) {
        if resp.ok {
            println!("{}", resp.message);
            if resp
                .message
                .split("corrupt_checkpoints=")
                .nth(1)
                .and_then(|s| s.split([',', ' ']).next())
                .and_then(|n| n.parse::<usize>().ok())
                .is_some_and(|n| n > 0)
            {
                eprintln!(
                    "WARNING: GC skipped CAS blob purging because a live checkpoint manifest is missing/corrupt; inspect with `cw checkpoint --list` and remove corrupt entries via `cw checkpoint delete <id>`."
                );
            }
            return Ok(());
        }
        return Err(format!("daemon GC failed: {}", resp.message));
    }

    let cfg = CwConfig::load_default(overrides).map_err(|e| format!("config error: {e}"))?;
    let db_path = dir.join("graph.db");
    if !db_path.exists() {
        println!("No graph.db found at {}; nothing to GC.", db_path.display());
        return Ok(());
    }
    let mut conn =
        open_db_with_timeout(&db_path, cfg.busy_timeout_ms).map_err(|e| e.to_string())?;
    init_db(&mut conn).map_err(|e| e.to_string())?;
    let cas = CasStore::new(dir.join("objects"), cfg.max_file_bytes);
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let rep = run_gc(&mut conn, &cas, &cfg, now_ms).map_err(|e| e.to_string())?;
    println!(
        "gc complete: expired_rev={}, expired_cmd={}, quota_evicted={}, blobs_deleted={}, bytes_after={}, corrupt_checkpoints={}",
        rep.expired_revisions,
        rep.expired_commands,
        rep.quota_evicted_revisions,
        rep.deleted_blobs,
        rep.total_bytes_after,
        rep.corrupt_checkpoints
    );
    if rep.corrupt_checkpoints > 0 {
        eprintln!(
            "WARNING: GC skipped CAS blob purging because {} live checkpoint(s) have missing/corrupt manifests; remove them via `cw checkpoint delete <id>`.",
            rep.corrupt_checkpoints
        );
    }
    Ok(())
}

/// Fail-open single-shot event emitter used by lightweight shell hooks (`bash`, `zsh`, `fish`).
/// Reads the command from `CW_EMIT_COMMAND` env var first (to avoid leaking secrets via `/proc/*/cmdline`),
/// falling back to `--command` if provided.
pub fn cmd_daemon_emit(
    event: &str,
    cwd: &str,
    command: Option<&str>,
    source: Option<&str>,
    session: Option<&str>,
    exit_code: Option<i32>,
    duration_ms: Option<i64>,
) {
    let resolved_cmd = std::env::var("CW_EMIT_COMMAND")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| command.filter(|s| !s.trim().is_empty()).map(str::to_string));
    let Some(cmd_str) = resolved_cmd else {
        return;
    };
    let Ok(dir) = data_dir() else {
        return;
    };
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);

    let req = match event.trim().to_ascii_lowercase().as_str() {
        "start" | "shell_cmd_start" => DaemonRequest::ShellCmdStart {
            cwd: cwd.to_string(),
            command: cmd_str,
            shell_session_id: session.map(str::to_string),
            started_at: Some(now_ms),
        },
        _ => DaemonRequest::ShellCmdEnd {
            cwd: cwd.to_string(),
            command: cmd_str,
            source: source.map(str::to_string),
            shell_session_id: session.map(str::to_string),
            exit_code,
            ok: exit_code.map(|c| c == 0),
            started_at: None,
            ended_at: Some(now_ms),
            duration_ms,
            output: None,
        },
    };
    let _ = send_daemon_request_detailed(&dir, &req, 150);
}
