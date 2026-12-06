use std::fs;
use std::path::{Path, PathBuf};

use cw_core::config::{data_dir, CliOverrides, CwConfig};

use crate::daemon_ctl::spawn_daemon_hidden;
use crate::install::write_atomic_with_backup;
use crate::setup_ps::{
    cmd_setup as cmd_setup_powershell, remove_marked_block, upsert_marked_block, PS_MARKER_END,
    PS_MARKER_START,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnixShell {
    Bash,
    Zsh,
    Fish,
}

impl UnixShell {
    pub fn as_str(self) -> &'static str {
        match self {
            UnixShell::Bash => "bash",
            UnixShell::Zsh => "zsh",
            UnixShell::Fish => "fish",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "bash" => Some(UnixShell::Bash),
            "zsh" => Some(UnixShell::Zsh),
            "fish" => Some(UnixShell::Fish),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetupShell {
    PowerShell,
    Bash,
    Zsh,
    Fish,
}

pub fn resolve_setup_shell(
    shell_arg: &str,
    profile_override: Option<&Path>,
) -> Result<SetupShell, String> {
    match shell_arg.trim().to_ascii_lowercase().as_str() {
        "powershell" | "pwsh" => Ok(SetupShell::PowerShell),
        "bash" => Ok(SetupShell::Bash),
        "zsh" => Ok(SetupShell::Zsh),
        "fish" => Ok(SetupShell::Fish),
        "auto" | "" => {
            if let Some(p) = profile_override {
                let name = p
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if name.ends_with(".ps1") {
                    return Ok(SetupShell::PowerShell);
                }
                if name.ends_with(".fish") || p.to_string_lossy().to_ascii_lowercase().contains("fish") {
                    return Ok(SetupShell::Fish);
                }
                if name.contains("zsh") {
                    return Ok(SetupShell::Zsh);
                }
                if name.contains("bash") || name == ".profile" {
                    return Ok(SetupShell::Bash);
                }
            }
            if cfg!(windows) {
                Ok(SetupShell::PowerShell)
            } else {
                let env_shell = std::env::var("SHELL").unwrap_or_default();
                let bin = Path::new(&env_shell)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if bin.contains("zsh") {
                    Ok(SetupShell::Zsh)
                } else if bin.contains("fish") {
                    Ok(SetupShell::Fish)
                } else {
                    Ok(SetupShell::Bash)
                }
            }
        }
        other => Err(format!(
            "unsupported setup shell `{other}` (supported: auto, powershell, bash, zsh, fish)"
        )),
    }
}

pub fn cmd_setup_dispatch(
    shell_arg: &str,
    wrap_build: bool,
    dry_run: bool,
    profile_override: Option<&Path>,
    no_start_daemon: bool,
    overrides: &CliOverrides,
) -> Result<(), String> {
    match resolve_setup_shell(shell_arg, profile_override)? {
        SetupShell::PowerShell => cmd_setup_powershell(
            wrap_build,
            dry_run,
            profile_override,
            no_start_daemon,
            overrides,
        ),
        SetupShell::Bash => install_unix_shell_hooks(
            UnixShell::Bash,
            dry_run,
            profile_override,
            no_start_daemon,
            overrides,
        ),
        SetupShell::Zsh => install_unix_shell_hooks(
            UnixShell::Zsh,
            dry_run,
            profile_override,
            no_start_daemon,
            overrides,
        ),
        SetupShell::Fish => install_unix_shell_hooks(
            UnixShell::Fish,
            dry_run,
            profile_override,
            no_start_daemon,
            overrides,
        ),
    }
}

pub fn install_unix_shell_hooks(
    shell: UnixShell,
    dry_run: bool,
    profile_override: Option<&Path>,
    no_start_daemon: bool,
    overrides: &CliOverrides,
) -> Result<(), String> {
    let dir = data_dir().map_err(|e| format!("data_dir error: {e}"))?;
    let _cfg = CwConfig::load_default(overrides).map_err(|e| format!("config error: {e}"))?;

    let cw_exe = std::env::current_exe().map_err(|e| format!("current_exe failed: {e}"))?;
    let cw_bin = dunce::simplified(&cw_exe).to_string_lossy().into_owned();
    let snippet = build_unix_snippet(shell, &cw_bin);
    let profile_path = resolve_unix_profile_path(shell, profile_override)?;

    let existing = if profile_path.exists() {
        fs::read_to_string(&profile_path)
            .map_err(|e| format!("failed reading {}: {e}", profile_path.display()))?
    } else {
        String::new()
    };
    let updated = upsert_marked_block(&existing, &snippet);

    if dry_run {
        println!(
            "[dry-run] {} profile target: {}",
            shell.as_str(),
            profile_path.display()
        );
        println!("{updated}");
    } else {
        write_atomic_with_backup(&profile_path, updated.as_bytes())?;
        println!(
            "Installed ChronoWeave {} hook in {}.",
            shell.as_str(),
            profile_path.display()
        );
    }

    if !dry_run && !no_start_daemon {
        match spawn_daemon_hidden(&dir) {
            Ok(resp) => {
                println!(
                    "Started chronoweave-daemon (pid={}, watched_workspaces={}).",
                    resp.pid.unwrap_or(0),
                    resp.watched_workspaces.unwrap_or(0)
                );
            }
            Err(e) => {
                eprintln!("WARNING: could not auto-start chronoweave-daemon: {e}");
            }
        }
    }

    Ok(())
}

pub fn uninstall_unix_shell_hooks(
    shell: Option<UnixShell>,
    dry_run: bool,
    profile_override: Option<&Path>,
) -> Result<(), String> {
    let targets = match (shell, profile_override) {
        (_, Some(p)) => vec![(shell.unwrap_or(UnixShell::Bash), p.to_path_buf())],
        (Some(sh), None) => candidate_profiles_for_shell(sh)?
            .into_iter()
            .map(|p| (sh, p))
            .collect(),
        (None, None) => {
            let mut all = Vec::new();
            for sh in [UnixShell::Bash, UnixShell::Zsh, UnixShell::Fish] {
                for p in candidate_profiles_for_shell(sh)? {
                    all.push((sh, p));
                }
            }
            all
        }
    };

    for (sh, path) in targets {
        if !path.exists() {
            println!("No {} profile found at {}", sh.as_str(), path.display());
            continue;
        }
        let existing = fs::read_to_string(&path)
            .map_err(|e| format!("failed reading {}: {e}", path.display()))?;
        let stripped = remove_marked_block(&existing);
        if stripped == existing {
            println!("No ChronoWeave hook found in {}", path.display());
            continue;
        }
        if dry_run {
            println!(
                "[dry-run] Would remove ChronoWeave {} hook from {}",
                sh.as_str(),
                path.display()
            );
        } else {
            write_atomic_with_backup(&path, stripped.as_bytes())?;
            println!(
                "Removed ChronoWeave {} hook from {}",
                sh.as_str(),
                path.display()
            );
        }
    }

    Ok(())
}

#[cfg(not(windows))]
pub fn is_unix_shell_hook_installed() -> Vec<(UnixShell, PathBuf)> {
    let mut found = Vec::new();
    for sh in [UnixShell::Bash, UnixShell::Zsh, UnixShell::Fish] {
        let Ok(candidates) = candidate_profiles_for_shell(sh) else {
            continue;
        };
        for p in candidates {
            if let Ok(content) = fs::read_to_string(&p) {
                if content.contains(PS_MARKER_START) && content.contains(PS_MARKER_END) {
                    found.push((sh, p));
                    break;
                }
            }
        }
    }
    found
}

fn user_home_dir() -> Result<PathBuf, String> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .ok_or_else(|| "could not determine home directory".to_string())
}

fn candidate_profiles_for_shell(shell: UnixShell) -> Result<Vec<PathBuf>, String> {
    let home = user_home_dir()?;
    Ok(match shell {
        UnixShell::Bash => vec![home.join(".bashrc"), home.join(".bash_profile")],
        UnixShell::Zsh => vec![home.join(".zshrc")],
        UnixShell::Fish => vec![home
            .join(".config")
            .join("fish")
            .join("conf.d")
            .join("chronoweave.fish")],
    })
}

fn resolve_unix_profile_path(
    shell: UnixShell,
    profile_override: Option<&Path>,
) -> Result<PathBuf, String> {
    if let Some(p) = profile_override {
        return Ok(p.to_path_buf());
    }
    let home = user_home_dir()?;
    Ok(match shell {
        UnixShell::Bash => {
            if cfg!(target_os = "macos") && !home.join(".bashrc").exists() && home.join(".bash_profile").exists() {
                home.join(".bash_profile")
            } else {
                home.join(".bashrc")
            }
        }
        UnixShell::Zsh => home.join(".zshrc"),
        UnixShell::Fish => home
            .join(".config")
            .join("fish")
            .join("conf.d")
            .join("chronoweave.fish"),
    })
}

fn posix_single_quote(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 2);
    out.push('\'');
    for ch in raw.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

fn fish_single_quote(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 2);
    out.push('\'');
    for ch in raw.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            _ => out.push(ch),
        }
    }
    out.push('\'');
    out
}

