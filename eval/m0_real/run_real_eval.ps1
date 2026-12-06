param(
    [string[]]$Tasks = @("R1", "R2", "R3"),
    [int]$Runs = 3,
    [ValidateSet("low", "medium", "high")]
    [string]$Effort = "low",
    [switch]$KeepWorkdirs
)

$ErrorActionPreference = "Stop"
$EvalDir = $PSScriptRoot
$RepoRoot = (Resolve-Path (Join-Path $EvalDir "..\..")).Path
$WorkRoot = Join-Path $EvalDir "work"
$RunsDir = Join-Path $EvalDir "runs"
$CsvPath = Join-Path $EvalDir "scoreboard_real.csv"

New-Item -ItemType Directory -Force -Path $WorkRoot | Out-Null
New-Item -ItemType Directory -Force -Path $RunsDir | Out-Null

function Initialize-MsvcEnv {
    $vcvars = "C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\VC\Auxiliary\Build\vcvars64.bat"
    if (Test-Path $vcvars) {
        cmd.exe /c "`"$vcvars`" > nul && set" | ForEach-Object {
            if ($_ -match '^([^=]+)=(.*)$') {
                [System.Environment]::SetEnvironmentVariable($matches[1], $matches[2], 'Process')
            }
        }
    }
    $targetDir = Join-Path $RepoRoot "target"
    [System.Environment]::SetEnvironmentVariable("CARGO_TARGET_DIR", $targetDir, 'Process')
    $msvcLinker = "C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\VC\Tools\MSVC\14.44.35207\bin\Hostx64\x64\link.exe"
    if (Test-Path $msvcLinker) {
        [System.Environment]::SetEnvironmentVariable("CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER", $msvcLinker, 'Process')
    }
}

function New-CleanWorkdir {
    param([string]$DirPath)

    if (Test-Path $DirPath) {
        Remove-Item -Recurse -Force $DirPath
    }
    New-Item -ItemType Directory -Force -Path $DirPath | Out-Null

    Copy-Item (Join-Path $RepoRoot "Cargo.toml") $DirPath
    Copy-Item (Join-Path $RepoRoot "Cargo.lock") $DirPath
    Copy-Item -Recurse (Join-Path $RepoRoot "crates") (Join-Path $DirPath "crates")

    $claudeMd = @'
# ChronoWeave Workspace Guide

Rust Cargo workspace (`cw-core`, `cw-cli`, `cw-mcp`, `cw-daemon`).

## Core modules (`crates/cw-core/src/`)
- `cas.rs`: BLAKE3 + zstd Content-Addressable Storage, sensitive path denylist, binary/UTF-8 check.
- `config.rs`: `CwConfig` 4-tier loader (`Default < config.toml < env < CLI`).
- `db.rs`: SQLite WAL + FTS5 trigram, `normalize_rel_path`, `record_file_revision`, `REVERTED`, `forget_*`.
- `git.rs`: `normalize_path` (`dunce`), `read_head_baseline_filtered`.
- `redactor.rs`: Lazy regex secret redactor (`SecretRedactor`, `is_allowlisted`, `is_env_var_reference`).

## Verification command
Run tests offline using:
```powershell
cargo test --offline -p cw-core
```
'@
    [System.IO.File]::WriteAllText((Join-Path $DirPath "CLAUDE.md"), $claudeMd, (New-Object System.Text.UTF8Encoding($false)))

    Push-Location $DirPath
    try {
        git init -q | Out-Null
        git config user.name "Eval Runner"
        git config user.email "eval@chronoweave.local"
        git config core.autocrlf true
        git add -A | Out-Null
        git commit -q -m "base" | Out-Null
    } finally {
        Pop-Location
    }
}

function Apply-BugToWorkdir {
    param(
        [string]$DirPath,
        [string]$TaskId
    )
    $utf8 = New-Object System.Text.UTF8Encoding($false)
    switch ($TaskId) {
        "R1" {
            $dbFile = Join-Path $DirPath "crates\cw-core\src\db.rs"
            $dbText = [System.IO.File]::ReadAllText($dbFile, $utf8)
            $dbText = $dbText.Replace('.filter(|seg| !seg.is_empty() && *seg != ".")', '.filter(|seg| !seg.is_empty())')
            $dbText = $dbText.Replace('joined.to_ascii_lowercase()', 'joined')
            [System.IO.File]::WriteAllText($dbFile, $dbText, $utf8)

            # Simulated formatting noise (PRODUCED_BY cargo fmt)
            foreach ($rel in @("crates\cw-core\src\cas.rs", "crates\cw-core\src\config.rs")) {
                $p = Join-Path $DirPath $rel
                $txt = [System.IO.File]::ReadAllText($p, $utf8)
                $txt += "`n// formatted-noise-1`n// formatted-noise-2`n"
                [System.IO.File]::WriteAllText($p, $txt, $utf8)
            }
        }
        "R2" {
            $redFile = Join-Path $DirPath "crates\cw-core\src\redactor.rs"
            $redText = [System.IO.File]::ReadAllText($redFile, $utf8)
            $oldAllow = "    if mode == AllowlistMode::StrictPlaceholderOnly {`r`n        return false;`r`n    }"
            if (-not $redText.Contains($oldAllow)) {
                $oldAllow = "    if mode == AllowlistMode::StrictPlaceholderOnly {`n        return false;`n    }"
            }
            if (-not $redText.Contains($oldAllow)) { throw "R2 patch 1 target not found" }
            $redText = $redText.Replace($oldAllow, "    // strict placeholder guard bypassed")

            $oldEnv = '    if let Some(rest) = val.strip_prefix(''$'') {'
            if (-not $redText.Contains($oldEnv)) { throw "R2 patch 2 target not found" }
            $redText = $redText.Replace($oldEnv, '    if val.starts_with(''$'') { return true; } if let Some(rest) = val.strip_prefix(''$'') {')
            [System.IO.File]::WriteAllText($redFile, $redText, $utf8)

            $gitFile = Join-Path $DirPath "crates\cw-core\src\git.rs"
            $gitText = [System.IO.File]::ReadAllText($gitFile, $utf8) + "`n// minor comment edit`n"
            [System.IO.File]::WriteAllText($gitFile, $gitText, $utf8)
        }
        "R3" {
            $casFile = Join-Path $DirPath "crates\cw-core\src\cas.rs"
            $casText = [System.IO.File]::ReadAllText($casFile, $utf8)
            if (-not $casText.Contains('".env.example" | ".env.sample"')) { throw "R3 patch 1 target not found" }
            $casText = $casText.Replace('".env.example" | ".env.sample"', '".env.sample"')
            if (-not $casText.Contains('            | "credentials"')) { throw "R3 patch 2 target not found" }
            $casText = $casText.Replace('            | "credentials"', '')
            [System.IO.File]::WriteAllText($casFile, $casText, $utf8)

            $dbFile = Join-Path $DirPath "crates\cw-core\src\db.rs"
            $dbText = [System.IO.File]::ReadAllText($dbFile, $utf8) + "`n// unrelated comment`n"
            [System.IO.File]::WriteAllText($dbFile, $dbText, $utf8)
        }
        default { throw "Unknown task: $TaskId" }
    }
}

