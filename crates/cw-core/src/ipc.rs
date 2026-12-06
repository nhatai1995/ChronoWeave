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
        if cand.to_string_lossy().len() > 100 {
            data_dir
                .join("cw.sock")
                .to_string_lossy()
                .into_owned()
        } else {
            cand.to_string_lossy().into_owned()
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
