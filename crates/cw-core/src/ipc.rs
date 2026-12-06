use std::path::Path;

use serde::{Deserialize, Serialize};

/// Computes the deterministic pipe/socket identifier for `data_dir`.
///
/// Format: `chronoweave-v1-<16 hex chars of BLAKE3(normalized data_dir)>`.
pub fn pipe_short_name(data_dir: &Path) -> String {
    let resolved = dunce::canonicalize(data_dir).unwrap_or_else(|_| data_dir.to_path_buf());
    let raw = resolved.to_string_lossy();
    let norm = if cfg!(windows) {
        raw.to_lowercase()
    } else {
        raw.into_owned()
    };
    let hash = blake3::hash(norm.as_bytes()).to_hex().to_string();
    #[cfg(windows)]
    {
        format!(r"LOCAL\chronoweave-v1-{}", &hash[..16])
    }
    #[cfg(not(windows))]
    {
        format!("chronoweave-v1-{}", &hash[..16])
    }
}

#[cfg(not(windows))]
fn unix_uid_suffix(data_dir: &Path) -> String {
    use std::os::unix::fs::MetadataExt;

    if let Some(uid) = std::env::var_os("HOME")
        .and_then(|h| std::fs::metadata(h).ok())
        .map(|m| m.uid())
        .or_else(|| std::fs::metadata(data_dir).ok().map(|m| m.uid()))
    {
        uid.to_string()
    } else {
        "u".to_string()
    }
}

/// Returns the full OS endpoint path for `chronoweave-daemon` IPC.
pub fn pipe_full_path(data_dir: &Path) -> String {
    let short = pipe_short_name(data_dir);
    #[cfg(windows)]
    {
        format!(r"\\.\pipe\{short}")
    }
    #[cfg(not(windows))]
    {
        let cand = data_dir.join(format!("{short}.sock"));
        if cand.to_string_lossy().len() <= 100 {
            return cand.to_string_lossy().into_owned();
        }
        let short_cw = data_dir.join("cw.sock");
        if short_cw.to_string_lossy().len() <= 100 {
            return short_cw.to_string_lossy().into_owned();
        }
        let hash12 = short
            .strip_prefix("chronoweave-v1-")
            .map(|s| &s[..s.len().min(12)])
            .unwrap_or("cw");
        let uid = unix_uid_suffix(data_dir);
        let dir_name = format!("cw-{uid}-{hash12}");
        let tmp_cand = std::env::temp_dir().join(&dir_name).join("cw.sock");
        if tmp_cand.to_string_lossy().len() <= 100 {
            tmp_cand.to_string_lossy().into_owned()
        } else {
            format!("/tmp/{dir_name}/cw.sock")
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum DaemonRequest {
    Ping,
    Status,
    Stop,
    Flush {
        #[serde(default)]
        workspace: Option<String>,
    },
    Reconcile {
        workspace: String,
    },
    RunGc,
    ShellCmdStart {
        cwd: String,
        command: String,
        #[serde(default)]
        shell_session_id: Option<String>,
        #[serde(default)]
        started_at: Option<i64>,
    },
    ShellCmdEnd {
        cwd: String,
        command: String,
        #[serde(default)]
        source: Option<String>,
        #[serde(default)]
        shell_session_id: Option<String>,
        #[serde(default)]
        exit_code: Option<i32>,
        #[serde(default)]
        ok: Option<bool>,
        #[serde(default)]
        started_at: Option<i64>,
        #[serde(default)]
        ended_at: Option<i64>,
        #[serde(default)]
        duration_ms: Option<i64>,
        #[serde(default)]
        output: Option<String>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DaemonResponse {
    pub ok: bool,
    pub message: String,
    #[serde(default)]
    pub pid: Option<u32>,
    #[serde(default)]
    pub watched_workspaces: Option<usize>,
    #[serde(default)]
    pub uptime_secs: Option<u64>,
    #[serde(default)]
    pub version: Option<String>,
}

#[cfg(all(test, unix))]
mod tests {
    use std::path::PathBuf;

    use super::pipe_full_path;

    #[test]
    fn deep_data_dir_falls_back_within_sun_path_limit() {
        let deep = PathBuf::from(format!("/tmp/{}/cw-data", "nested_dir_segment/".repeat(6)));
        let sock = pipe_full_path(&deep);
        assert!(
            sock.len() <= 100,
            "socket path exceeded 100 bytes ({}): {sock}",
            sock.len()
        );
        assert!(sock.ends_with("/cw.sock"), "unexpected fallback path: {sock}");
        assert_eq!(sock, pipe_full_path(&deep), "fallback socket path must be deterministic");
    }
}