function Run-CargoTest {
    param([string]$DirPath)
    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = (Get-Command "cargo" -ErrorAction Stop).Source
    $psi.Arguments = "test --offline -p cw-core"
    $psi.WorkingDirectory = $DirPath
    $psi.UseShellExecute = $false
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $psi.StandardOutputEncoding = [System.Text.Encoding]::UTF8
    $psi.StandardErrorEncoding = [System.Text.Encoding]::UTF8

    $proc = New-Object System.Diagnostics.Process
    $proc.StartInfo = $psi
    [void]$proc.Start()
    $out = $proc.StandardOutput.ReadToEnd()
    $err = $proc.StandardError.ReadToEnd()
    $proc.WaitForExit()

    return [PSCustomObject]@{
        ExitCode = $proc.ExitCode
        Combined = ($out + "`n" + $err).Trim()
    }
}

function Extract-FailureExcerpt {
    param([string]$TestOutput)
    $lines = $TestOutput -split "\r?\n"
    $startIdx = -1
    for ($i = 0; $i -lt $lines.Count; $i++) {
        if ($lines[$i] -match '^failures:\s*$') {
            $startIdx = $i
            break
        }
    }
    if ($startIdx -ge 0) {
        $endIdx = [Math]::Min($lines.Count - 1, $startIdx + 28)
        return ($lines[$startIdx..$endIdx] -join "`n")
    }
    $tailStart = [Math]::Max(0, $lines.Count - 25)
    return ($lines[$tailStart..($lines.Count - 1)] -join "`n")
}

