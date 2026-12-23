[CmdletBinding()]
param([string]$Log = (Join-Path $env:APPDATA 'LiteSkydive\agent.log'))

$ErrorActionPreference = 'Stop'

function Get-LiteSkydivePercentile([long[]]$Values, [double]$Percentile) {
    if ($null -eq $Values -or $Values.Count -eq 0) { return $null }
    $sorted = @($Values | Sort-Object)
    return $sorted[[int][math]::Ceiling($sorted.Count * $Percentile) - 1]
}

function New-LiteSkydiveRun($Start, $Id) {
    @{
        Start=$Start; Id=$Id; End=$null; Outcome='incomplete'; Incoming=$false
        Samples=@{}; LegacyFirst=@(); LegacyTurns=0; Turns=0; Observations=0
        Discards=@{}; Probes=@{}; LocalHovers=@{}; Traced=$false; Corrections=0; Navigation=0; Center=0
        Seen=@{}; LastRequest=$null; Results=@{}; Summary=@{}
        GoalLookup=$null; Queries=@{}; Replans=@{}; ReplanStopped=$false; RejectedEntries=@{}; Paths=@{}
        Totals=@{}; Missing=@{}; LegacyRetries=$null; Cold=0; Reused=0; SessionKnown=$false
    }
}

# First output includes network transit. FirstAct means tool arguments ready, not
# successful native input. Timings are independent wall clocks and may overlap.
$stages = [ordered]@{
    first_out_ms='First'; first_act_ms='FirstAct'; first_input_ms='FirstInput'
    observe_ms='Observe'; cap_ms='Cap'; encode_ms='Encode'; ocr_queue_ms='OcrQueue'
    ocr_ms='Ocr'; uia_ms='Uia'; probe_ms='Probe'; send_ms='Send'; headers_ms='Headers'
    response_ms='Response'; review_ms='Review'; exec_ms='Exec'; wait_ms='Wait'
    verify_ms='Verify'; end_ms='TurnEnd'
}

function Add-LiteSkydiveTurn($Run, $Fields) {
    $legacy = !$Fields.ContainsKey('request')
    $request = if ($legacy) { $Run.LastRequest } else { $Fields.request }
    if ($request -and $Run.Seen.ContainsKey($request)) { return }
    if ($request) { $Run.Seen[$request] = $true }
    $Run.Observations++
    $sent = $Fields.sent -ne 'false'
    if ($Fields.outcome) { $Run.Results[$Fields.outcome]++ }
    if ($sent) {
        $Run.Turns++
        if ($Fields.session -eq 'cold') { $Run.Cold++; $Run.SessionKnown = $true }
        if ($Fields.session -eq 'reused') { $Run.Reused++; $Run.SessionKnown = $true }
        foreach ($name in 'in','out','cache','retries') {
            if ($Fields[$name] -notmatch '^\d+$') { $Run.Missing[$name] = $true; continue }
            # Legacy reconnect counts are cumulative within a task. New ones are deltas.
            if ($legacy -and $name -eq 'retries') {
                $Run.LegacyRetries = [math]::Max([long]$Run.LegacyRetries, [long]$Fields[$name])
            } else {
                $Run.Totals[$name] += [long]$Fields[$name]
            }
        }
    }
    if ($legacy) {
        # Older desktop loops emitted placeholder zeros before execution. The
        # original HTTP markers both measured receipt of headers, before parsing.
        foreach ($name in 'review_ms','exec_ms') {
            if ($Fields[$name] -eq '0') { $Fields.Remove($name) }
        }
        if ($Fields.role -eq 'fast_eye') {
            $Fields.headers_ms = $Fields.first_out_ms
            foreach ($name in 'first_out_ms','first_act_ms','send_ms') { $Fields.Remove($name) }
        } else {
            $Fields.response_ms = $Fields.end_ms
        }
        $Fields.Remove('end_ms')
    }
    foreach ($name in $stages.Keys) {
        if ($Fields[$name] -match '^\d+$') {
            if (!$Run.Samples.ContainsKey($name)) { $Run.Samples[$name] = @() }
            $Run.Samples[$name] += [long]$Fields[$name]
        }
    }
}

