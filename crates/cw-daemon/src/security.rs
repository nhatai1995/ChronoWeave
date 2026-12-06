use std::ffi::c_void;
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::ptr;
use std::thread;
use std::time::{Duration, Instant};

use cw_core::ipc::{DaemonRequest, DaemonResponse};
use windows_sys::Win32::Foundation::{
    CloseHandle, LocalFree, ERROR_INSUFFICIENT_BUFFER, HANDLE, HLOCAL,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSecurityDescriptorToStringSecurityDescriptorW, ConvertSidToStringSidW,
    ConvertStringSecurityDescriptorToSecurityDescriptorW, GetNamedSecurityInfoW, SDDL_REVISION_1,
    SE_FILE_OBJECT, SE_KERNEL_OBJECT,
};
use windows_sys::Win32::Security::{
    EqualSid, GetTokenInformation, TokenAppContainerSid, TokenElevation, TokenUser,
    DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
    SECURITY_ATTRIBUTES, TOKEN_APPCONTAINER_INFORMATION, TOKEN_ELEVATION, TOKEN_QUERY, TOKEN_USER,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT, SECURITY_IDENTIFICATION,
    SECURITY_SQOS_PRESENT,
};
use windows_sys::Win32::System::Pipes::{GetNamedPipeServerProcessId, WaitNamedPipeW};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
};

/// Returns the Windows SID string (e.g. `S-1-5-21-...`) of the current process user.
pub fn current_user_sid_string() -> io::Result<String> {
    let (user_sid, _) = current_user_and_appcontainer_sids()?;
    Ok(user_sid)
}

fn current_user_and_appcontainer_sids() -> io::Result<(String, Option<String>)> {
    let mut token: HANDLE = ptr::null_mut();
    let ok = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }

    struct TokenGuard(HANDLE);
    impl Drop for TokenGuard {
        fn drop(&mut self) {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
    let _guard = TokenGuard(token);

    let mut needed = 0u32;
    let first = unsafe { GetTokenInformation(token, TokenUser, ptr::null_mut(), 0, &mut needed) };
    if first == 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32) {
            return Err(err);
        }
    }
    if needed == 0 {
        return Err(io::Error::other("GetTokenInformation returned zero size"));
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
        return Err(io::Error::last_os_error());
    }

    let token_user = unsafe { &*(buf.as_ptr().cast::<TOKEN_USER>()) };
    let user_sid = unsafe { sid_to_string(token_user.User.Sid) }?;

    let app_container_sid = query_appcontainer_sid_string(token);
    Ok((user_sid, app_container_sid))
}

fn query_appcontainer_sid_string(token: HANDLE) -> Option<String> {
    let mut needed = 0u32;
    let _ = unsafe {
        GetTokenInformation(
            token,
            TokenAppContainerSid,
            ptr::null_mut(),
            0,
            &mut needed,
        )
    };
    if needed < std::mem::size_of::<TOKEN_APPCONTAINER_INFORMATION>() as u32 {
        return None;
    }
    let mut buf = vec![0u64; (needed as usize).div_ceil(std::mem::size_of::<u64>())];
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenAppContainerSid,
            buf.as_mut_ptr().cast::<c_void>(),
            needed,
            &mut needed,
        )
    };
    if ok == 0 {
        return None;
    }
    let info = unsafe { &*(buf.as_ptr().cast::<TOKEN_APPCONTAINER_INFORMATION>()) };
    if info.TokenAppContainer.is_null() {
        return None;
    }
    unsafe { sid_to_string(info.TokenAppContainer) }.ok()
}

unsafe fn sid_to_string(psid: windows_sys::Win32::Security::PSID) -> io::Result<String> {
    let mut wide_sid: *mut u16 = ptr::null_mut();
    let ok = ConvertSidToStringSidW(psid, &mut wide_sid);
    if ok == 0 || wide_sid.is_null() {
        return Err(io::Error::last_os_error());
    }
    let sid = utf16_ptr_to_string(wide_sid);
    LocalFree(wide_sid.cast::<c_void>() as HLOCAL);
    Ok(sid)
}