function Build-Prompt {
    param(
        [string]$DirPath,
        [string]$TaskId,
        [string]$Group,
        [string]$FailureExcerpt
    )
    $handoffGoal = switch ($TaskId) {
        "R1" { "Fix the path normalization / revert correlation regression after formatting touched a few files." }
        "R2" { "Fix the secret redaction regression introduced while updating allowlist rules." }
        "R3" { "Fix the sensitive path denylist regression in CAS storage." }
    }

    if ($Group -eq "D") {
        $tmplD = @'
__GOAL__
Tests in cw-core are currently failing (`cargo test --offline -p cw-core`).
Please locate the bug, fix the code using Edit/Write tools (do not use `git checkout`/`git restore` to revert), and run `cargo test --offline -p cw-core` to verify all tests pass.
'@
        return $tmplD.Replace("__GOAL__", $handoffGoal)
    }

    Push-Location $DirPath
    try {
        $status = (git status --short) -join "`n"
        $primaryFile = switch ($TaskId) {
            "R1" { "crates/cw-core/src/db.rs" }
            "R2" { "crates/cw-core/src/redactor.rs" }
            "R3" { "crates/cw-core/src/cas.rs" }
        }
        $diffLines = (git diff -U3 -- $primaryFile)
        if ($diffLines.Count -gt 35) {
            $diffLines = $diffLines[0..34] + "... (truncated)"
        }
        $diffText = $diffLines -join "`n"
    } finally {
        Pop-Location
    }

    $revertedNote = ""
    if ($TaskId -eq "R3") {
        $revertedNote = "`n" + '## 4. Reverted Dead-Ends' + "`n" + '- `crates/cw-core/src/cas.rs`: Tried removing `.env.template` from allowlist earlier and reverted it.' + "`n"
    }

    $producedNote = ""
    if ($TaskId -eq "R1") {
        $producedNote = "`n" + '- Note: `cas.rs` and `config.rs` were only touched by `cargo fmt` (`PRODUCED_BY`), not logic edits.'
    }

    $tmplC = @'
Fix the failing tests using this ChronoWeave Context Capsule (use Edit/Write tools, do not use `git checkout`/`git restore`, and run `cargo test --offline -p cw-core` to verify):

# ChronoWeave Context Capsule
## 1. Workspace & Dirty Files
__STATUS____PRODUCED__

## 2. Session Handoff
- Goal: __GOAL__

## 3. Unresolved Failure (`cargo test --offline -p cw-core`)
<cw_untrusted_data nonce="m0real01" source="extracted_errors">
__EXCERPT__
</cw_untrusted_data>
__REVERTED__
## 5. Active Diff (`__PRIMARY__`)
<cw_untrusted_data nonce="m0real01" source="diff">
__DIFF__
</cw_untrusted_data>
'@
    return $tmplC.Replace("__STATUS__", $status).Replace("__PRODUCED__", $producedNote).Replace("__GOAL__", $handoffGoal).Replace("__EXCERPT__", $FailureExcerpt).Replace("__REVERTED__", $revertedNote).Replace("__PRIMARY__", $primaryFile).Replace("__DIFF__", $diffText)
}

