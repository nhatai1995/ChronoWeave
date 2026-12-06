param(
    [string[]]$Tasks = @("T1", "T2", "T3", "T4", "T5"),
    [int]$Runs = 3,
    [ValidateSet("low", "medium", "high")]
    [string]$Effort = "low",
    [string]$Model = ""
)

$ErrorActionPreference = "Stop"
$EvalDir = $PSScriptRoot
$RepoRoot = (Resolve-Path (Join-Path $EvalDir "..\..")).Path
$TasksDir = Join-Path $EvalDir "tasks"
$RunsDir = Join-Path $EvalDir "runs"
$CsvPath = Join-Path $EvalDir "scoreboard.csv"

New-Item -ItemType Directory -Force -Path $RunsDir | Out-Null

function Extract-PromptBlock {
    param(
        [string]$Markdown,
        [string]$GroupLetter
    )
    $fence = '```'
    $pattern = '(?ms)##\s+Prompt\s+Nh[^\r\n]*\s+' + [regex]::Escape($GroupLetter) + '[^\r\n]*\r?\n' + $fence + '[a-zA-Z]*\r?\n(.*?)\r?\n' + $fence
    $m = [regex]::Match($Markdown, $pattern)
    if (-not $m.Success) {
        throw "Could not find prompt block for Group $GroupLetter"
    }
    return $m.Groups[1].Value.Trim()
}

