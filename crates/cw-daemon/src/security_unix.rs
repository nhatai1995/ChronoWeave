use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use cw_core::ipc::{DaemonRequest, DaemonResponse};

#[derive(Debug)]
pub struct SingletonLock {
    _file: File,
}

fn is_same_dir(a: &Path, b: &Path) -> bool {
    if let (Ok(ca), Ok(cb)) = (fs::canonicalize(a), fs::canonicalize(b)) {
        return ca == cb;
    }
    a.components().eq(b.components())
}

/// Ensures `dir` exists and restricts its permissions to `0700` (owner-only),
/// avoiding modifying permissions on an existing `$HOME` directory.
pub fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    let home = std::env::var_os("HOME");
    ensure_private_dir_with_home(dir, home.as_deref().map(Path::new))
}

pub fn ensure_private_dir_with_home(dir: &Path, home: Option<&Path>) -> io::Result<()> {
    let existed = match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("refusing symlink directory {}", dir.display()),
                ));
            }
            true
        }
        Err(_) => false,
    };
    fs::create_dir_all(dir)?;
    let is_home_root = home.is_some_and(|h| is_same_dir(h, dir));
    if !existed || !is_home_root {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Probes the Unix domain socket with `DaemonRequest::Ping` using short timeouts.
pub fn probe_unix_socket_ping(pipe_path: &str) -> bool {
    let Ok(mut stream) = UnixStream::connect(pipe_path) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(150)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(150)));
    let Ok(mut payload) = serde_json::to_string(&DaemonRequest::Ping) else {
        return false;
    };
    payload.push('\n');
    if stream.write_all(payload.as_bytes()).is_err() || stream.flush().is_err() {
        return false;
    }
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() {
        return false;
    }
    serde_json::from_str::<DaemonResponse>(line.trim())
        .map(|r| r.ok)
        .unwrap_or(false)
}

/// Acquires an exclusive advisory `flock` on `<data_dir>/daemon.lock` (`0600`) to guarantee a
/// single daemon instance per `data_dir` on Unix (Linux/macOS).
pub fn acquire_singleton_lock(data_dir: &Path, pipe_path: &str) -> io::Result<SingletonLock> {
    ensure_private_dir(data_dir)?;
    let lock_path = data_dir.join("daemon.lock");

    if let Ok(meta) = fs::symlink_metadata(&lock_path) {
        if meta.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("refusing symlink daemon.lock at {}", lock_path.display()),
            ));
        }
    }

    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&lock_path)?;
    let _ = fs::set_permissions(&lock_path, fs::Permissions::from_mode(0o600));

    let deadline = Instant::now() + Duration::from_millis(400);
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(SingletonLock { _file: file }),
            Err(TryLockError::WouldBlock) => {
                if probe_unix_socket_ping(pipe_path) {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        "daemon singleton lock and Unix socket are already active",
                    ));
                }
                if Instant::now() >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!(
                            "daemon.lock at {} is held by another process without a responsive daemon socket",
                            lock_path.display()
                        ),
                    ));
                }
                thread::sleep(Duration::from_millis(25));
            }
            Err(TryLockError::Error(e)) => return Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    use super::ensure_private_dir_with_home;
    use tempfile::TempDir;

    #[test]
    fn ensure_private_dir_normalizes_trailing_slash_on_home() {
        let tmp = TempDir::new().unwrap();
        let home_dir = tmp.path().join("fake_home");
        fs::create_dir_all(&home_dir).unwrap();
        fs::set_permissions(&home_dir, fs::Permissions::from_mode(0o755)).unwrap();

        let home_with_slash = PathBuf::from(format!("{}/", home_dir.display()));
        ensure_private_dir_with_home(&home_dir, Some(&home_with_slash)).unwrap();
        let home_mode = fs::metadata(&home_dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(home_mode, 0o755, "N6: must not chmod 0700 on $HOME with trailing slash");

        let sub_dir = home_dir.join(".chronoweave");
        ensure_private_dir_with_home(&sub_dir, Some(&home_with_slash)).unwrap();
        let sub_mode = fs::metadata(&sub_dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(sub_mode, 0o700, "data subdir should be restricted to 0700");
    }
}
