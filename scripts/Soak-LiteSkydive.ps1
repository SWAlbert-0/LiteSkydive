param(
    [string]$ExePath = (Join-Path (Split-Path -Parent $PSScriptRoot) "src-tauri\target\release\liteskydive.exe"),
    [ValidateRange(1, 1440)][int]$DurationMinutes = 30,
    [ValidateRange(1, 3600)][int]$IntervalSeconds = 15,
    [string]$OutReport = (Join-Path (Split-Path -Parent $PSScriptRoot) "docs\iterations.local\eval\reports\round16-soak.json"),
    [switch]$LaunchIfNotRunning,
    [switch]$StopOnExit,
    [ValidateRange(0, 2147483647)][int]$ProcessId = 0
)

$ErrorActionPreference = "Stop"

if (-not (Test-Path $ExePath)) {
    throw "Executable not found: $ExePath"
}

$logPath = Join-Path $env:APPDATA "LiteSkydive\agent.log"
$initialLogLines = if (Test-Path $logPath) { [System.IO.File]::ReadAllLines($logPath, [System.Text.Encoding]::UTF8).Length } else { 0 }

$launchedByScript = $false
$ExePath = (Resolve-Path -LiteralPath $ExePath).Path
$exeHash = (Get-FileHash -LiteralPath $ExePath -Algorithm SHA256).Hash
if ($ProcessId) {
    $proc = Get-Process -Id $ProcessId -ErrorAction Stop
    if ($proc.Path -ne $ExePath) { throw 'Selected PID does not match the requested executable.' }
} else {
    $proc = Get-Process -Name "liteskydive" -ErrorAction SilentlyContinue |
        Where-Object { $_.Path -eq $ExePath } | Select-Object -First 1
}
if (-not $proc -and $LaunchIfNotRunning) {
    $proc = Start-Process -FilePath $ExePath -WorkingDirectory (Split-Path -Parent $ExePath) -PassThru
    $launchedByScript = $true
    Start-Sleep -Seconds 3
}
if (-not $proc) {
    throw "liteskydive.exe is not running. Start it or pass -LaunchIfNotRunning."
}

if ($proc.HasExited -or $proc.Path -ne $ExePath) { throw 'Candidate process exited or its identity changed.' }
$startedAt = $proc.StartTime.ToUniversalTime()
$totalSeconds = $DurationMinutes * 60
$startTime = Get-Date
$elapsed = [System.Diagnostics.Stopwatch]::StartNew()
$samples = New-Object System.Collections.Generic.List[object]
$prevCpu = $proc.CPU
$prevTime = 0.0
$exitUnexpected = $false

while ($true) {
    $cur = Get-Process -Id $proc.Id -ErrorAction SilentlyContinue
    if (-not $cur -or $cur.Path -ne $ExePath -or $cur.StartTime.ToUniversalTime() -ne $startedAt) {
        $exitUnexpected = $true
        break
    }
    $now = Get-Date
    $seconds = $elapsed.Elapsed.TotalSeconds
    $dt = $seconds - $prevTime
    $dCpu = if ($null -ne $cur.CPU -and $null -ne $prevCpu) { $cur.CPU - $prevCpu } else { 0.0 }
    $cpuPct = if ($dt -gt 0.01) { [Math]::Round(($dCpu / ($dt * [Environment]::ProcessorCount)) * 100.0, 2) } else { 0.0 }
    $prevCpu = $cur.CPU
    $prevTime = $seconds

    $samples.Add([pscustomobject]@{
        timestampUtc = $now.ToUniversalTime().ToString("o")
        elapsedSec = [Math]::Round($seconds, 1)
        workingSetMB = [Math]::Round($cur.WorkingSet64 / 1MB, 2)
        privateMemoryMB = [Math]::Round($cur.PrivateMemorySize64 / 1MB, 2)
        handles = $cur.HandleCount
        threads = $cur.Threads.Count
        cpuPct = $cpuPct
    })

    $remaining = $totalSeconds - $seconds
    if ($remaining -le 0) { break }
    Start-Sleep -Milliseconds ([int][Math]::Ceiling(1000 * [Math]::Min([double]$IntervalSeconds, $remaining)))
}
$elapsed.Stop()

$newLogLines = @()
if (Test-Path $logPath) {
    $allLines = @([System.IO.File]::ReadAllLines($logPath, [System.Text.Encoding]::UTF8))
    if ($allLines.Count -gt $initialLogLines) {
        $newLogLines = $allLines[$initialLogLines..($allLines.Count - 1)]
    }
}

$reconnects = ($newLogLines | Select-String -Pattern "reconnect|轮转|DXGI_ERROR_ACCESS_LOST" -AllMatches).Count
$inputAnomalies = ($newLogLines | Select-String -Pattern "SendInput|stale_input|UIPI BLOCKED|move_unverified|click_unverified|cursor_position_mismatch|线程异常|panic" -AllMatches).Count

if ($launchedByScript -and $StopOnExit -and !$proc.HasExited) {
    $proc.Kill()
    [void]$proc.WaitForExit(5000)
}

$wsVals = $samples | ForEach-Object { $_.workingSetMB }
$pmVals = $samples | ForEach-Object { $_.privateMemoryMB }
$cpuVals = $samples | ForEach-Object { $_.cpuPct }

$summary = [ordered]@{
    exePath = $ExePath
    exeSha256 = $exeHash
    processId = $proc.Id
    processStartedUtc = $startedAt.ToString("o")
    startedUtc = $startTime.ToUniversalTime().ToString("o")
    endedUtc = (Get-Date).ToUniversalTime().ToString("o")
    durationRequestedMin = $DurationMinutes
    durationActualSec = [Math]::Round($elapsed.Elapsed.TotalSeconds, 1)
    sampleCount = $samples.Count
    unexpectedExit = $exitUnexpected
    workingSetMB = [ordered]@{
        start = if ($wsVals.Count) { $wsVals[0] } else { $null }
        end = if ($wsVals.Count) { $wsVals[-1] } else { $null }
        max = if ($wsVals.Count) { ($wsVals | Measure-Object -Maximum).Maximum } else { $null }
    }
    privateMemoryMB = [ordered]@{
        start = if ($pmVals.Count) { $pmVals[0] } else { $null }
        end = if ($pmVals.Count) { $pmVals[-1] } else { $null }
        max = if ($pmVals.Count) { ($pmVals | Measure-Object -Maximum).Maximum } else { $null }
    }
    cpuPct = [ordered]@{
        avg = if ($cpuVals.Count) { [Math]::Round(($cpuVals | Measure-Object -Average).Average, 2) } else { $null }
        max = if ($cpuVals.Count) { ($cpuVals | Measure-Object -Maximum).Maximum } else { $null }
    }
    reconnectCount = $reconnects
    inputAnomalyCount = $inputAnomalies
    samples = $samples
}

$outDir = Split-Path -Parent $OutReport
if (-not (Test-Path $outDir)) {
    New-Item -ItemType Directory -Force -Path $outDir | Out-Null
}
$summary | ConvertTo-Json -Depth 6 | Set-Content -Path $OutReport -Encoding UTF8
Write-Output ($summary | ConvertTo-Json -Depth 4)
if ($exitUnexpected -or $elapsed.Elapsed.TotalSeconds -lt $totalSeconds) {
    throw "Process exited or changed before the requested duration. See $OutReport"
}