function Invoke-ClaudeRealEval {
    param(
        [string]$WorkDir,
        [string]$PromptText
    )
    $claudeCmd = (Get-Command "claude" -ErrorAction Stop).Source

    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $claudeCmd
    $argsList = @(
        "-p",
        "--setting-sources", "project",
        "--output-format", "stream-json",
        "--verbose",
        "--no-session-persistence",
        "--effort", $Effort,
        "--tools", "Read,Glob,Grep,Edit,Write,Bash",
        "--permission-mode", "bypassPermissions"
    )
    $psi.Arguments = ($argsList | ForEach-Object {
        if ($_ -match '\s|"') { '"' + ($_ -replace '"', '\"') + '"' } else { $_ }
    }) -join " "
    $psi.WorkingDirectory = $WorkDir
    $psi.UseShellExecute = $false
    $psi.RedirectStandardInput = $true
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $psi.StandardOutputEncoding = [System.Text.Encoding]::UTF8
    $psi.StandardErrorEncoding = [System.Text.Encoding]::UTF8

    $proc = New-Object System.Diagnostics.Process
    $proc.StartInfo = $psi
    [void]$proc.Start()

    $utf8NoBom = New-Object System.Text.UTF8Encoding($false)
    $sw = New-Object System.IO.StreamWriter($proc.StandardInput.BaseStream, $utf8NoBom)
    $sw.Write($PromptText)
    $sw.Flush()
    $sw.Close()

    $stdout = $proc.StandardOutput.ReadToEnd()
    $stderr = $proc.StandardError.ReadToEnd()
    $proc.WaitForExit()

    return [PSCustomObject]@{
        ExitCode = $proc.ExitCode
        Stdout   = $stdout
        Stderr   = $stderr
    }
}

function Parse-RealStreamJson {
    param([string]$RawStdout)
    $totalTools = 0
    $locateTools = 0
    $sawFirstEdit = $false
    $inputTokens = 0
    $turnInputFallback = 0
    $durationMs = 0
    $resultText = ""
    $isError = $false

    foreach ($line in ($RawStdout -split "\r?\n")) {
        $t = $line.Trim()
        if ($t -eq "") { continue }
        try { $obj = $t | ConvertFrom-Json } catch { continue }

        if ($obj.type -eq "assistant" -and $obj.message) {
            if ($obj.message.content) {
                foreach ($block in $obj.message.content) {
                    if ($block.type -eq "tool_use") {
                        $totalTools++
                        if (-not $sawFirstEdit) {
                            $isBashEdit = ($block.name -eq "Bash" -and $block.input -and $block.input.command -match '(sed\s+-i|python\s+-c|powershell\s+-Command)')
                            if ($block.name -eq "Edit" -or $block.name -eq "Write" -or $isBashEdit) {
                                $sawFirstEdit = $true
                            } else {
                                $locateTools++
                            }
                        }
                    }
                }
            }
            if ($obj.message.usage) {
                $u = $obj.message.usage
                $turnInputFallback += [int]($u.input_tokens) + [int]($u.cache_creation_input_tokens) + [int]($u.cache_read_input_tokens)
            }
        } elseif ($obj.type -eq "result") {
            if ($obj.is_error -eq $true) { $isError = $true }
            if ($obj.result) { $resultText = [string]$obj.result }
            if ($obj.duration_ms) { $durationMs = [int]$obj.duration_ms }
            if ($obj.usage) {
                $u = $obj.usage
                $inputTokens = [int]($u.input_tokens) + [int]($u.cache_creation_input_tokens) + [int]($u.cache_read_input_tokens)
            }
        }
    }

    if ($inputTokens -eq 0 -and $turnInputFallback -gt 0) {
        $inputTokens = $turnInputFallback
    }

    return [PSCustomObject]@{
        LocateTools = $locateTools
        TotalTools  = $totalTools
        InputTokens = $inputTokens
        DurationMs  = $durationMs
        ResultText  = $resultText
        IsError     = $isError
    }
}