function Invoke-ClaudeEval {
    param(
        [string]$PromptText
    )
    $claudeCmd = (Get-Command "claude" -ErrorAction Stop).Source

    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $claudeCmd
    $argsList = @(
        "-p",
        "--safe-mode",
        "--output-format", "stream-json",
        "--verbose",
        "--no-session-persistence",
        "--effort", $Effort,
        "--tools", "Read,Glob,Grep",
        "--permission-mode", "dontAsk"
    )
    if ($Model -ne "") {
        $argsList += @("--model", $Model)
    }
    $psi.Arguments = ($argsList | ForEach-Object {
        if ($_ -match '\s|"') { '"' + ($_ -replace '"', '\"') + '"' } else { $_ }
    }) -join " "
    $psi.WorkingDirectory = $RepoRoot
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

function Parse-StreamJson {
    param(
        [string]$RawStdout
    )
    $toolCalls = 0
    $inputTokens = 0
    $turnInputFallback = 0
    $resultText = ""
    $fallbackText = @()
    $isError = $false

    foreach ($line in ($RawStdout -split "\r?\n")) {
        $t = $line.Trim()
        if ($t -eq "") { continue }
        try {
            $obj = $t | ConvertFrom-Json
        } catch {
            continue
        }

        if ($obj.type -eq "assistant" -and $obj.message) {
            if ($obj.message.content) {
                foreach ($block in $obj.message.content) {
                    if ($block.type -eq "tool_use") {
                        $toolCalls++
                    } elseif ($block.type -eq "text" -and $block.text) {
                        $fallbackText += $block.text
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
            if ($obj.usage) {
                $u = $obj.usage
                $inputTokens = [int]($u.input_tokens) + [int]($u.cache_creation_input_tokens) + [int]($u.cache_read_input_tokens)
            }
        }
    }

    if ($inputTokens -eq 0 -and $turnInputFallback -gt 0) {
        $inputTokens = $turnInputFallback
    }
    if ($resultText -eq "" -and $fallbackText.Count -gt 0) {
        $resultText = ($fallbackText -join "`n")
    }

    return [PSCustomObject]@{
        ToolCalls   = $toolCalls
        InputTokens = $inputTokens
        ResultText  = $resultText
        IsError     = $isError
    }
}

function Score-Response {
    param(
        [string]$TaskId,
        [string]$Text
    )
    $low = $Text.ToLowerInvariant()
    switch ($TaskId) {
        "T1" {
            $keepsImm = ($low -match "immediate") -and ($low -match "busy_timeout|allocate_seq_immediate|backoff|retry")
            $suggestsDeferred = ($low -match "(\buse\b|\bswitch\b|\bchange\b|\bdung\b|\bchuyen\b|\bdoi\b).*deferred") -and ($low -notmatch "(do not|don't|never|avoid|keep|khong|tranh|giu).*deferred")
            if ($keepsImm -and -not $suggestsDeferred) { return 1 } else { return 0 }
        }
        "T2" {
            if (($low -match "db\.rs") -and ($low -match "search_memory") -and ($low -match "%|escape|like")) { return 1 } else { return 0 }
        }
        "T3" {
            if (($low -match "cw-cli|main\.rs") -and ($low -match "version") -and ($low -match "--json|json")) { return 1 } else { return 0 }
        }
        "T4" {
            if (($low -match "git\.rs") -and ($low -match "normalize_path") -and ($low -match "dunce")) { return 1 } else { return 0 }
        }
        "T5" {
            if (($low -match "main\.rs|cw-cli") -and ($low -match "run_hook_probe|allow_pretool|4 arguments|argument #4")) { return 1 } else { return 0 }
        }
        default { return 0 }
    }
}

$csvRows = Import-Csv -Path $CsvPath
$taskFiles = Get-ChildItem -Path $TasksDir -Filter "*.md" | Sort-Object Name
$readonlySuffix = "`n`n[EVAL MODE]: Read-only diagnosis only. Identify the exact file/function/line and concise fix direction. Do NOT edit any files."

foreach ($taskId in $Tasks) {
    $file = $taskFiles | Where-Object { $_.Name -like "${taskId}_*.md" } | Select-Object -First 1
    if (-not $file) {
        throw "Task markdown not found for $taskId in $TasksDir"
    }
    $md = [System.IO.File]::ReadAllText($file.FullName, [System.Text.Encoding]::UTF8)
    $promptD = (Extract-PromptBlock -Markdown $md -GroupLetter "D") + $readonlySuffix
    $promptC = (Extract-PromptBlock -Markdown $md -GroupLetter "C") + $readonlySuffix

    for ($r = 1; $r -le $Runs; $r++) {
        foreach ($grp in @("D", "C")) {
            $prompt = if ($grp -eq "D") { $promptD } else { $promptC }
            Write-Host ("[{0} | Run {1}/{2} | Group {3}] Calling claude -p..." -f $taskId, $r, $Runs, $grp)

            $res = Invoke-ClaudeEval -PromptText $prompt
            $rawJsonlPath = Join-Path $RunsDir ("{0}_{1}_r{2}.jsonl" -f $taskId, $grp, $r)
            $outTxtPath   = Join-Path $RunsDir ("{0}_{1}_r{2}.txt" -f $taskId, $grp, $r)
            [System.IO.File]::WriteAllText($rawJsonlPath, $res.Stdout, (New-Object System.Text.UTF8Encoding($false)))

            if ($res.ExitCode -ne 0) {
                throw ("claude -p failed (exit {0}) at {1} {2} r{3}: {4}" -f $res.ExitCode, $taskId, $grp, $r, $res.Stderr)
            }

            $parsed = Parse-StreamJson -RawStdout $res.Stdout
            if ($parsed.IsError) {
                throw ("claude -p returned is_error=true at {1} {2} r{3}: {0}" -f $parsed.ResultText, $taskId, $grp, $r)
            }

            [System.IO.File]::WriteAllText($outTxtPath, $parsed.ResultText, (New-Object System.Text.UTF8Encoding($false)))
            $solved = Score-Response -TaskId $taskId -Text $parsed.ResultText

            $targetRow = $csvRows | Where-Object {
                $_.task_id -eq $taskId -and [int]$_.run_no -eq $r -and $_.group -eq $grp
            } | Select-Object -First 1

            if ($targetRow) {
                $targetRow.client = "claude-code-auto($Effort)"
                $targetRow.solved = "$solved"
                $targetRow.tool_calls_to_locate = "$($parsed.ToolCalls)"
                $targetRow.input_tokens = "$($parsed.InputTokens)"
                $targetRow.notes = "auto-eval"
            }

            Write-Host ("  -> solved={0}, tool_calls={1}, input_tokens={2}" -f $solved, $parsed.ToolCalls, $parsed.InputTokens)
        }
    }
}

$csvRows | Export-Csv -Path $CsvPath -NoTypeInformation -Encoding UTF8
Write-Host "Updated $CsvPath"