pub fn build_unix_snippet(shell: UnixShell, cw_bin: &str) -> String {
    match shell {
        UnixShell::Bash => {
            let quoted = posix_single_quote(cw_bin);
            format!(
                r##"{PS_MARKER_START}
__CW_BIN={quoted}
__cw_now_ms() {{
  local _ms
  _ms=$(date +%s%3N 2>/dev/null)
  case "$_ms" in
    ''|*[!0-9]*) echo "$(($(date +%s 2>/dev/null || echo 0) * 1000))" ;;
    *) echo "$_ms" ;;
  esac
}}
__cw_preexec() {{
  [ -n "${{__cw_in_prompt:-}}" ] && return 0
  case "$BASH_COMMAND" in
    __cw_precmd*|*__CW_BIN*|history*) return 0 ;;
  esac
  if [ -z "${{__cw_cmd_active:-}}" ]; then
    __cw_cmd_active=1
    __cw_cmd="$BASH_COMMAND"
    __cw_started_ms="$(__cw_now_ms)"
    ("$__CW_BIN" daemon emit --event start --source bash --cwd "$PWD" --command "$__cw_cmd" --session "bash-$$" >/dev/null 2>&1 &)
  fi
}}
__cw_precmd() {{
  local __cw_ec=$?
  __cw_in_prompt=1
  if [ -n "${{__cw_cmd_active:-}}" ] && [ -n "${{__cw_cmd:-}}" ]; then
    local __cw_now
    __cw_now="$(__cw_now_ms)"
    local __cw_dur=$((__cw_now - ${{__cw_started_ms:-__cw_now}}))
    [ "$__cw_dur" -lt 0 ] && __cw_dur=0
    ("$__CW_BIN" daemon emit --event end --source bash --cwd "$PWD" --command "$__cw_cmd" --session "bash-$$" --exit-code "$__cw_ec" --duration-ms "$__cw_dur" >/dev/null 2>&1 &)
  fi
  __cw_cmd_active=
  __cw_cmd=
  __cw_in_prompt=
  return $__cw_ec
}}
case ";${{PROMPT_COMMAND:-}};" in
  *";__cw_precmd;"*) ;;
  ";;") PROMPT_COMMAND="__cw_precmd" ;;
  *) PROMPT_COMMAND="__cw_precmd;${{PROMPT_COMMAND#;}}" ;;