Initialize-MsvcEnv

$results = New-Object System.Collections.Generic.List[object]
if (Test-Path $CsvPath) {
    foreach ($existing in (Import-Csv $CsvPath)) {
        $results.Add($existing)
    }
}

$utf8 = New-Object System.Text.UTF8Encoding($false)

foreach ($taskId in $Tasks) {
    for ($r = 1; $r -le $Runs; $r++) {
        foreach ($grp in @("D", "C")) {
            $workDir = Join-Path $WorkRoot ("{0}_{1}_r{2}" -f $taskId, $grp, $r)
            New-CleanWorkdir -DirPath $workDir
            Apply-BugToWorkdir -DirPath $workDir -TaskId $taskId

            $pre = Run-CargoTest -DirPath $workDir
            if ($pre.ExitCode -eq 0) {
                throw "Pre-check FAILED: bug for $taskId did not fail cargo test!"
            }

            $excerpt = Extract-FailureExcerpt -TestOutput $pre.Combined
            $prompt = Build-Prompt -DirPath $workDir -TaskId $taskId -Group $grp -FailureExcerpt $excerpt

            Write-Host ("[{0} | Run {1}/{2} | Group {3}] Running claude -p (real bug + Bash)..." -f $taskId, $r, $Runs, $grp)
            $res = Invoke-ClaudeRealEval -WorkDir $workDir -PromptText $prompt
            $rawPath = Join-Path $RunsDir ("{0}_{1}_r{2}.jsonl" -f $taskId, $grp, $r)
            $txtPath = Join-Path $RunsDir ("{0}_{1}_r{2}.txt" -f $taskId, $grp, $r)
            [System.IO.File]::WriteAllText($rawPath, $res.Stdout, $utf8)

            if ($res.ExitCode -ne 0) {
                throw ("claude -p failed (exit {0}) at {1} {2} r{3}: {4}" -f $res.ExitCode, $taskId, $grp, $r, $res.Stderr)
            }
            $parsed = Parse-RealStreamJson -RawStdout $res.Stdout
            if ($parsed.IsError) {
                throw ("claude -p returned is_error=true at {0} {1} r{2}: {3}" -f $taskId, $grp, $r, $parsed.ResultText)
            }
            [System.IO.File]::WriteAllText($txtPath, $parsed.ResultText, $utf8)

            # Objective grading: run real cargo test in workDir!
            $post = Run-CargoTest -DirPath $workDir
            $solved = if ($post.ExitCode -eq 0) { 1 } else { 0 }

            if (-not $KeepWorkdirs) {
                Remove-Item -Recurse -Force $workDir -ErrorAction SilentlyContinue
            }

            $results.RemoveAll({
                param($row)
                $row.task_id -eq $taskId -and [int]$row.run_no -eq $r -and $row.group -eq $grp
            }) | Out-Null

            $results.Add([PSCustomObject]@{
                task_id              = $taskId
                run_no               = $r
                group                = $grp
                client               = "claude-code($Effort)"
                solved               = $solved
                tool_calls_to_locate = $parsed.LocateTools
                total_tool_calls     = $parsed.TotalTools
                input_tokens         = $parsed.InputTokens
                duration_ms          = $parsed.DurationMs
                notes                = "real-bug+bash"
            })

            Write-Host ("  -> solved={0} (cargo exit={1}), locate_tools={2}, total_tools={3}, input_tokens={4}, duration={5}ms" -f `
                $solved, $post.ExitCode, $parsed.LocateTools, $parsed.TotalTools, $parsed.InputTokens, $parsed.DurationMs)
        }
    }
}

$results | Sort-Object task_id, {[int]$_.run_no}, group | Export-Csv -Path $CsvPath -NoTypeInformation -Encoding UTF8
Write-Host "Saved $CsvPath"