/// Returns `true` when the current process runs with an elevated (Administrator) UAC token.
pub fn is_process_elevated() -> io::Result<bool> {
    let mut token: HANDLE = ptr::null_mut();
    let ok = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }

    struct TokenGuard(HANDLE);
    impl Drop for TokenGuard {
        fn drop(&mut self) {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
    let _guard = TokenGuard(token);

    let mut elev = TOKEN_ELEVATION { TokenIsElevated: 0 };
    let mut ret_len = 0u32;
    let ok2 = unsafe {
        GetTokenInformation(
            token,
            TokenElevation,
            (&mut elev as *mut TOKEN_ELEVATION).cast::<c_void>(),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret_len,
        )
    };
    if ok2 == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(elev.TokenIsElevated != 0)
}

/// Owned Windows `SECURITY_DESCRIPTOR` + `SECURITY_ATTRIBUTES` restricting owner and access
/// exclusively to the current user SID (`O:<SID>D:P(A;;GA;;;<USER_SID>)`).
pub struct UserOnlySecurityDescriptor {
    sd_ptr: PSECURITY_DESCRIPTOR,
    attrs: SECURITY_ATTRIBUTES,
    pub sid: String,
    pub sddl: String,
}

impl UserOnlySecurityDescriptor {
    pub fn new() -> io::Result<Self> {
        let (sid, ac_sid) = current_user_and_appcontainer_sids()?;
        let sddl = match ac_sid {
            Some(ac) => format!("O:{sid}D:P(A;;GA;;;{sid})(A;;GA;;;{ac})"),
            None => format!("O:{sid}D:P(A;;GA;;;{sid})"),
        };
        let wide = to_wide_null(&sddl);
        let mut sd_ptr: PSECURITY_DESCRIPTOR = ptr::null_mut();
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                wide.as_ptr(),
                SDDL_REVISION_1,
                &mut sd_ptr,
                ptr::null_mut(),
            )
        };
        if ok == 0 || sd_ptr.is_null() {
            return Err(io::Error::last_os_error());
        }
        let attrs = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd_ptr,
            bInheritHandle: 0,
        };
        Ok(Self {
            sd_ptr,
            attrs,
            sid,
            sddl,
        })
    }

    pub fn as_security_attributes_mut_ptr(&mut self) -> *mut c_void {
        (&mut self.attrs as *mut SECURITY_ATTRIBUTES).cast::<c_void>()
    }
}

impl Drop for UserOnlySecurityDescriptor {
    fn drop(&mut self) {
        if !self.sd_ptr.is_null() {
            unsafe {
                LocalFree(self.sd_ptr as HLOCAL);
            }
            self.sd_ptr = ptr::null_mut();
        }
    }
}

