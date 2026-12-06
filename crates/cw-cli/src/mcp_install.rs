use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

use crate::common::resolve_workspace_root;
use crate::install::{ensure_object_field, read_json_object, write_atomic_with_backup};

pub fn install_mcp(
    client: &str,
    dry_run: bool,
    global: bool,
    workspace: Option<&Path>,
    allow_bare_mcp: bool,
) -> Result<(), String> {
    let client_low = client.to_ascii_lowercase();
    let mcp_cmd = match find_mcp_exe_absolute() {
        Some(abs) => abs.to_string_lossy().into_owned(),
        None if allow_bare_mcp => {
            eprintln!(
                "WARNING: could not resolve absolute path for chronoweave-mcp; falling back to bare `chronoweave-mcp` on PATH."
            );
            "chronoweave-mcp".to_string()
        }
        None => {
            return Err(
                "cannot resolve absolute path for `chronoweave-mcp`; build/install chronoweave-mcp alongside `cw` (or on an absolute PATH entry), or pass `--allow-bare-mcp`"
                    .to_string(),
            );
        }
    };
    let explicit_ws = workspace
        .map(|w| resolve_workspace_root(Some(w)))
        .transpose()
        .map_err(|e| format!("workspace error: {e}"))?;

    let args: Vec<String> = match client_low.as_str() {
        "antigravity" | "generic-json" => match explicit_ws {
            Some(ref root) => vec!["--workspace".to_string(), root_string(root)],
            None => Vec::new(),
        },
        "claude-code" | "cursor" => {
            if let Some(ref root) = explicit_ws {
                vec!["--workspace".to_string(), root_string(root)]
            } else if !global {
                let root =
                    resolve_workspace_root(None).map_err(|e| format!("workspace error: {e}"))?;
                vec!["--workspace".to_string(), root_string(&root)]
            } else {
                Vec::new()
            }
        }
        _ => {
            return Err(format!(
                "unsupported mcp client `{client}` (supported: antigravity, claude-code, cursor, generic-json)"
            ));
        }
    };

    let server_entry = json!({
        "command": mcp_cmd,
        "args": args
    });

    if client_low == "generic-json" {
        let snippet = json!({
            "mcpServers": {
                "chronoweave": server_entry
            }
        });
        let pretty = serde_json::to_string_pretty(&snippet).map_err(|e| e.to_string())?;
        println!("{pretty}");
        return Ok(());
    }

    let target = resolve_mcp_target_path(&client_low, global, workspace)?;
    let mut root: Map<String, Value> = read_json_object(&target)?;
    let servers = ensure_object_field(&mut root, "mcpServers");
    servers.insert("chronoweave".to_string(), server_entry);

    let pretty = serde_json::to_string_pretty(&Value::Object(root)).map_err(|e| e.to_string())?;
    if dry_run {
        println!("[dry-run] Target: {}", target.display());
        println!("{pretty}");
        return Ok(());
    }

    write_atomic_with_backup(&target, format!("{pretty}\n").as_bytes())?;
    println!("Installed ChronoWeave MCP server into {}", target.display());
    Ok(())
}

fn resolve_mcp_target_path(
    client_low: &str,
    global: bool,
    workspace: Option<&Path>,
) -> Result<PathBuf, String> {
    match client_low {
        "antigravity" => Ok(user_home_dir()?.join(".gemini").join("config").join("mcp_config.json")),
        "claude-code" => {
            if global {
                Ok(user_home_dir()?.join(".claude.json"))
            } else {
                let root = resolve_workspace_root(workspace)
                    .map_err(|e| format!("workspace error: {e}"))?;
                Ok(root.join(".mcp.json"))
            }
        }
        "cursor" => {
            if global {
                Ok(user_home_dir()?.join(".cursor").join("mcp.json"))
            } else {
                let root = resolve_workspace_root(workspace)
                    .map_err(|e| format!("workspace error: {e}"))?;
                Ok(root.join(".cursor").join("mcp.json"))
            }
        }
        _ => unreachable!(),
    }
}

fn user_home_dir() -> Result<PathBuf, String> {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .ok_or_else(|| "could not determine home directory".to_string())
}

pub(crate) fn find_mcp_exe_absolute() -> Option<PathBuf> {
    let bin_name = if cfg!(windows) {
        "chronoweave-mcp.exe"
    } else {
        "chronoweave-mcp"
    };
    if let Ok(cur) = std::env::current_exe() {
        if let Some(dir) = cur.parent() {
            let sibling = dir.join(bin_name);
            if sibling.is_file() {
                let abs = dunce::canonicalize(&sibling).unwrap_or(sibling);
                if abs.is_absolute() {
                    return Some(dunce::simplified(&abs).to_path_buf());
                }
            }
            if dir.file_name().is_some_and(|n| n == "deps") {
                if let Some(up) = dir.parent() {
                    let parent_bin = up.join(bin_name);
                    if parent_bin.is_file() {
                        let abs = dunce::canonicalize(&parent_bin).unwrap_or(parent_bin);
                        if abs.is_absolute() {
                            return Some(dunce::simplified(&abs).to_path_buf());
                        }
                    }
                }
            }
        }
    }
    if let Some(path_env) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_env) {
            if dir.as_os_str().is_empty() || !dir.is_absolute() {
                continue;
            }
            let cand = dir.join(bin_name);
            if cand.is_file() {
                let abs = dunce::canonicalize(&cand).unwrap_or(cand);
                if abs.is_absolute() {
                    return Some(dunce::simplified(&abs).to_path_buf());
                }
            }
        }
    }
    None
}

fn root_string(path: &Path) -> String {
    dunce::simplified(path).to_string_lossy().into_owned()
}