esac
trap '__cw_preexec' DEBUG
{PS_MARKER_END}
"##
            )
        }
        UnixShell::Zsh => {
            let quoted = posix_single_quote(cw_bin);
            format!(
                r##"{PS_MARKER_START}
__CW_BIN={quoted}
zmodload zsh/datetime 2>/dev/null || true
autoload -Uz add-zsh-hook 2>/dev/null || true
__cw_now_ms() {{
  if [[ -n "${{EPOCHREALTIME:-}}" ]]; then
    printf "%.0f" $(( EPOCHREALTIME * 1000 )) 2>/dev/null || echo $(( ${{EPOCHSECONDS:-0}} * 1000 ))
  else
    echo $(( $(date +%s 2>/dev/null || echo 0) * 1000 ))
  fi
}}
__cw_preexec() {{
  __cw_cmd="$1"
  __cw_started_ms="$(__cw_now_ms)"
  ("$__CW_BIN" daemon emit --event start --source zsh --cwd "$PWD" --command "$__cw_cmd" --session "zsh-$$" >/dev/null 2>&1 &!)
}}
__cw_precmd() {{
  local __cw_ec=$?
  if [[ -n "${{__cw_cmd:-}}" ]]; then
    local __cw_now
    __cw_now="$(__cw_now_ms)"
    local __cw_dur=$((__cw_now - ${{__cw_started_ms:-__cw_now}}))
    (( __cw_dur < 0 )) && __cw_dur=0
    ("$__CW_BIN" daemon emit --event end --source zsh --cwd "$PWD" --command "$__cw_cmd" --session "zsh-$$" --exit-code "$__cw_ec" --duration-ms "$__cw_dur" >/dev/null 2>&1 &!)
  fi
  __cw_cmd=""
  return $__cw_ec
}}
add-zsh-hook preexec __cw_preexec 2>/dev/null || true
add-zsh-hook precmd __cw_precmd 2>/dev/null || true
{PS_MARKER_END}
"##
            )
        }
        UnixShell::Fish => {
            let quoted = fish_single_quote(cw_bin);
            format!(
                r##"{PS_MARKER_START}
set -g __cw_bin {quoted}
function __cw_preexec --on-event fish_preexec
    set -l __cw_cmd "$argv[1]"
    if test -n "$__cw_cmd"
        $__cw_bin daemon emit --event start --source fish --cwd "$PWD" --command "$__cw_cmd" --session "fish-$fish_pid" >/dev/null 2>&1 &
    end
end
function __cw_postexec --on-event fish_postexec
    set -l __cw_ec $status
    set -l __cw_cmd "$argv[1]"
    if test -n "$__cw_cmd"
        set -l __cw_dur 0
        if set -q CMD_DURATION
            set __cw_dur $CMD_DURATION
        end
        $__cw_bin daemon emit --event end --source fish --cwd "$PWD" --command "$__cw_cmd" --session "fish-$fish_pid" --exit-code "$__cw_ec" --duration-ms "$__cw_dur" >/dev/null 2>&1 &
    end
    return $__cw_ec
end
{PS_MARKER_END}
"##
            )
        }
    }
}
