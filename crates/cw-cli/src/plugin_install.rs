use std::path::{Path, PathBuf};

use serde_json::json;

use crate::install::{resolve_cw_exe_command, write_atomic_with_backup};
use crate::mcp_install::find_mcp_exe_absolute;

const PLUGIN_JSON: &str = include_str!("../../../plugin/chronoweave/plugin.json");
const PLUGIN_README: &str = include_str!("../../../plugin/chronoweave/README.md");
const PLUGIN_RULES_AGENTS: &str = include_str!("../../../plugin/chronoweave/rules/AGENTS.md");
const PLUGIN_SKILL_MD: &str =
    include_str!("../../../plugin/chronoweave/skills/chronoweave-context/SKILL.md");

const AGY_PLUGIN_MATCHER: &str = "edit_file|write_file|write_to_file|replace_file_content|multi_replace_file_content|run_command|edit|Edit|Write|MultiEdit|Bash";

pub fn install_plugin(
    target_dir: Option<&Path>,
    dry_run: bool,
    allow_bare_mcp: bool,
) -> Result<(), String> {
    let dest = match target_dir {
        Some(dir) => dir.to_path_buf(),
        None => default_plugin_target_dir()?,
    };

    let cw_cmd = resolve_cw_exe_command(false)?;
    let (mcp_cmd, mcp_is_abs) = match find_mcp_exe_absolute() {
        Some(abs) => (abs.to_string_lossy().into_owned(), true),
        None if allow_bare_mcp => {
            eprintln!(
                "WARNING: could not resolve absolute path for chronoweave-mcp; falling back to bare `chronoweave-mcp` on PATH."
            );
            ("chronoweave-mcp".to_string(), false)
        }
        None => {
            return Err(
                "cannot resolve absolute path for `chronoweave-mcp`; build/install chronoweave-mcp alongside `cw` (or on PATH), or pass `--allow-bare-mcp`"
                    .to_string(),
            );
        }
    };

    let hooks_val = json!({
        "chronoweave": {
            "SessionStart": [{
                "type": "command",
                "command": format!("{cw_cmd} hook antigravity SessionStart"),
                "timeout": 5
            }],
            "PreToolUse": [{
                "matcher": AGY_PLUGIN_MATCHER,
                "hooks": [{
                    "type": "command",
                    "command": format!("{cw_cmd} hook antigravity PreToolUse"),
                    "timeout": 5
                }]
            }],
            "PostToolUse": [{
                "matcher": AGY_PLUGIN_MATCHER,
                "hooks": [{
                    "type": "command",
                    "command": format!("{cw_cmd} hook antigravity PostToolUse"),
                    "timeout": 5
                }]
            }],
            "Stop": [{
                "type": "command",
                "command": format!("{cw_cmd} hook antigravity Stop"),
                "timeout": 5
            }]
        }
    });

    let mcp_val = json!({
        "mcpServers": {
            "chronoweave": {
                "command": mcp_cmd,
                "args": []
            }
        }
    });

    let hooks_str =
        format!("{}\n", serde_json::to_string_pretty(&hooks_val).map_err(|e| e.to_string())?);
    let mcp_str =
        format!("{}\n", serde_json::to_string_pretty(&mcp_val).map_err(|e| e.to_string())?);

    if dry_run {
        println!("[dry-run] Target plugin dir: {}", dest.display());
        println!("--- hooks.json ---\n{hooks_str}--- mcp_config.json ---\n{mcp_str}");
        return Ok(());
    }

    let files: &[(&str, &str)] = &[
        ("plugin.json", PLUGIN_JSON),
        ("README.md", PLUGIN_README),
        ("hooks.json", &hooks_str),
        ("mcp_config.json", &mcp_str),
        ("rules/AGENTS.md", PLUGIN_RULES_AGENTS),
        ("skills/chronoweave-context/SKILL.md", PLUGIN_SKILL_MD),
    ];

    for (rel, content) in files {
        let target_file = dest.join(rel);
        write_atomic_with_backup(&target_file, content.as_bytes())?;
    }

    if mcp_is_abs {
        println!(
            "Installed ChronoWeave Antigravity plugin (absolute binary paths) into {}",
            dest.display()
        );
    } else {
        println!(
            "Installed ChronoWeave Antigravity plugin (WARNING: bare `chronoweave-mcp` command) into {}",
            dest.display()
        );
    }
    Ok(())
}

fn default_plugin_target_dir() -> Result<PathBuf, String> {
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .ok_or_else(|| "could not determine home directory".to_string())?;
    Ok(home
        .join(".gemini")
        .join("config")
        .join("plugins")
        .join("chronoweave"))
}
