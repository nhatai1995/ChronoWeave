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
__cw_hist_cmd() {{
  local _raw _parsed _lead
  _raw=$(LC_ALL=C HISTTIMEFORMAT='' builtin history 1 2>/dev/null || true)
  _lead="${{_raw%%[![:space:]]*}}"
  _parsed="${{_raw#$_lead}}"
  while [[ "$_parsed" == [0-9]* ]]; do _parsed="${{_parsed#[0-9]}}"; done
  case "$_parsed" in '*'*) _parsed="${{_parsed#?}}" ;; esac
  _lead="${{_parsed%%[![:space:]]*}}"
  _parsed="${{_parsed#$_lead}}"
  if [ -n "$_parsed" ]; then
    if [ "$_raw" != "${{__cw_last_hist_raw:-}}" ]; then
      __cw_last_hist_raw="$_raw"
      __cw_cmd="$_parsed"
      return 0
    fi
    case "$_parsed" in
      "$BASH_COMMAND"|"$BASH_COMMAND "[!a-zA-Z0-9_]*|"$BASH_COMMAND;"*|"$BASH_COMMAND|"*)
        __cw_cmd="$_parsed"
        return 0
        ;;
    esac
  fi
  __cw_cmd="$BASH_COMMAND"
}}
__cw_ready=
__cw_preexec() {{
  [ -n "${{__cw_ready:-}}" ] || return 0
  case "$BASH_COMMAND" in
    __cw_precmd*|__cw_prompt_done*|*__CW_BIN*|*CW_EMIT_COMMAND*|*__cw_need_trap*|*__cw_format_debug_trap*|*__cw_debug_trap_cmd*|*__cw_last_hist_raw*) return 0 ;;
  esac
  if [ -z "${{__cw_cmd_active:-}}" ]; then
    __cw_ready=
    __cw_cmd_active=1
    __cw_hist_cmd
    __cw_started_ms="$(__cw_now_ms)"
    (CW_EMIT_COMMAND="$__cw_cmd" "$__CW_BIN" daemon emit --event start --source bash --cwd "$PWD" --session "bash-$$" </dev/null >/dev/null 2>&1 &)
  fi
}}
__cw_precmd() {{
  local __cw_ec=$?
  __cw_ready=
  if [ -n "${{__cw_cmd_active:-}}" ] && [ -n "${{__cw_cmd:-}}" ]; then
    local __cw_now
    __cw_now="$(__cw_now_ms)"
    local __cw_dur=$((__cw_now - ${{__cw_started_ms:-__cw_now}}))
    if [ "$__cw_dur" -lt 0 ] 2>/dev/null; then __cw_dur=0; fi
    (CW_EMIT_COMMAND="$__cw_cmd" "$__CW_BIN" daemon emit --event end --source bash --cwd "$PWD" --session "bash-$$" --exit-code "$__cw_ec" --duration-ms "$__cw_dur" </dev/null >/dev/null 2>&1 &)
  fi
  __cw_cmd_active=
  __cw_cmd=
  return $__cw_ec
}}
__cw_prompt_done() {{
  local __cw_ec=$?
  __cw_ready=1
  return $__cw_ec
}}
__cw_format_debug_trap() {{
  local _tp="$1"
  case "$_tp" in
    *__cw_preexec*) __cw_debug_trap_cmd=; return 0 ;;
    "") __cw_debug_trap_cmd='__cw_preexec'; return 0 ;;
  esac
  _tp="${{_tp#trap -- }}"
  _tp="${{_tp% DEBUG}}"
  local _sq="'"
  local _esc="'\\''"
  case "$_tp" in
    "$_sq"*"$_sq")
      _tp="${{_tp#"$_sq"}}"
      _tp="${{_tp%"$_sq"}}"
      _tp="${{_tp//"$_esc"/$_sq}}"
      ;;
  esac
  if [ -n "$_tp" ]; then
    __cw_debug_trap_cmd="${{_tp}}"$'\n'"__cw_preexec"
  else
    __cw_debug_trap_cmd='__cw_preexec'
  fi
}}
__cw_pc_trap='if [ -n "${{__cw_need_trap:-}}" ]; then __cw_need_trap=; __cw_last_hist_raw=$(LC_ALL=C HISTTIMEFORMAT="" builtin history 1 2>/dev/null || true); __cw_format_debug_trap "$(trap -p DEBUG)"; [ -n "${{__cw_debug_trap_cmd:-}}" ] && trap "$__cw_debug_trap_cmd" DEBUG; __cw_debug_trap_cmd=; fi'
if [[ "$(declare -p PROMPT_COMMAND 2>/dev/null || true)" == "declare -a"* ]]; then
  __cw_new_pc=(__cw_precmd)
  if [ "${{#PROMPT_COMMAND[@]}}" -gt 0 ]; then
    for __cw_item in "${{PROMPT_COMMAND[@]}}"; do
      case "$__cw_item" in
        __cw_precmd|__cw_prompt_done|"$__cw_pc_trap"|"") continue ;;
      esac
      __cw_new_pc+=("$__cw_item")
    done
  fi
  __cw_new_pc+=("$__cw_pc_trap" __cw_prompt_done)
  PROMPT_COMMAND=("${{__cw_new_pc[@]}}")
  unset __cw_new_pc __cw_item