function Get-LiteSkydiveMetrics($Run) {
    $summary = $Run.Summary
    $complete = $summary.unknown_calls -eq '0'
    if (!$Run.Observations) { $Run.Samples.first_out_ms = $Run.LegacyFirst }
    $result = [ordered]@{
        TaskId = $Run.Id
        StartUnix = $Run.Start
        Seconds = $(if ($null -ne $Run.End) { $Run.End - $Run.Start })
        DurationMs = $(if ($summary.duration_ms -match '^\d+$') { [long]$summary.duration_ms })
        TaskFirstInputMs = $(if ($summary.first_input_ms -match '^\d+$') { [long]$summary.first_input_ms })
        Observations = $(if ($Run.Observations) { $Run.Observations })
        Turns = $(if ($Run.Observations) { $Run.Turns } else { $Run.LegacyTurns })
    }
    foreach ($name in $stages.Keys) {
        $prefix = $stages[$name]
        $samples = $Run.Samples[$name]
        $result["${prefix}P50ms"] = Get-LiteSkydivePercentile $samples 0.5
        $result["${prefix}P95ms"] = Get-LiteSkydivePercentile $samples 0.95
    }
    # Primary calls and the full foreground task are separate scopes. A partial
    # total is exposed only as Known*, never as the whole task's bill.
    $result.InputTokens = if (!$Run.Missing.in) { $Run.Totals.in }
    $result.OutputTokens = if (!$Run.Missing.out) { $Run.Totals.out }
    $result.CachedTokens = if ($Run.Missing.cache) { 'unknown' } else { $Run.Totals.cache }
    $result.KnownCachedTokens = $Run.Totals.cache
    $result.Retries = if ($summary.retries -match '^\d+$') { [long]$summary.retries }
                      elseif (!$Run.Missing.retries -and ($null -ne $Run.LegacyRetries -or $Run.Totals.ContainsKey('retries'))) {
                          [long]$Run.LegacyRetries + [long]$Run.Totals.retries
                      }
    $result.ColdSessions = if ($Run.SessionKnown) { $Run.Cold }
    $result.ReusedSessions = if ($Run.SessionKnown) { $Run.Reused }
    $result.ReportedCalls = if ($summary.reported_calls -match '^\d+$') { [long]$summary.reported_calls }
    $result.EstimatedCalls = if ($summary.estimated_calls -match '^\d+$') { [long]$summary.estimated_calls }
    $result.UnknownCalls = if ($summary.unknown_calls -match '^\d+$') { [long]$summary.unknown_calls }
    $result.KnownTaskInputTokens = if ($summary.known_in -match '^\d+$') { [long]$summary.known_in }
    $result.KnownTaskOutputTokens = if ($summary.known_out -match '^\d+$') { [long]$summary.known_out }
    $result.KnownTaskCostCny = if ($summary.known_cost_cny -match '^\d+(\.\d+)?$') {
        [double]::Parse($summary.known_cost_cny, [cultureinfo]::InvariantCulture)
    }
    $result.EstimatedTaskCostCny = if ($complete) { $result.KnownTaskCostCny }
    $result.Corrections = $Run.Corrections
    $result.Discards = if ($Run.Traced) { $Run.Discards.Count }
    $result.GoalLookup = $Run.GoalLookup
    $result.ApplicationQueries = if ($Run.GoalLookup -or $Run.Queries.Count) { $Run.Queries.Count }
    $result.ReplanRequests = if ($Run.GoalLookup -or $Run.Replans.Count) { $Run.Replans.Count }
    $result.StoppedNoProgress = if ($Run.GoalLookup -or $Run.ReplanStopped) { $Run.ReplanStopped }
    $result.EntryRejections = if ($Run.GoalLookup -or $Run.RejectedEntries.Count) { $Run.RejectedEntries.Count }
    $result.LaunchedEntries = if ($Run.GoalLookup -or $Run.Paths.Count) { $Run.Paths.Count }
    $result.Probes = if ($Run.Traced) { $Run.Probes.Count }
    $result.HoverInputs = if ($Run.LocalHovers.Count -or $summary.duration_ms) { $Run.LocalHovers.Count }
    $result.NavigationChanges = if ($Run.Traced) { $Run.Navigation }
    $result.CenterChanges = if ($Run.Traced) { $Run.Center }
    $result.TurnOutcomes = if ($Run.Results.Count) { [pscustomobject]$Run.Results }
    # 'ended' is not a ground-truth success label.
    $result.Outcome = $Run.Outcome
    [pscustomobject]$result
}

