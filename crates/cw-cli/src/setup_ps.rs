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

function script:__cw_send_pipe([string]$jsonLine) {{
    $pipe = $null
    try {{
        $pipe = [System.IO.Pipes.NamedPipeClientStream]::new(".", $script:__cw_pipe, [System.IO.Pipes.PipeDirection]::InOut)
        $pipe.Connect(10)
        $bytes = $script:__cw_utf8.GetBytes($jsonLine + "`n")
        $pipe.Write($bytes, 0, $bytes.Length)
        $pipe.Flush()
    }} catch {{}} finally {{
        if ($null -ne $pipe) {{
            try {{ $pipe.Dispose() }} catch {{}}
        }}
    }}
}}

function script:__cw_truncate_output([string]$raw) {{
    if ([string]::IsNullOrEmpty($raw)) {{ return "" }}
    $maxHead = 16000
    $maxTail = 16000
    if ($raw.Length -le ($maxHead + $maxTail)) {{ return $raw }}
    $omitted = $raw.Length - $maxHead - $maxTail
    return $raw.Substring(0, $maxHead) + "`n... [truncated $omitted chars] ...`n" + $raw.Substring($raw.Length - $maxTail)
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
                $__eff_code = if (-not $__cw_ok -and ($null -eq $__cw_code -or $__cw_code -eq 0)) {{ 1 }} else {{ $__cw_code }}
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
                script:__cw_send_pipe $__payload
            }}
        }}
    }} catch {{}}
    $__out = if ($null -ne $script:__cw_orig_prompt) {{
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
            r#"
function script:__cw_exec_wrapped([string]$toolName, [object[]]$toolArgs) {
    $exe = Get-Command -Name $toolName -CommandType Application -ErrorAction Stop | Select-Object -First 1
    $cmdText = if ($null -ne $toolArgs -and $toolArgs.Count -gt 0) { "$toolName $($toolArgs -join ' ')" } else { $toolName }
    $__startMs = [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds()
    $__startSw = [System.Diagnostics.Stopwatch]::StartNew()
    $__startPayload = @{
        op = "shell_cmd_start"
        cwd = $PWD.Path
        command = $cmdText
        shell_session_id = $script:__cw_shell_sid
        started_at = $__startMs
    } | ConvertTo-Json -Compress
    script:__cw_send_pipe $__startPayload

    $__cw_lines = $null
    & $exe.Source @toolArgs 2>&1 | Tee-Object -Variable __cw_lines
    $__exit = $LASTEXITCODE
    $__startSw.Stop()

    $__joined = if ($null -ne $__cw_lines) {
        ($__cw_lines | ForEach-Object { "$_" }) -join "`n"
    } else {
        ""
    }
    $__excerpt = script:__cw_truncate_output $__joined
    $__hist = Get-History -Count 1 -ErrorAction SilentlyContinue
    if ($null -ne $__hist) {
        $script:__cw_last_hist_id = $__hist.Id
    }
    $__endPayload = @{
        op = "shell_cmd_end"
        cwd = $PWD.Path
        command = $cmdText
        shell_session_id = $script:__cw_shell_sid
        exit_code = $__exit
        ok = ($__exit -eq 0)
        started_at = $__startMs
        ended_at = [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds()
        duration_ms = [int64]$__startSw.Elapsed.TotalMilliseconds
        output = $__excerpt
    } | ConvertTo-Json -Compress
    script:__cw_send_pipe $__endPayload
    $global:LASTEXITCODE = $__exit
}

function global:cargo {
    if ($args.Count -ge 1 -and @('build', 'test', 'check', 'clippy') -contains ([string]$args[0]).ToLowerInvariant()) {
        script:__cw_exec_wrapped 'cargo' $args
        return
    }
    $exe = Get-Command -Name 'cargo' -CommandType Application -ErrorAction Stop | Select-Object -First 1
    & $exe.Source @args
}

function global:npm {
    $isBuildOrTest = ($args.Count -ge 1 -and ([string]$args[0]).ToLowerInvariant() -eq 'test') -or
        ($args.Count -ge 2 -and ([string]$args[0]).ToLowerInvariant() -eq 'run' -and ([string]$args[1]).ToLowerInvariant() -eq 'build')
    if ($isBuildOrTest) {
        script:__cw_exec_wrapped 'npm' $args
        return
    }
    $exe = Get-Command -Name 'npm' -CommandType Application -ErrorAction Stop | Select-Object -First 1
    & $exe.Source @args
}

function global:pytest {
    script:__cw_exec_wrapped 'pytest' $args
}

function global:go {
    if ($args.Count -ge 1 -and ([string]$args[0]).ToLowerInvariant() -eq 'test') {
        script:__cw_exec_wrapped 'go' $args
        return
    }
    $exe = Get-Command -Name 'go' -CommandType Application -ErrorAction Stop | Select-Object -First 1
    & $exe.Source @args
}

function global:dotnet {
    if ($args.Count -ge 1 -and ([string]$args[0]).ToLowerInvariant() -eq 'test') {
        script:__cw_exec_wrapped 'dotnet' $args
        return
    }
    $exe = Get-Command -Name 'dotnet' -CommandType Application -ErrorAction Stop | Select-Object -First 1
    & $exe.Source @args
}
"#,
        );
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