else
  __cw_pc_clean="${{PROMPT_COMMAND:-}}"
  __cw_pc_clean=${{__cw_pc_clean//";$__cw_pc_trap"/}}
  __cw_pc_clean=${{__cw_pc_clean//"$__cw_pc_trap"/}}
  __cw_pc_clean="${{__cw_pc_clean//__cw_precmd;/}}"
  __cw_pc_clean="${{__cw_pc_clean//;__cw_prompt_done/}}"
  __cw_pc_clean="${{__cw_pc_clean#__cw_precmd}}"
  __cw_pc_clean="${{__cw_pc_clean%__cw_prompt_done}}"
  __cw_pc_clean="${{__cw_pc_clean#;}}"
  __cw_pc_clean="${{__cw_pc_clean%;}}"
  if [ -n "$__cw_pc_clean" ]; then
    PROMPT_COMMAND="__cw_precmd;${{__cw_pc_clean}};${{__cw_pc_trap}};__cw_prompt_done"
  else
    PROMPT_COMMAND="__cw_precmd;${{__cw_pc_trap}};__cw_prompt_done"
  fi
  unset __cw_pc_clean
fi
unset __cw_pc_trap
__cw_need_trap=1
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
  (CW_EMIT_COMMAND="$__cw_cmd" "$__CW_BIN" daemon emit --event start --source zsh --cwd "$PWD" --session "zsh-$$" </dev/null >/dev/null 2>&1 &!)
}}
__cw_precmd() {{
  local __cw_ec=$?
  if [[ -n "${{__cw_cmd:-}}" ]]; then
    local __cw_now
    __cw_now="$(__cw_now_ms)"
    local __cw_dur=$((__cw_now - ${{__cw_started_ms:-__cw_now}}))
    (( __cw_dur < 0 )) && __cw_dur=0
    (CW_EMIT_COMMAND="$__cw_cmd" "$__CW_BIN" daemon emit --event end --source zsh --cwd "$PWD" --session "zsh-$$" --exit-code "$__cw_ec" --duration-ms "$__cw_dur" </dev/null >/dev/null 2>&1 &!)
  fi
  __cw_cmd=""
  return $__cw_ec
}}
add-zsh-hook preexec __cw_preexec 2>/dev/null || true
if typeset -p precmd_functions >/dev/null 2>&1; then
  precmd_functions=(__cw_precmd ${{precmd_functions:#__cw_precmd}})
else
  add-zsh-hook precmd __cw_precmd 2>/dev/null || true
fi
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
        set -lx CW_EMIT_COMMAND "$__cw_cmd"
        $__cw_bin daemon emit --event start --source fish --cwd "$PWD" --session "fish-$fish_pid" </dev/null >/dev/null 2>&1 &
        disown 2>/dev/null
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
        set -lx CW_EMIT_COMMAND "$__cw_cmd"
        $__cw_bin daemon emit --event end --source fish --cwd "$PWD" --session "fish-$fish_pid" --exit-code "$__cw_ec" --duration-ms "$__cw_dur" </dev/null >/dev/null 2>&1 &
        disown 2>/dev/null
    end
    return $__cw_ec
end
{PS_MARKER_END}
"##
            )
        }
    }
}

#[cfg(all(test, unix))]
mod unix_shell_tests {
    use std::fs;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use std::process::{Command, Stdio};

    use super::{build_unix_snippet, UnixShell};
    use tempfile::TempDir;

    fn make_fake_cw_script(dir: &std::path::Path, log_path: &std::path::Path) -> std::path::PathBuf {
        let bin_dir = dir.join("dir's bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let script = bin_dir.join("cw");
        let body = format!(
            "#!/bin/sh\nprintf 'CMD=[%s] ARGS=[%s]\\n' \"${{CW_EMIT_COMMAND:-}}\" \"$*\" >> {}\n",
            super::posix_single_quote(&log_path.to_string_lossy())
        );
        fs::write(&script, body).unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        script
    }

    #[test]
    fn real_bash_hook_handles_prompt_command_pipelines_and_existing_debug_trap() {
        let tmp = TempDir::new().unwrap();
        let log_path = tmp.path().join("emit.log");
        let dbg_path = tmp.path().join("user_dbg.log");
        let fake_cw = make_fake_cw_script(tmp.path(), &log_path);
        let snippet = build_unix_snippet(UnixShell::Bash, &fake_cw.to_string_lossy());
        let rc_path = tmp.path().join("cw_bash.sh");
        fs::write(&rc_path, snippet).unwrap();

        let script = format!(
            concat!(
                "set -o history\n",
                "_other_hook() {{ true; }}\n",
                "PROMPT_COMMAND='_other_hook'\n",
                "trap 'printf \"USER_DBG=%s\\n\" \"$BASH_COMMAND\" >> {dbg}' DEBUG\n",
                ". {rc}\n",
                "false\n",
                "echo a >/dev/null && echo b >/dev/null\n",
                "true | false\n",
                "exit 0\n"
            ),
            dbg = super::posix_single_quote(&dbg_path.to_string_lossy()),
            rc = super::posix_single_quote(&rc_path.to_string_lossy()),
        );

        let mut child = Command::new("bash")
            .args(["--noprofile", "--norc", "-i"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn bash");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(script.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        assert!(
            out.status.success(),
            "bash exited non-zero: stderr={stderr}"
        );
        // Wait briefly for detached background emits to flush to emit.log.
        for _ in 0..20 {
            let log = fs::read_to_string(&log_path).unwrap_or_default();
            if log.contains("--exit-code 1") && log.contains("true | false") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }

        let log = fs::read_to_string(&log_path).unwrap_or_default();
        assert!(!log.contains("--command"), "command leaked into argv: {log}");
        assert!(
            !log.contains("CMD=[_other_hook]"),
            "C1: PROMPT_COMMAND hook was falsely logged as command: {log}"
        );
        assert!(
            log.contains("CMD=[false]") && log.contains("--exit-code 1"),
            "expected false with exit-code 1: {log}\nstderr={stderr}"
        );
        assert!(
            log.contains("CMD=[echo a >/dev/null && echo b >/dev/null]"),
            "I1: expected full compound command line: {log}\nstderr={stderr}"
        );
        assert!(
            log.contains("CMD=[true | false]"),
            "I1: expected full pipeline command: {log}\nstderr={stderr}"
        );

        let dbg = fs::read_to_string(&dbg_path).unwrap_or_default();
        assert!(
            dbg.contains("USER_DBG=false"),
            "I2: pre-existing DEBUG trap was overwritten or stopped firing after sourcing: {dbg}\nstderr={stderr}"
        );

        // Bash 5.1+ also supports array PROMPT_COMMAND; verify in a separate session so
        // commands execute at top level rather than inside an `if ... fi` compound block.
        let ver_out = Command::new("bash")
            .args([
                "--noprofile",
                "--norc",
                "-c",
                "printf '%s.%s' \"${BASH_VERSINFO[0]:-0}\" \"${BASH_VERSINFO[1]:-0}\"",
            ])
            .output()
            .expect("check bash version");
        let ver_str = String::from_utf8_lossy(&ver_out.stdout);
        let mut parts = ver_str.trim().split('.');
        let major: u32 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
        let minor: u32 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
        if major > 5 || (major == 5 && minor >= 1) {
            let arr_log_path = tmp.path().join("emit_arr.log");
            let arr_cw = make_fake_cw_script(tmp.path(), &arr_log_path);
            let arr_snippet = build_unix_snippet(UnixShell::Bash, &arr_cw.to_string_lossy());
            let arr_rc_path = tmp.path().join("cw_bash_arr.sh");
            fs::write(&arr_rc_path, arr_snippet).unwrap();
            let arr_script = format!(
                concat!(
                    "set -o history\n",
                    "_other_hook() {{ true; }}\n",
                    "PROMPT_COMMAND=(_other_hook)\n",
                    ". {rc}\n",
                    "echo arr_ok >/dev/null\n",
                    "exit 0\n"
                ),
                rc = super::posix_single_quote(&arr_rc_path.to_string_lossy()),
            );
            let mut arr_child = Command::new("bash")
                .args(["--noprofile", "--norc", "-i"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn bash for array PROMPT_COMMAND");
            arr_child
                .stdin
                .take()
                .unwrap()
                .write_all(arr_script.as_bytes())
                .unwrap();
            let arr_out = arr_child.wait_with_output().unwrap();
            assert!(
                arr_out.status.success(),
                "array bash exited non-zero: stderr={}",
                String::from_utf8_lossy(&arr_out.stderr)
            );
            for _ in 0..20 {
                let alog = fs::read_to_string(&arr_log_path).unwrap_or_default();
                if alog.contains("CMD=[echo arr_ok >/dev/null]") && alog.contains("--event end") {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            let alog = fs::read_to_string(&arr_log_path).unwrap_or_default();
            assert!(
                !alog.contains("CMD=[_other_hook]"),
                "C1 array PROMPT_COMMAND hook was falsely logged: {alog}"
            );
            assert!(
                alog.contains("CMD=[echo arr_ok >/dev/null]"),
                "C1 array PROMPT_COMMAND failed: {alog}"
            );
        }
    }

    #[test]
    fn real_bash_hook_ignorespace_baseline_and_idempotent_resource() {
        let tmp = TempDir::new().unwrap();
        let log_path = tmp.path().join("emit_r4.log");
        let fake_cw = make_fake_cw_script(tmp.path(), &log_path);
        let snippet = build_unix_snippet(UnixShell::Bash, &fake_cw.to_string_lossy());
        let rc_path = tmp.path().join("cw_bash_r4.sh");
        fs::write(&rc_path, snippet).unwrap();

        // R4: leading-space first command under HISTCONTROL=ignorespace must not inherit
        // the prior history entry (`echo PREV_SESSION_CMD`).
        // N1: re-sourcing 3 times must keep only a single copy of the trap block in PROMPT_COMMAND.
        let script = format!(
            concat!(
                "set -o history\n",
                "HISTCONTROL=ignorespace\n",
                "_other_hook() {{ true; }}\n",
                "PROMPT_COMMAND='_other_hook'\n",
                "echo PREV_SESSION_CMD >/dev/null\n",
                " . {rc}\n",
                " false\n",
                ". {rc}\n",
                ". {rc}\n",
                "printf 'PC_LINE=%s\\n' \"$PROMPT_COMMAND\"\n",
                "exit 0\n"
            ),
            rc = super::posix_single_quote(&rc_path.to_string_lossy()),
        );

        let mut child = Command::new("bash")
            .args(["--noprofile", "--norc", "-i"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn bash");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(script.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout).to_string();
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        assert!(
            out.status.success(),
            "bash exited non-zero: stderr={stderr}"
        );

        for _ in 0..20 {
            let log = fs::read_to_string(&log_path).unwrap_or_default();
            if log.contains("CMD=[false]") && log.contains("--exit-code 1") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }

        let log = fs::read_to_string(&log_path).unwrap_or_default();
        assert!(
            !log.contains("PREV_SESSION_CMD"),
            "R4: first ignorespace command misattributed to previous history entry: {log}\nstderr={stderr}"
        );
        assert!(
            log.contains("CMD=[false]") && log.contains("--exit-code 1"),
            "R4: expected first ignorespace command `false` with exit-code 1: {log}\nstderr={stderr}"
        );

        let pc_line = stdout
            .lines()
            .find(|l| l.starts_with("PC_LINE="))
            .unwrap_or("");
        assert_eq!(
            pc_line.matches("__cw_format_debug_trap").count(),
            1,
            "N1: PROMPT_COMMAND grew after 3x re-source: {pc_line}\nstderr={stderr}"
        );
        assert_eq!(
            pc_line.matches("__cw_precmd").count(),
            1,
            "N1: duplicate __cw_precmd in PROMPT_COMMAND: {pc_line}"
        );
        assert_eq!(
            pc_line.matches("__cw_prompt_done").count(),
            1,
            "N1: duplicate __cw_prompt_done in PROMPT_COMMAND: {pc_line}"
        );
    }

    #[test]
    fn real_zsh_hook_captures_command_and_preserves_exit_code() {
        let has_zsh = Command::new("zsh")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success());
        if !has_zsh {
            return;
        }
        let tmp = TempDir::new().unwrap();
        let log_path = tmp.path().join("zsh_emit.log");
        let fake_cw = make_fake_cw_script(tmp.path(), &log_path);
        let snippet = build_unix_snippet(UnixShell::Zsh, &fake_cw.to_string_lossy());
        let rc_path = tmp.path().join("cw_zsh.zsh");
        fs::write(&rc_path, snippet).unwrap();

        let script = format!(
            "source {rc}\nfalse\nprintf 'ZEC=%s\\n' \"$?\"\ntrue | false\nexit\n",
            rc = super::posix_single_quote(&rc_path.to_string_lossy())
        );
        let mut child = Command::new("zsh")
            .args(["-f", "-i"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn zsh");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(script.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("ZEC=1"), "zsh lost $? across precmd: {stdout}");

        for _ in 0..20 {
            let log = fs::read_to_string(&log_path).unwrap_or_default();
            if log.contains("CMD=[true | false]") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let log = fs::read_to_string(&log_path).unwrap_or_default();
        assert!(!log.contains("--command"), "zsh command leaked into argv: {log}");
        assert!(log.contains("CMD=[false]") && log.contains("--exit-code 1"), "zsh log: {log}");
        assert!(log.contains("CMD=[true | false]"), "zsh pipeline missing: {log}");
    }
}
