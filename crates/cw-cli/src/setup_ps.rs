use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use cw_core::config::{data_dir, CliOverrides, CwConfig};
use cw_core::ipc::pipe_short_name;

use crate::daemon_ctl::spawn_daemon_hidden;
use crate::install::write_atomic_with_backup;

pub const PS_MARKER_START: &str = "# >>> ChronoWeave Hook >>>";
pub const PS_MARKER_END: &str = "# <<< ChronoWeave Hook <<<";

pub fn cmd_setup(
    wrap_build: bool,
    dry_run: bool,
    profile_override: Option<&Path>,
    no_start_daemon: bool,
    overrides: &CliOverrides,
) -> Result<(), String> {
    let dir = data_dir().map_err(|e| format!("data_dir error: {e}"))?;
    let _cfg = CwConfig::load_default(overrides).map_err(|e| format!("config error: {e}"))?;
    let pipe_name = pipe_short_name(&dir);
    let snippet = build_powershell_snippet(&pipe_name, wrap_build);

    if let Some(policy) = check_execution_policy() {
        if policy.eq_ignore_ascii_case("Restricted") || policy.eq_ignore_ascii_case("Undefined") {
            eprintln!(
                "WARNING: Windows PowerShell ExecutionPolicy is `{policy}`. Profile scripts may be blocked unless you run: Set-ExecutionPolicy -Scope CurrentUser RemoteSigned"
            );
        }
    }

    let profiles = resolve_powershell_profiles(profile_override)?;
    if profiles.is_empty() {
        return Err("could not resolve any PowerShell $PROFILE path".to_string());
    }

    for profile_path in &profiles {
        let existing = if profile_path.exists() {
            fs::read_to_string(profile_path)
                .map_err(|e| format!("failed reading {}: {e}", profile_path.display()))?
        } else {
            String::new()
        };
        let updated = upsert_marked_block(&existing, &snippet);

        if dry_run {
            println!("[dry-run] PowerShell profile target: {}", profile_path.display());
            println!("{updated}");
        } else {
            write_atomic_with_backup(profile_path, updated.as_bytes())?;
            println!(
                "Installed ChronoWeave PowerShell hook in {} (wrap_build={wrap_build}).",
                profile_path.display()
            );
            if wrap_build {
                println!(
                    "Note: build/test lookups notify the daemon via PreCommandLookupAction without shadowing functions (argv, pipelines, TTY colors, $?, and $LASTEXITCODE remain 100% untouched; use `cw run -- <cmd>` to capture full command output)."
                );
            }
        }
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

pub fn uninstall_powershell_hooks(
    dry_run: bool,
    profile_override: Option<&Path>,
) -> Result<(), String> {
    let profiles = resolve_powershell_profiles(profile_override)?;
    for profile_path in profiles {
        if !profile_path.exists() {
            println!("No PowerShell profile found at {}", profile_path.display());
            continue;
        }
        let existing = fs::read_to_string(&profile_path)
            .map_err(|e| format!("failed reading {}: {e}", profile_path.display()))?;
        let stripped = remove_marked_block(&existing);
        if stripped == existing {
            println!("No ChronoWeave hook found in {}", profile_path.display());
            continue;
        }
        if dry_run {
            println!(
                "[dry-run] Would remove ChronoWeave hook from {}",
                profile_path.display()
            );
        } else {
            write_atomic_with_backup(&profile_path, stripped.as_bytes())?;
            println!(
                "Removed ChronoWeave PowerShell hook from {}",
                profile_path.display()
            );
        }
    }
    Ok(())
}

/// Checks whether at least one resolved PowerShell profile currently has the ChronoWeave block.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn is_powershell_hook_installed() -> Option<PathBuf> {
    let profiles = resolve_powershell_profiles(None).ok()?;
    for p in profiles {
        if let Ok(content) = fs::read_to_string(&p) {
            if content.contains(PS_MARKER_START) && content.contains(PS_MARKER_END) {
                return Some(p);
            }
        }
    }
    None
}

pub fn resolve_powershell_profiles(override_path: Option<&Path>) -> Result<Vec<PathBuf>, String> {
    if let Some(p) = override_path {
        return Ok(vec![p.to_path_buf()]);
    }

    let mut profiles = Vec::new();
    for shell in ["powershell.exe", "pwsh.exe"] {
        if let Some(p) = query_shell_profile(shell) {
            push_unique_profile(&mut profiles, p);
        }
    }

    if profiles.is_empty() {
        if let Some(home) = std::env::var_os("USERPROFILE").map(PathBuf::from) {
            profiles.push(
                home.join("Documents")
                    .join("WindowsPowerShell")
                    .join("Microsoft.PowerShell_profile.ps1"),
            );
        }
    }

    Ok(profiles)
}

fn query_shell_profile(shell: &str) -> Option<PathBuf> {
    let out = Command::new(shell)
        .args(["-NoProfile", "-NonInteractive", "-Command", "$PROFILE"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let raw = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if raw.is_empty() {
        None
    } else {
        Some(PathBuf::from(raw))
    }
}

fn push_unique_profile(list: &mut Vec<PathBuf>, candidate: PathBuf) {
    let norm = candidate.to_string_lossy().to_ascii_lowercase();
    let exists = list
        .iter()
        .any(|p| p.to_string_lossy().to_ascii_lowercase() == norm);
    if !exists {
        list.push(candidate);
    }
}

fn check_execution_policy() -> Option<String> {
    let out = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "Get-ExecutionPolicy",
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

pub fn build_powershell_snippet(pipe_name: &str, wrap_build: bool) -> String {
    let mut s = String::new();
    s.push_str(PS_MARKER_START);
    s.push('\n');
    s.push_str(&format!(
        r##"if (-not (Test-Path variable:script:__cw_pipe)) {{
    $script:__cw_pipe = "{pipe_name}"
    $script:__cw_shell_sid = "ps-" + [guid]::NewGuid().ToString("N").Substring(0, 12)
    $script:__cw_last_hist_id = -1L
    $script:__cw_utf8 = [System.Text.UTF8Encoding]::new($false)
    $script:__cw_user_sid = [System.Security.Principal.WindowsIdentity]::GetCurrent().User.Value
    $script:__cw_prelookup_enabled = $false
    $script:__cw_orig_prompt = $null
    if (Test-Path function:prompt) {{
        $__cw_existing_prompt = $function:prompt
        if ($__cw_existing_prompt.ToString() -notmatch '__cw_prompt_hook') {{
            $script:__cw_orig_prompt = $__cw_existing_prompt
        }}
    }}
}} else {{
    $script:__cw_pipe = "{pipe_name}"
}}

function script:__cw_set_caller_fail {{
    [CmdletBinding()]
    param()
    $PSCmdlet.WriteError([System.Management.Automation.ErrorRecord]::new(
        [System.Exception]::new("cw"),
        "cw",
        [System.Management.Automation.ErrorCategory]::NotSpecified,
        $null
    ))
}}

function script:__cw_send_pipe([string]$jsonLine, [int]$timeoutMs = 0) {{
    $pipe = $null
    try {{
        $pipe = [System.IO.Pipes.NamedPipeClientStream]::new(
            ".",
            $script:__cw_pipe,
            [System.IO.Pipes.PipeDirection]::InOut,
            [System.IO.Pipes.PipeOptions]::None,
            [System.Security.Principal.TokenImpersonationLevel]::Identification
        )
        $pipe.Connect($timeoutMs)
        $acl = if ($pipe.PSObject.Methods['GetAccessControl']) {{
            $pipe.GetAccessControl()
        }} else {{
            [System.IO.Pipes.PipesAclExtensions]::GetAccessControl($pipe)
        }}
        $owner = $acl.GetOwner([System.Security.Principal.SecurityIdentifier]).Value
        if ($owner -ne $script:__cw_user_sid) {{
            return
        }}
        $bytes = $script:__cw_utf8.GetBytes($jsonLine + "`n")
        if ($bytes.Length -gt 245760) {{
            return
        }}
        $pipe.Write($bytes, 0, $bytes.Length)
        $pipe.Flush()
    }} catch {{}} finally {{
        if ($null -ne $pipe) {{
            try {{ $pipe.Dispose() }} catch {{}}
        }}
    }}
}}

function global:prompt {{
    # __cw_prompt_hook
    $__cw_ok = $?
    $__cw_code = $LASTEXITCODE
    try {{
        $__hist = Get-History -Count 1 -ErrorAction SilentlyContinue
        if ($null -ne $__hist -and $__hist.Id -ne $script:__cw_last_hist_id) {{
            $script:__cw_last_hist_id = $__hist.Id
            $__cmd = $__hist.CommandLine
            if (-not [string]::IsNullOrWhiteSpace($__cmd) -and -not $__cmd.TrimStart().StartsWith("#")) {{
                $__dur = [int64][Math]::Max(0, ($__hist.EndExecutionTime - $__hist.StartExecutionTime).TotalMilliseconds)
                $__end = [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds()
                $__eff_code = if ($__cw_ok) {{ 0 }} elseif ($null -ne $__cw_code -and $__cw_code -ne 0) {{ $__cw_code }} else {{ 1 }}
                $__payload = @{{
                    op = "shell_cmd_end"
                    cwd = $PWD.Path
                    command = $__cmd
                    shell_session_id = $script:__cw_shell_sid
                    exit_code = $__eff_code
                    ok = [bool]$__cw_ok
                    ended_at = $__end
                    duration_ms = $__dur
                }} | ConvertTo-Json -Compress
                script:__cw_send_pipe $__payload 0
            }}
        }}
    }} catch {{}}
    $global:LASTEXITCODE = $__cw_code
    $__out = if ($null -ne $script:__cw_orig_prompt) {{
        if (-not $__cw_ok) {{
            script:__cw_set_caller_fail -ErrorAction Ignore
        }}
        & $script:__cw_orig_prompt
    }} else {{
        "PS $($executionContext.SessionState.Path.CurrentLocation)> "
    }}
    $global:LASTEXITCODE = $__cw_code
    return $__out
}}
"##
    ));

    if wrap_build {
        s.push_str(
            r##"$script:__cw_prelookup_enabled = $true
if (-not (Test-Path variable:script:__cw_prelookup_installed)) {
    $script:__cw_prelookup_installed = $true
    $script:__cw_prev_prelookup = $ExecutionContext.InvokeCommand.PreCommandLookupAction
    $ExecutionContext.InvokeCommand.PreCommandLookupAction = {
        param($commandName, $commandLookupEventArgs)
        if ([string]$commandName -eq 'script:__cw_set_caller_fail' -or [string]$commandName -eq 'script:__cw_send_pipe') { return }
        $__pre_ok = $?
        $__pre_code = $LASTEXITCODE
        try {
            if ($script:__cw_prelookup_enabled -and $commandLookupEventArgs.CommandOrigin -eq [System.Management.Automation.CommandOrigin]::Runspace) {
                $__base = [System.IO.Path]::GetFileNameWithoutExtension([string]$commandName).ToLowerInvariant()
                if (@('cargo', 'npm', 'pytest', 'go', 'dotnet') -contains $__base) {
                    $__startPayload = @{
                        op = "shell_cmd_start"
                        cwd = $PWD.Path
                        command = [string]$commandName
                        shell_session_id = $script:__cw_shell_sid
                        started_at = [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds()
                    } | ConvertTo-Json -Compress
                    script:__cw_send_pipe $__startPayload 0
                }
            }
        } catch {}
        if ($null -ne $script:__cw_prev_prelookup) {
            & $script:__cw_prev_prelookup $commandName $commandLookupEventArgs
        }
        $global:LASTEXITCODE = $__pre_code
        if (-not $__pre_ok) {
            script:__cw_set_caller_fail -ErrorAction Ignore
        }
    }
}
"##,
        );
    } else {
        s.push_str("$script:__cw_prelookup_enabled = $false\n");
    }

    s.push_str(PS_MARKER_END);
    s.push('\n');
    s
}

pub fn upsert_marked_block(existing: &str, block: &str) -> String {
    let cleaned = remove_marked_block(existing);
    if cleaned.trim().is_empty() {
        return block.to_string();
    }
    let mut out = cleaned.trim_end_matches(['\r', '\n']).to_string();
    out.push_str("\n\n");
    out.push_str(block);
    out
}

pub fn remove_marked_block(existing: &str) -> String {
    let Some(start_idx) = existing.find(PS_MARKER_START) else {
        return existing.to_string();
    };
    let Some(rel_end) = existing[start_idx..].find(PS_MARKER_END) else {
        return existing.to_string();
    };
    let mut end_idx = start_idx + rel_end + PS_MARKER_END.len();
    if existing[end_idx..].starts_with("\r\n") {
        end_idx += 2;
    } else if existing[end_idx..].starts_with('\n') {
        end_idx += 1;
    }
    let before = existing[..start_idx].trim_end_matches(['\r', '\n']);
    let after = existing[end_idx..].trim_start_matches(['\r', '\n']);
    match (before.is_empty(), after.is_empty()) {
        (true, true) => String::new(),
        (true, false) => format!("{after}\n"),
        (false, true) => format!("{before}\n"),
        (false, false) => format!("{before}\n\n{after}\n"),
    }
}