/// Queries the active DACL SDDL string for an existing Windows Named Pipe path.
pub fn query_pipe_sddl_for_path(pipe_path: &str) -> io::Result<String> {
    let wide_path = to_wide_null(pipe_path);
    let mut sd_ptr: PSECURITY_DESCRIPTOR = ptr::null_mut();

    let info_flags = OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;
    let mut status = unsafe {
        GetNamedSecurityInfoW(
            wide_path.as_ptr(),
            SE_FILE_OBJECT,
            info_flags,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            &mut sd_ptr,
        )
    };
    if status != 0 {
        status = unsafe {
            GetNamedSecurityInfoW(
                wide_path.as_ptr(),
                SE_KERNEL_OBJECT,
                info_flags,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                &mut sd_ptr,
            )
        };
    }
    if status != 0 || sd_ptr.is_null() {
        return Err(io::Error::from_raw_os_error(status as i32));
    }

    struct SdGuard(PSECURITY_DESCRIPTOR);
    impl Drop for SdGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    LocalFree(self.0 as HLOCAL);
                }
            }
        }
    }
    let _sd_guard = SdGuard(sd_ptr);

    let mut sddl_ptr: *mut u16 = ptr::null_mut();
    let ok = unsafe {
        ConvertSecurityDescriptorToStringSecurityDescriptorW(
            sd_ptr,
            SDDL_REVISION_1,
            info_flags,
            &mut sddl_ptr,
            ptr::null_mut(),
        )
    };
    if ok == 0 || sddl_ptr.is_null() {
        return Err(io::Error::last_os_error());
    }
    let sddl = unsafe { utf16_ptr_to_string(sddl_ptr) };
    unsafe {
        LocalFree(sddl_ptr.cast::<c_void>() as HLOCAL);
    }
    Ok(sddl)
}

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Thread-agnostic process-lifetime singleton lock held until SQLite WAL shutdown completes (`R1`).
/// Backed by an exclusive Windows file share handle (`share_mode(0)`), which releases cleanly on drop
/// from any thread and automatically on process crash.
#[derive(Debug)]
pub struct SingletonLock(#[allow(dead_code)] File);

/// Acquires an exclusive lockfile at `<data_dir>/daemon.lock`, retrying transient AV/indexer
/// sharing violations (code 32) up to ~1s with exponential backoff and checking `pipe_path`
/// before returning `AlreadyExists` (`F5`/`A8`). Rejects reparse points on the lockfile path.
pub fn acquire_singleton_lock(data_dir: &Path, pipe_path: &str) -> io::Result<SingletonLock> {
    std::fs::create_dir_all(data_dir)?;
    let lock_path = data_dir.join("daemon.lock");

    // 50 + 100 + 150 + 200 + 250 + 250 = 1000 ms retry window for transient AV/indexer locks (A8).
    const RETRY_DELAYS_MS: &[u64] = &[50, 100, 150, 200, 250, 250];
    let mut attempt = 0usize;
    loop {
        match OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .share_mode(0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&lock_path)
        {
            Ok(file) => {
                let attrs = file.metadata()?.file_attributes();
                if attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "refusing reparse point as chronoweave-daemon singleton lock at {}",
                            lock_path.display()
                        ),
                    ));
                }
                return Ok(SingletonLock(file));
            }
            Err(e) if e.raw_os_error() == Some(32) => {
                if attempt == 2 {
                    match probe_daemon_pipe_ping(pipe_path) {
                        Ok(true) => {
                            return Err(io::Error::new(
                                io::ErrorKind::AlreadyExists,
                                format!(
                                    "chronoweave-daemon singleton lock already held at {} and daemon responded on {pipe_path}",
                                    lock_path.display()
                                ),
                            ));
                        }
                        Err(pe)
                            if pe.kind() == io::ErrorKind::PermissionDenied
                                || pe.raw_os_error() == Some(5) =>
                        {
                            return Err(io::Error::new(
                                io::ErrorKind::PermissionDenied,
                                format!("daemon pipe access denied at {pipe_path}: {pe}"),
                            ));
                        }
                        Ok(false) | Err(_) => {}
                    }
                }
                if let Some(&delay_ms) = RETRY_DELAYS_MS.get(attempt) {
                    attempt += 1;
                    thread::sleep(Duration::from_millis(delay_ms));
                    continue;
                }
                return match probe_daemon_pipe_ping(pipe_path) {
                    Ok(true) => Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        format!(
                            "chronoweave-daemon singleton lock already held at {} and daemon responded on {pipe_path}",
                            lock_path.display()
                        ),
                    )),
                    Err(pe)
                        if pe.kind() == io::ErrorKind::PermissionDenied
                            || pe.raw_os_error() == Some(5) =>
                    {
                        Err(io::Error::new(
                            io::ErrorKind::PermissionDenied,
                            format!("daemon pipe access denied at {pipe_path}: {pe}"),
                        ))
                    }
                    Ok(false) => Err(io::Error::other(format!(
                        "daemon.lock at {} is held by another process (sharing violation), and pipe {pipe_path} did not return ok pong",
                        lock_path.display()
                    ))),
                    Err(pe) => Err(io::Error::other(format!(
                        "daemon.lock at {} is held by another process (sharing violation), but no chronoweave-daemon responded at {pipe_path}: {pe}",
                        lock_path.display()
                    ))),
                };
            }
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied || e.raw_os_error() == Some(5) => {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "chronoweave-daemon singleton lock access denied at {}: {e}",
                        lock_path.display()
                    ),
                ));
            }
            Err(e) => return Err(e),
        }
    }
}

fn open_pipe_client_with_wait(pipe_path: &str, max_wait_ms: u32) -> io::Result<File> {
    let wide_pipe = to_wide_null(pipe_path);
    let deadline = Instant::now() + Duration::from_millis(u64::from(max_wait_ms));
    loop {
        match OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION)
            .open(pipe_path)
        {
            Ok(file) => return Ok(file),
            Err(e) if e.raw_os_error() == Some(231) => {
                // ERROR_PIPE_BUSY: wait briefly for a free server pipe instance.
                if Instant::now() >= deadline {
                    return Err(e);
                }
                let _ = unsafe { WaitNamedPipeW(wide_pipe.as_ptr(), 100) };
                if Instant::now() >= deadline {
                    return Err(e);
                }
            }
            Err(e) => return Err(e),
        }
    }
}