# The lane serializes desktop inputs, but a job can finish logging after a new
# one starts. Route tagged lines by job id. Old logs have only INCOMING/END.
$runs = [ordered]@{}
$current = $null
foreach ($line in [IO.File]::ReadLines((Resolve-Path -LiteralPath $Log).Path)) {
    if ($line -notmatch '^\[(\d+)\] (.*)$') { continue }
    $time = [long]$Matches[1]
    $event = $Matches[2]
    if ($event -match '^\[job\] id=(\d+) begin\b') {
        $id = $Matches[1]
        if ($runs.Contains('legacy')) { Get-LiteSkydiveMetrics $runs.legacy; $runs.Remove('legacy') }
        if ($runs.Contains($id)) { Get-LiteSkydiveMetrics $runs[$id]; $runs.Remove($id) }
        $current = New-LiteSkydiveRun $time $id
        $runs[$id] = $current
        continue
    }
    if ($event -match '^=== INCOMING TASK:') {
        if (!$current -or $current.Incoming) {
            if ($runs.Contains('legacy')) { Get-LiteSkydiveMetrics $runs.legacy; $runs.Remove('legacy') }
            $current = New-LiteSkydiveRun $time $null
            $runs.legacy = $current
        }
        $current.Incoming = $true
        continue
    }
    if ($event -match '^\[job\] id=(\d+) (discarded|end ok=(?:true|false))') {
        $id = $Matches[1]
        $status = $Matches[2]
        if (!$runs.Contains($id) -and $runs.legacy -and (!$runs.legacy.Id -or $runs.legacy.Id -eq $id)) { $id = 'legacy' }
        $run = $runs[$id]
        if (!$run) { continue }
        if ($status -eq 'discarded') { $run.Outcome = 'cancelled' }
        elseif ($run.Outcome -eq 'incomplete') { $run.Outcome = if ($status -eq 'end ok=false') { 'error' } else { 'ended' } }
        if ($null -eq $run.End) { $run.End = $time }
        Get-LiteSkydiveMetrics $run
        if ($current -eq $run) { $current = $null }
        $runs.Remove($id)
        continue
    }
    if ($event -match '^\[(telemetry|decision|task_usage)\]') {
        $kind = $Matches[1]
        $fields = @{}
        foreach ($pair in [regex]::Matches($event, '\s(\w+)=([^\s]+)')) {
            $fields[$pair.Groups[1].Value] = $pair.Groups[2].Value
        }
        if ($fields.role -eq 'voice' -or $fields.task -eq '0') { continue }
        $run = $current
        if ($fields.task) {
            if ($runs.Contains($fields.task)) { $run = $runs[$fields.task] }
            elseif ($runs.legacy -and (!$runs.legacy.Id -or $runs.legacy.Id -eq $fields.task)) {
                $run = $runs.legacy
                $run.Id = $fields.task
            } else { continue }
        }
        if (!$run) { continue }
        if ($kind -eq 'telemetry') { Add-LiteSkydiveTurn $run $fields; continue }
        if ($kind -eq 'task_usage') { $run.Summary = $fields; continue }
        $run.Traced = $true
        $key = $fields.request
        if ($event -match ' request$') { $run.LastRequest = $key }
        if (!$key) { $key = "untagged-$($run.Discards.Count)-$($run.Probes.Count)" }
        if ($fields.discard -and !$run.Discards.ContainsKey($key)) {
            $run.Discards[$key] = $true
            if ($fields.discard -eq 'navigation_changed') { $run.Navigation++ }
            if ($fields.discard -eq 'center_changed') { $run.Center++ }
        }
        if ($fields.goal_lookup) { $run.GoalLookup = $fields.goal_lookup }
        if ($fields.application_query) { $run.Queries[$key] = $true }
        if ($fields.replan -eq 'unsupported_hypothesis') { $run.Replans[$key] = $true }
        if ($fields.replan -eq 'exhausted') { $run.ReplanStopped = $true }
        if ($event -match ' entry_rejected\b') { $run.RejectedEntries[$key] = $true }
        if ($fields.launch_source -in 'shortcut','window') { $run.Paths[$key] = $true }
        if ($event -match ' probe_before_click') { $run.Probes[$key] = $true }
        if ($fields.hover_input -match '^\d+$') { $run.LocalHovers["$key/$($fields.hover_input)"] = $true }
        continue
    }
    if (!$current) { continue }
    if ($event -match '^StreamTurn .*?first=(\d+)ms') {
        $current.LegacyFirst += [long]$Matches[1]
        $current.LegacyTurns++
    } elseif ($event -match '^Turn \(step=') {
        $current.LegacyTurns++
    } elseif ($event -match '^\s*\[STEERING\]') {
        $current.Corrections++
    } elseif ($event -match '^=== END (STREAM )?TASK') {
        # Unicode escapes keep this script readable by Windows PowerShell 5.1.
        $current.Outcome = if ($event -match '\u4e2d\u65ad') { 'cancelled' }
                           elseif ($event -match '\u672a\u6838\u5b9e|\u5df2\u505c\u6b62|\u5df2\u62e6\u622a|\u65e0\u6cd5\u786e\u8ba4') { 'blocked' }
                           elseif ($event -match '\(err\)') { 'error' }
                           else { 'ended' }
        $current.End = $time
    }
}
foreach ($run in $runs.Values) { Get-LiteSkydiveMetrics $run }
