param(
    [string]$CsvPath = (Join-Path $PSScriptRoot "scoreboard_real.csv")
)

if (-not (Test-Path $CsvPath)) {
    Write-Error "Not found: $CsvPath"
    exit 1
}

$rows = Import-Csv -Path $CsvPath
if ($rows.Count -eq 0) {
    Write-Output "No rows in $CsvPath"
    exit 0
}

Write-Output "=== REAL-BUG + BASH EVAL SUMMARY ($($rows.Count) runs) ==="

$tasks = $rows | Select-Object -ExpandProperty task_id -Unique | Sort-Object
$cWins = 0
$compared = 0

foreach ($t in $tasks) {
    $cRows = $rows | Where-Object { $_.task_id -eq $t -and $_.group -eq "C" }
    $dRows = $rows | Where-Object { $_.task_id -eq $t -and $_.group -eq "D" }
    if ($cRows.Count -gt 0 -and $dRows.Count -gt 0) {
        $compared++
        $cSol = ($cRows | ForEach-Object { [double]$_.solved } | Measure-Object -Average).Average * 100
        $dSol = ($dRows | ForEach-Object { [double]$_.solved } | Measure-Object -Average).Average * 100
        $cLoc = ($cRows | ForEach-Object { [double]$_.tool_calls_to_locate } | Measure-Object -Average).Average
        $dLoc = ($dRows | ForEach-Object { [double]$_.tool_calls_to_locate } | Measure-Object -Average).Average
        $cTot = ($cRows | ForEach-Object { [double]$_.total_tool_calls } | Measure-Object -Average).Average
        $dTot = ($dRows | ForEach-Object { [double]$_.total_tool_calls } | Measure-Object -Average).Average
        $cTok = ($cRows | ForEach-Object { [double]$_.input_tokens } | Measure-Object -Average).Average
        $dTok = ($dRows | ForEach-Object { [double]$_.input_tokens } | Measure-Object -Average).Average

        $win = ($cSol -ge $dSol) -and ($cLoc -le $dLoc)
        if ($win) { $cWins++ }
        $tag = if ($win) { "C_WIN_OR_TIE" } else { "D_BETTER" }

        Write-Output ("[{0}] C: solved={1:N0}%, locate={2:N2}, total={3:N2}, tokens={4:N0} | D: solved={5:N0}%, locate={6:N2}, total={7:N2}, tokens={8:N0} => {9}" -f `
            $t, $cSol, $cLoc, $cTot, $cTok, $dSol, $dLoc, $dTot, $dTok, $tag)
    }
}

$allC = $rows | Where-Object { $_.group -eq "C" }
$allD = $rows | Where-Object { $_.group -eq "D" }
if ($allC.Count -gt 0 -and $allD.Count -gt 0) {
    $avgSolC = ($allC | ForEach-Object { [double]$_.solved } | Measure-Object -Average).Average * 100
    $avgSolD = ($allD | ForEach-Object { [double]$_.solved } | Measure-Object -Average).Average * 100
    $avgLocC = ($allC | ForEach-Object { [double]$_.tool_calls_to_locate } | Measure-Object -Average).Average
    $avgLocD = ($allD | ForEach-Object { [double]$_.tool_calls_to_locate } | Measure-Object -Average).Average
    $avgTotC = ($allC | ForEach-Object { [double]$_.total_tool_calls } | Measure-Object -Average).Average
    $avgTotD = ($allD | ForEach-Object { [double]$_.total_tool_calls } | Measure-Object -Average).Average
    $avgTokC = ($allC | ForEach-Object { [double]$_.input_tokens } | Measure-Object -Average).Average
    $avgTokD = ($allD | ForEach-Object { [double]$_.input_tokens } | Measure-Object -Average).Average

    Write-Output ""
    Write-Output ("Overall C: solved={0:N0}%, locate={1:N2}, total={2:N2}, tokens={3:N0}" -f $avgSolC, $avgLocC, $avgTotC, $avgTokC)
    Write-Output ("Overall D: solved={0:N0}%, locate={1:N2}, total={2:N2}, tokens={3:N0}" -f $avgSolD, $avgLocD, $avgTotD, $avgTokD)
    Write-Output ("Go/No-Go Check: C_WIN_OR_TIE={0}/{1}, token_delta={2:N0}" -f $cWins, $compared, ($avgTokC - $avgTokD))
}
