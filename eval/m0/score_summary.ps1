param(
    [string]$CsvPath = (Join-Path $PSScriptRoot "scoreboard.csv")
)

if (-not (Test-Path $CsvPath)) {
    Write-Error "Khong tim thay file: $CsvPath"
    exit 1
}

$rows = Import-Csv -Path $CsvPath
$filled = $rows | Where-Object {
    $_.solved -ne "" -and $_.tool_calls_to_locate -ne "" -and $_.input_tokens -ne ""
}

if ($filled.Count -eq 0) {
    Write-Output "Chua co du lieu dien trong $CsvPath (0/$($rows.Count) dong da dien)."
    Write-Output "Hay dien cot solved (0/1), tool_calls_to_locate, input_tokens cho T1..T5 roi chay lai."
    exit 0
}

Write-Output "=== TONG HOP EVAL M0 ($($filled.Count)/$($rows.Count) luot da cham) ==="

$tasks = $filled | Select-Object -ExpandProperty task_id -Unique | Sort-Object
$cWinOrTie = 0
$totalTasksCompared = 0

foreach ($t in $tasks) {
    $cRows = $filled | Where-Object { $_.task_id -eq $t -and $_.group -eq "C" }
    $dRows = $filled | Where-Object { $_.task_id -eq $t -and $_.group -eq "D" }

    if ($cRows.Count -gt 0 -and $dRows.Count -gt 0) {
        $totalTasksCompared++
        $cTools = ($cRows | ForEach-Object { [double]$_.tool_calls_to_locate } | Measure-Object -Average).Average
        $dTools = ($dRows | ForEach-Object { [double]$_.tool_calls_to_locate } | Measure-Object -Average).Average
        $cTok   = ($cRows | ForEach-Object { [double]$_.input_tokens } | Measure-Object -Average).Average
        $dTok   = ($dRows | ForEach-Object { [double]$_.input_tokens } | Measure-Object -Average).Average
        $cSolved = ($cRows | ForEach-Object { [double]$_.solved } | Measure-Object -Average).Average * 100
        $dSolved = ($dRows | ForEach-Object { [double]$_.solved } | Measure-Object -Average).Average * 100

        $win = $cTools -le $dTools
        if ($win) { $cWinOrTie++ }
        $tag = if ($win) { "C_WIN_OR_TIE" } else { "D_BETTER" }

        Write-Output ("[{0}] C: solved={1:N0}%, avg_tools={2:N2}, avg_tokens={3:N0} | D: solved={4:N0}%, avg_tools={5:N2}, avg_tokens={6:N0} => {7}" -f `
            $t, $cSolved, $cTools, $cTok, $dSolved, $dTools, $dTok, $tag)
    }
}

$allC = $filled | Where-Object { $_.group -eq "C" }
$allD = $filled | Where-Object { $_.group -eq "D" }

if ($allC.Count -gt 0 -and $allD.Count -gt 0) {
    $avgTokC = ($allC | ForEach-Object { [double]$_.input_tokens } | Measure-Object -Average).Average
    $avgTokD = ($allD | ForEach-Object { [double]$_.input_tokens } | Measure-Object -Average).Average
    $avgToolsC = ($allC | ForEach-Object { [double]$_.tool_calls_to_locate } | Measure-Object -Average).Average
    $avgToolsD = ($allD | ForEach-Object { [double]$_.tool_calls_to_locate } | Measure-Object -Average).Average

    Write-Output ""
    Write-Output ("Trung binh toan bo -> C: tools={0:N2}, tokens={1:N0} | D: tools={2:N2}, tokens={3:N0}" -f $avgToolsC, $avgTokC, $avgToolsD, $avgTokD)

    $gateTools = ($totalTasksCompared -ge 5) -and ($cWinOrTie -ge 3)
    $gateTokens = $avgTokC -lt $avgTokD

    if ($gateTools -and $gateTokens) {
        Write-Output "KET LUAN GO/NO-GO: GO (Dat nguong >= 3/5 tac vu va giam token dau vao)"
    } else {
        Write-Output ("KET LUAN GO/NO-GO: CHUA DAT / CAN THEM DU LIEU (C thang/hoa={0}/{1}, giam token={2})" -f $cWinOrTie, $totalTasksCompared, $gateTokens)
    }
}