/// Probes an existing named pipe as a client (`SECURITY_IDENTIFICATION`) to verify whether
/// its server process runs under the current user SID (distinguishing same-user running daemon
/// from cross-principal pipe squatting under `ERROR_ACCESS_DENIED`).
pub fn is_pipe_owned_by_current_user(pipe_path: &str) -> io::Result<bool> {
    let file = open_pipe_client_with_wait(pipe_path, 300)?;
    verify_pipe_handle_same_user(file.as_raw_handle() as _)
}

/// Pings an existing daemon named pipe with a bounded 1 s timeout (`N2`) after confirming
/// its server runs under the current user SID.
pub fn probe_daemon_pipe_ping(pipe_path: &str) -> io::Result<bool> {
    let pipe_owned = pipe_path.to_string();
    let (tx, rx) = std::sync::mpsc::sync_channel::<io::Result<bool>>(1);
    thread::spawn(move || {
        let res = probe_daemon_pipe_ping_blocking(&pipe_owned);
        let _ = tx.send(res);
    });
    match rx.recv_timeout(Duration::from_millis(1000)) {
        Ok(res) => res,
        Err(_) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!("timed out waiting for daemon pipe ping reply at {pipe_path}"),
        )),
    }
}

fn probe_daemon_pipe_ping_blocking(pipe_path: &str) -> io::Result<bool> {
    let mut attempts = 0usize;
    let mut file = loop {
        match open_pipe_client_with_wait(pipe_path, 300) {
            Ok(f) => break f,
            Err(e)
                if (e.kind() == io::ErrorKind::NotFound || e.raw_os_error() == Some(2))
                    && attempts < 2 =>
            {
                attempts += 1;
                thread::sleep(Duration::from_millis(25));
            }
            Err(e) => return Err(e),
        }
    };

    if !verify_pipe_handle_same_user(file.as_raw_handle() as _)? {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("named pipe {pipe_path} is owned by another user"),
        ));
    }

    let mut payload = serde_json::to_string(&DaemonRequest::Ping)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    payload.push('\n');
    file.write_all(payload.as_bytes())?;
    file.flush()?;
    let mut reader = BufReader::new(file);
    let mut line = String::new();
    let n = reader.read_line(&mut line)?;
    if n == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "daemon pipe closed without ping reply",
        ));
    }
    let resp: DaemonResponse = serde_json::from_str(line.trim())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    Ok(resp.ok)
}

fn verify_pipe_handle_same_user(pipe_handle: HANDLE) -> io::Result<bool> {
    let mut server_pid = 0u32;
    let ok_pid = unsafe { GetNamedPipeServerProcessId(pipe_handle, &mut server_pid) };
    if ok_pid == 0 || server_pid == 0 {
        return Err(io::Error::last_os_error());
    }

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

    let srv_proc = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, server_pid) };
    if srv_proc.is_null() {
        return Err(io::Error::last_os_error());
    }
    let _proc_guard = HandleGuard(srv_proc);

    let mut srv_tok: HANDLE = ptr::null_mut();
    if unsafe { OpenProcessToken(srv_proc, TOKEN_QUERY, &mut srv_tok) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let _srv_tok_guard = HandleGuard(srv_tok);

    let mut my_tok: HANDLE = ptr::null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut my_tok) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let _my_tok_guard = HandleGuard(my_tok);

    fn read_token_user(tok: HANDLE) -> io::Result<Vec<u64>> {
        let mut needed = 0u32;
        let ok1 = unsafe { GetTokenInformation(tok, TokenUser, ptr::null_mut(), 0, &mut needed) };
        if ok1 == 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32) {
                return Err(err);
            }
        }
        if needed == 0 {
            return Err(io::Error::other("empty TokenUser"));
        }
        let mut buf = vec![0u64; (needed as usize).div_ceil(std::mem::size_of::<u64>())];
        if unsafe {
            GetTokenInformation(
                tok,
                TokenUser,
                buf.as_mut_ptr().cast::<c_void>(),
                needed,
                &mut needed,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(buf)
    }

    let srv_buf = read_token_user(srv_tok)?;
    let my_buf = read_token_user(my_tok)?;
    let srv_user = unsafe { &*(srv_buf.as_ptr().cast::<TOKEN_USER>()) };
    let my_user = unsafe { &*(my_buf.as_ptr().cast::<TOKEN_USER>()) };
    Ok(unsafe { EqualSid(srv_user.User.Sid, my_user.User.Sid) } != 0)
}

unsafe fn utf16_ptr_to_string(ptr: *const u16) -> String {
    let mut len = 0usize;
    while *ptr.add(len) != 0 {
        len += 1;
    }
    String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len))
}
