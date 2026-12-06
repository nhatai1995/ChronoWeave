use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
#[cfg(not(windows))]
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use cw_core::cas::CasStore;
use cw_core::config::{data_dir, CliOverrides, CwConfig};
use cw_core::db::{init_db, open_db_with_timeout};
use cw_core::gc::run_gc;
use cw_core::ipc::{pipe_full_path, DaemonRequest, DaemonResponse};

/// Sends a single NDJSON request to `chronoweave-daemon` and returns its response.
pub fn send_daemon_request(
    dir: &Path,
    req: &DaemonRequest,
    timeout_ms: u64,
) -> Result<DaemonResponse, String> {
    let endpoint = pipe_full_path(dir);
    let mut payload = serde_json::to_string(req).map_err(|e| e.to_string())?;
    payload.push('\n');

    #[cfg(windows)]
    {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(10));
        let mut file = loop {
            match OpenOptions::new().read(true).write(true).open(&endpoint) {
                Ok(f) => break f,
                Err(e) if is_pipe_busy(&e) && Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => return Err(format!("daemon pipe `{endpoint}` unavailable: {e}")),
            }
        };
        file.write_all(payload.as_bytes())
            .map_err(|e| format!("failed writing daemon request: {e}"))?;
        file.flush()
            .map_err(|e| format!("failed flushing daemon request: {e}"))?;

        let mut reader = BufReader::new(file);
        let mut line = String::new();
        reader
            .read_line(&mut line)
            .map_err(|e| format!("failed reading daemon response: {e}"))?;
        if line.trim().is_empty() {
            return Err("daemon closed connection without response".to_string());
        }
        serde_json::from_str::<DaemonResponse>(line.trim())
            .map_err(|e| format!("invalid daemon response JSON: {e}"))
    }

    #[cfg(not(windows))]
    {
        use std::os::unix::net::UnixStream;
        let _ = timeout_ms;
        let mut stream = UnixStream::connect(&endpoint)
            .map_err(|e| format!("daemon socket `{endpoint}` unavailable: {e}"))?;
        stream
            .set_read_timeout(Some(Duration::from_millis(timeout_ms.max(100))))
            .ok();
        stream
            .write_all(payload.as_bytes())
            .map_err(|e| format!("failed writing daemon request: {e}"))?;
        stream
            .flush()
            .map_err(|e| format!("failed flushing daemon request: {e}"))?;
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader
            .read_line(&mut line)
            .map_err(|e| format!("failed reading daemon response: {e}"))?;
        serde_json::from_str::<DaemonResponse>(line.trim())
            .map_err(|e| format!("invalid daemon response JSON: {e}"))
    }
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

/// Spawns `chronoweave-daemon` detached/hidden (zero console window on Windows)
/// and waits until its Named Pipe answers `Ping`.
pub fn spawn_daemon_hidden(dir: &Path) -> Result<DaemonResponse, String> {
    if let Ok(resp) = send_daemon_request(dir, &DaemonRequest::Ping, 150) {
        if resp.ok {
            return Ok(resp);
        }
    }

    fs::create_dir_all(dir).map_err(|e| format!("create data_dir failed: {e}"))?;
    let bin = find_daemon_binary()
        .ok_or_else(|| "chronoweave-daemon binary not found alongside cw".to_string())?;

    #[cfg(windows)]
    spawn_detached_zero_handles(&bin, dir)?;

    #[cfg(not(windows))]
    {
        let mut cmd = Command::new(&bin);
        cmd.arg("--data-dir")
            .arg(dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let _child = cmd
            .spawn()
            .map_err(|e| format!("failed launching {}: {e}", bin.display()))?;
    }

    let deadline = Instant::now() + Duration::from_millis(3000);
    while Instant::now() < deadline {
        if let Ok(resp) = send_daemon_request(dir, &DaemonRequest::Ping, 100) {
            if resp.ok {
                return Ok(resp);
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    Err(format!(
        "timed out waiting for chronoweave-daemon pipe at {}",
        pipe_full_path(dir)
    ))
}

#[cfg(windows)]
fn spawn_detached_zero_handles(bin: &Path, data_dir: &Path) -> Result<(), String> {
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
        if !pi.hProcess.is_null() {
            CloseHandle(pi.hProcess);
        }
        if !pi.hThread.is_null() {
            CloseHandle(pi.hThread);
        }
    }
    Ok(())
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

pub fn cmd_daemon_stop() -> Result<(), String> {
    let dir = data_dir().map_err(|e| format!("data_dir error: {e}"))?;
    match send_daemon_request(&dir, &DaemonRequest::Stop, 1500) {
        Ok(resp) => {
            let deadline = Instant::now() + Duration::from_millis(3000);
            while Instant::now() < deadline {
                if send_daemon_request(&dir, &DaemonRequest::Ping, 50).is_err() {
                    println!(
                        "Stopped chronoweave-daemon cleanly (pid={}).",
                        resp.pid.unwrap_or(0)
                    );
                    return Ok(());
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            println!(
                "Sent stop signal to chronoweave-daemon (pid={}).",
                resp.pid.unwrap_or(0)
            );
            Ok(())
        }
        Err(_) => {
            println!("chronoweave-daemon is not running.");
            Ok(())
        }
    }
}

pub fn cmd_daemon_status() -> Result<(), String> {
    let dir = data_dir().map_err(|e| format!("data_dir error: {e}"))?;
    match send_daemon_request(&dir, &DaemonRequest::Status, 400) {
        Ok(resp) => {
            println!(
                "status={} pid={} watched_workspaces={} uptime_secs={}",
                resp.message,
                resp.pid.unwrap_or(0),
                resp.watched_workspaces.unwrap_or(0),
                resp.uptime_secs.unwrap_or(0)
            );
            Ok(())
        }
        Err(_) => {
            println!("status=stopped");
            Ok(())
        }
    }
}

pub fn cmd_daemon_gc(overrides: &CliOverrides) -> Result<(), String> {
    let dir = data_dir().map_err(|e| format!("data_dir error: {e}"))?;
    if let Ok(resp) = send_daemon_request(&dir, &DaemonRequest::RunGc, 10_000) {
        if resp.ok {
            println!("{}", resp.message);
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
        "gc complete: expired_rev={}, expired_cmd={}, quota_evicted={}, blobs_deleted={}, bytes_after={}",
        rep.expired_revisions,
        rep.expired_commands,
        rep.quota_evicted_revisions,
        rep.deleted_blobs,
        rep.total_bytes_after
    );
    Ok(())
}
