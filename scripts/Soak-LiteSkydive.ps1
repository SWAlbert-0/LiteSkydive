param(
    [string]$ExePath = (Join-Path (Split-Path -Parent $PSScriptRoot) "src-tauri\target\release\liteskydive.exe"),
    [int]$DurationMinutes = 30,
    [int]$IntervalSeconds = 15,
    [string]$OutReport = (Join-Path (Split-Path -Parent $PSScriptRoot) "docs\iterations.local\eval\reports\round16-soak.json"),
    [switch]$LaunchIfNotRunning,
    [switch]$StopOnExit
)

$ErrorActionPreference = "Stop"

if (-not (Test-Path $ExePath)) {
    throw "Executable not found: $ExePath"
}

$logPath = Join-Path $env:APPDATA "LiteSkydive\agent.log"
$initialLogLines = if (Test-Path $logPath) { (Get-Content $logPath).Count } else { 0 }

$launchedByScript = $false
$proc = Get-Process -Name "liteskydive" -ErrorAction SilentlyContinue | Select-Object -First 1
if (-not $proc -and $LaunchIfNotRunning) {
    $proc = Start-Process -FilePath $ExePath -WorkingDirectory (Split-Path -Parent $ExePath) -PassThru
    $launchedByScript = $true
    Start-Sleep -Seconds 3
}
if (-not $proc) {
    throw "liteskydive.exe is not running. Start it or pass -LaunchIfNotRunning."
}

$totalSeconds = [Math]::Max(1, $DurationMinutes * 60)
$startTime = Get-Date
$deadline = $startTime.AddSeconds($totalSeconds)
$samples = New-Object System.Collections.Generic.List[object]
$prevCpu = $proc.CPU
$prevTime = $startTime
$exitUnexpected = $false

while ((Get-Date) -lt $deadline) {
    $cur = Get-Process -Id $proc.Id -ErrorAction SilentlyContinue
    if (-not $cur) {
        $exitUnexpected = $true
        break
    }
    $now = Get-Date
    $dt = ($now - $prevTime).TotalSeconds
    $dCpu = if ($null -ne $cur.CPU -and $null -ne $prevCpu) { $cur.CPU - $prevCpu } else { 0.0 }
    $cpuPct = if ($dt -gt 0.01) { [Math]::Round(($dCpu / ($dt * [Environment]::ProcessorCount)) * 100.0, 2) } else { 0.0 }
    $prevCpu = $cur.CPU
    $prevTime = $now

    $samples.Add([pscustomobject]@{
        timestampUtc = $now.ToUniversalTime().ToString("o")
        elapsedSec = [Math]::Round(($now - $startTime).TotalSeconds, 1)
        workingSetMB = [Math]::Round($cur.WorkingSet64 / 1MB, 2)
        privateMemoryMB = [Math]::Round($cur.PrivateMemorySize64 / 1MB, 2)
        handles = $cur.HandleCount
        threads = $cur.Threads.Count
        cpuPct = $cpuPct
    })

    $remaining = ($deadline - (Get-Date)).TotalSeconds
    if ($remaining -le 0) { break }
    Start-Sleep -Seconds ([Math]::Min($IntervalSeconds, [Math]::Ceiling($remaining)))
}

$newLogLines = @()
if (Test-Path $logPath) {
    $allLines = Get-Content $logPath
    if ($allLines.Count -gt $initialLogLines) {
        $newLogLines = $allLines[$initialLogLines..($allLines.Count - 1)]
    }
}

$reconnects = ($newLogLines | Select-String -Pattern "reconnect|轮转|DXGI_ERROR_ACCESS_LOST" -AllMatches).Count
$inputAnomalies = ($newLogLines | Select-String -Pattern "SendInput|stale_input|UIPI BLOCKED|线程异常|panic" -AllMatches).Count

if ($launchedByScript -and $StopOnExit) {
    Stop-Process -Id $proc.Id -Force -ErrorAction SilentlyContinue
}

$wsVals = $samples | ForEach-Object { $_.workingSetMB }
$pmVals = $samples | ForEach-Object { $_.privateMemoryMB }
$cpuVals = $samples | ForEach-Object { $_.cpuPct }

$summary = [ordered]@{
    exePath = $ExePath
    exeSha256 = (Get-FileHash $ExePath -Algorithm SHA256).Hash
    startedUtc = $startTime.ToUniversalTime().ToString("o")
    endedUtc = (Get-Date).ToUniversalTime().ToString("o")
    durationRequestedMin = $DurationMinutes
    durationActualSec = [Math]::Round(((Get-Date) - $startTime).TotalSeconds, 1)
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
