# WQ-9 T5.2/T5.3 — weekly shadow review.
#
# Reads the isolated shadow store, the daemon log and the content-free
# OpenCode telemetry, runs the offline dynamics eval and the live recall smoke
# (only when the shadow daemon answers), then writes a markdown report under
# <ShadowRoot>\reviews\. It never starts the daemon and never mutates the store.
#
#   pwsh -NoProfile -File .\scripts\wq9-shadow-review.ps1
#   pwsh -NoProfile -File .\scripts\wq9-shadow-review.ps1 -NoLive -NoEval
#
# Exit code is 0 even when the window has no data yet: this script is a
# reporting tool, not a gate. The gate is the checklist in the report.

[CmdletBinding()]
param(
    [string]$ShadowRoot = "C:\Users\fabio\.local\share\opencode\ibis-shadow-wq9",
    [string]$RepoRoot = "",
    [int]$Port = 3031,
    [string]$Since = "",
    [switch]$NoLive,
    [switch]$NoEval,
    [switch]$NoWrite
)

$ErrorActionPreference = "Stop"

# Default to the repository that contains this script (the retired wq9-t41
# worktree default made the offline eval silently unavailable).
if (-not $PSBoundParameters.ContainsKey("RepoRoot") -or -not $RepoRoot) {
    $RepoRoot = Split-Path -Parent $PSScriptRoot
}

function Test-TcpPort {
    param([string]$TargetHost, [int]$TargetPort, [int]$TimeoutMs = 400)
    $client = [System.Net.Sockets.TcpClient]::new()
    try {
        $task = $client.ConnectAsync($TargetHost, $TargetPort)
        if (-not $task.Wait($TimeoutMs)) { return $false }
        return $client.Connected
    } catch {
        return $false
    } finally {
        $client.Dispose()
    }
}

function Get-Percentile {
    param([double[]]$Values, [double]$P)
    if (-not $Values -or $Values.Count -eq 0) { return $null }
    $sorted = @($Values | Sort-Object)
    $idx = [math]::Min($sorted.Count - 1, [math]::Max(0, [math]::Ceiling($P * $sorted.Count) - 1))
    return [math]::Round($sorted[$idx], 4)
}

# The daemon keeps plugin.log open without FileShare.Read, so
# [System.IO.File]::ReadLines fails while it is running. Open with
# FileShare.ReadWrite and stream the lines instead.
function Read-SharedLines {
    param([string]$Path)
    $stream = [System.IO.File]::Open(
        $Path,
        [System.IO.FileMode]::Open,
        [System.IO.FileAccess]::Read,
        [System.IO.FileShare]::ReadWrite
    )
    try {
        $reader = [System.IO.StreamReader]::new($stream)
        try {
            while ($null -ne ($line = $reader.ReadLine())) { $line }
        } finally {
            $reader.Dispose()
        }
    } finally {
        $stream.Dispose()
    }
}

function Format-Number {
    param($Value, [int]$Digits = 4)
    if ($null -eq $Value) { return "n/a" }
    if ($Value -is [double] -or $Value -is [single]) {
        return ([math]::Round($Value, $Digits)).ToString([System.Globalization.CultureInfo]::InvariantCulture)
    }
    return "$Value"
}

$configPath = Join-Path $ShadowRoot "config.json"
$logPath = Join-Path $ShadowRoot "plugin.log"
$pidPath = Join-Path $ShadowRoot "daemon.pid"
$startPath = Join-Path $ShadowRoot "window-start.txt"
$reviewsDir = Join-Path $ShadowRoot "reviews"
$bin = Join-Path $ShadowRoot "bin\ibis.exe"
$dataset = Join-Path $RepoRoot "evaluations\memory\dynamics.yaml"
$workspace = $RepoRoot
$now = Get-Date

if (-not (Test-Path $reviewsDir)) { New-Item -ItemType Directory -Force -Path $reviewsDir | Out-Null }

# Window start: explicit file, else the config mtime, else 14 days ago.
$windowStart = $null
if (Test-Path $startPath) {
    try { $windowStart = [datetimeoffset]::Parse((Get-Content $startPath -Raw).Trim()) } catch { }
}
if (-not $windowStart -and (Test-Path $configPath)) {
    $windowStart = [datetimeoffset](Get-Item $configPath).LastWriteTime
}
if (-not $windowStart) { $windowStart = [datetimeoffset]($now.AddDays(-14)) }

if ($Since) {
    try { $windowStart = [datetimeoffset]::Parse($Since) } catch { throw "Invalid -Since value: $Since" }
}

$daemonPid = 0
$daemonRunning = $false
if (Test-Path $pidPath) {
    $rawPid = Get-Content $pidPath -ErrorAction SilentlyContinue | Select-Object -First 1
    $parsedPid = 0
    if ([int]::TryParse([string]$rawPid, [ref]$parsedPid)) {
        $daemonPid = $parsedPid
        $daemonRunning = [bool](Get-Process -Id $daemonPid -ErrorAction SilentlyContinue)
    }
}
$httpUp = Test-TcpPort "127.0.0.1" $Port

# ---------------------------------------------------------------------------
# 1. Shadow signal lines (tracing target dynamics_shadow, DEBUG level)
# ---------------------------------------------------------------------------
$shadowEvents = 0
$shadowProjects = @{}
$shadowDecisions = @{}
$surprises = [System.Collections.Generic.List[double]]::new()
$momenta = [System.Collections.Generic.List[double]]::new()
$thresholds = [System.Collections.Generic.List[double]]::new()
$shadowParseErrors = 0

if (Test-Path $logPath) {
    foreach ($line in (Read-SharedLines $logPath)) {
        if ($line -notmatch "memory dynamics shadow evaluation") { continue }
        $tsMatch = [regex]::Match($line, '^(\S+)')
        if ($tsMatch.Success) {
            try {
                $ts = [datetimeoffset]::Parse($tsMatch.Groups[1].Value)
                if ($ts -lt $windowStart) { continue }
            } catch { }
        }
        $shadowEvents++
        $tail = [regex]::Match($line, 'memory dynamics shadow evaluation\s+(.*)$').Groups[1].Value
        $fields = @{}
        foreach ($m in [regex]::Matches($tail, '([A-Za-z_][A-Za-z0-9_]*)=("[^"]*"|\S+)')) {
            $value = $m.Groups[2].Value.Trim('"')
            $fields[$m.Groups[1].Value] = $value
        }
        if ($fields.ContainsKey("project")) {
            $p = $fields["project"]
            $shadowProjects[$p] = 1 + ($shadowProjects[$p] -as [int])
        }
        if ($fields.ContainsKey("decision")) {
            $d = $fields["decision"]
            $shadowDecisions[$d] = 1 + ($shadowDecisions[$d] -as [int])
        }
        foreach ($pair in @(@("surprise", $surprises), @("momentum", $momenta), @("threshold", $thresholds))) {
            if ($fields.ContainsKey($pair[0])) {
                $parsed = 0.0
                if ([double]::TryParse($fields[$pair[0]], [System.Globalization.NumberStyles]::Float, [System.Globalization.CultureInfo]::InvariantCulture, [ref]$parsed)) {
                    $pair[1].Add($parsed)
                } else {
                    $shadowParseErrors++
                }
            }
        }
    }
}

# ---------------------------------------------------------------------------
# 2. OpenCode content-free telemetry (global path by design)
# ---------------------------------------------------------------------------
$telemetryBase = $env:LOCALAPPDATA
if (-not $telemetryBase) { $telemetryBase = [System.IO.Path]::GetTempPath() }
# The isolated shadow window writes its own telemetry; the global file carries
# plugin-only captures. Read both and dedupe identical records.
$telemetryPaths = @()
$shadowTelemetry = Join-Path $ShadowRoot "opencode\events.jsonl"
if (Test-Path $shadowTelemetry) { $telemetryPaths += $shadowTelemetry }
$globalTelemetry = Join-Path $telemetryBase "ibis\opencode\events.jsonl"
if (Test-Path $globalTelemetry) { $telemetryPaths += $globalTelemetry }
$toolCounts = @{}
$telemetrySessions = @{}
$telemetryRecords = 0
$telemetryChars = 0
$telemetryBadLines = 0
$perSessionCalls = @{}
$seenRecords = @{}

foreach ($telemetryPath in $telemetryPaths) {
    foreach ($line in (Read-SharedLines $telemetryPath)) {
        if (-not $line.Trim()) { continue }
        try {
            $record = $line | ConvertFrom-Json
        } catch {
            $telemetryBadLines++
            continue
        }
        if (-not $record.ts) { continue }
        try {
            $ts = [datetimeoffset]::Parse([string]$record.ts)
            if ($ts -lt $windowStart) { continue }
        } catch { continue }
        $recordKey = "$($record.ts)|$($record.sessionID)|$($record.tool)|$($record.args_hash)"
        if ($seenRecords.ContainsKey($recordKey)) { continue }
        $seenRecords[$recordKey] = $true
        $telemetryRecords++
        $tool = [string]$record.tool
        if ($tool) { $toolCounts[$tool] = 1 + ($toolCounts[$tool] -as [int]) }
        $sid = [string]$record.sessionID
        if ($sid) {
            $telemetrySessions[$sid] = $true
            $perSessionCalls[$sid] = 1 + ($perSessionCalls[$sid] -as [int])
        }
        if ($record.output_chars) { $telemetryChars += [int]$record.output_chars }
    }
}

$sessionCallValues = @($perSessionCalls.Values | ForEach-Object { [double]$_ })

# ---------------------------------------------------------------------------
# 3. Errors / warnings in the daemon log
# ---------------------------------------------------------------------------
$errorCount = 0
$warnCount = 0
$errorMessages = @{}
$warnMessages = @{}
if (Test-Path $logPath) {
    foreach ($line in (Read-SharedLines $logPath)) {
        if ($line -cmatch '^\S+\s+ERROR\s') {
            $errorCount++
            $msg = ($line -creplace '^\S+\s+ERROR\s+', '')
            $key = $msg.Substring(0, [math]::Min(90, $msg.Length))
            $errorMessages[$key] = 1 + ($errorMessages[$key] -as [int])
        } elseif ($line -cmatch '^\S+\s+WARN\s') {
            $warnCount++
            $msg = ($line -creplace '^\S+\s+WARN\s+', '')
            $key = $msg.Substring(0, [math]::Min(90, $msg.Length))
            $warnMessages[$key] = 1 + ($warnMessages[$key] -as [int])
        }
    }
}

# ---------------------------------------------------------------------------
# 4. Live recall smoke (read-only; needs the shadow daemon)
# ---------------------------------------------------------------------------
$recallRuns = @()
if (-not $NoLive -and $httpUp -and (Test-Path $bin)) {
    $env:IBIS_DATA_DIR = $ShadowRoot
    $env:IBIS_MCP_URL = "http://127.0.0.1:$Port/mcp"
    $env:RUNTIME_MODE = "plugin"
    for ($i = 0; $i -lt 3; $i++) {
        $sw = [System.Diagnostics.Stopwatch]::StartNew()
        $out = & $bin memory session --format text --limit 5 --max-chars 2400 --workspace $workspace 2>$null
        $code = $LASTEXITCODE
        $sw.Stop()
        $text = (@($out) -join "`n")
        $recallRuns += [pscustomobject]@{
            Ok = ($code -eq 0 -and $text.Trim().Length -gt 0)
            Chars = $text.Length
            TokensEst = [math]::Ceiling($text.Length / 4.0)
            Ms = [math]::Round($sw.Elapsed.TotalMilliseconds, 1)
            Exit = $code
        }
    }
}

# ---------------------------------------------------------------------------
# 5. Offline dynamics eval (T5.1; no DB, deterministic)
# ---------------------------------------------------------------------------
$evalReport = $null
$evalPath = Join-Path $reviewsDir ("dynamics-{0}.json" -f $now.ToString("yyyy-MM-dd"))
if (-not $NoEval -and (Test-Path $bin) -and (Test-Path $dataset)) {
    $evalOutput = & $bin eval dynamics --dataset $dataset --out $evalPath 2>&1
    if ($LASTEXITCODE -eq 0 -and (Test-Path $evalPath)) {
        try { $evalReport = Get-Content $evalPath -Raw | ConvertFrom-Json } catch { $evalReport = $null }
    }
}

# ---------------------------------------------------------------------------
# 6. Report
# ---------------------------------------------------------------------------
$report = [System.Collections.Generic.List[string]]::new()
$report.Add("# WQ-9 shadow review — $($now.ToString('yyyy-MM-dd HH:mm'))")
$report.Add("")
$report.Add("**Store:** ``$ShadowRoot``  ")
$report.Add("**Window start:** $($windowStart.ToString('u'))  ")
$report.Add("**Daemon:** $(if ($daemonRunning) { "running (pid $daemonPid)" } else { "not running" }); HTTP :$Port $(if ($httpUp) { "up" } else { "down" })  ")
$telemetryLabel = if ($telemetryPaths.Count) {
    ($telemetryPaths | ForEach-Object { '`' + $_ + '`' }) -join ', '
} else {
    'none'
}
$report.Add("**Telemetry:** $telemetryLabel (content-free; shadow store + global)  ")
$report.Add("")
$report.Add("## 1. Shadow signals (``dynamics_shadow``)")
$report.Add("")
$report.Add("| Metric | Value |")
$report.Add("|---|---|")
$report.Add("| Events since window start | $shadowEvents |")
$report.Add("| Projects | $($shadowProjects.Count) |")
$report.Add("| Parse errors | $shadowParseErrors |")
$report.Add("| Surprise p50 / p95 | $(Format-Number (Get-Percentile $surprises.ToArray() 0.50)) / $(Format-Number (Get-Percentile $surprises.ToArray() 0.95)) |")
$report.Add("| Momentum p50 / p95 | $(Format-Number (Get-Percentile $momenta.ToArray() 0.50)) / $(Format-Number (Get-Percentile $momenta.ToArray() 0.95)) |")
$report.Add("| Threshold p50 / p95 | $(Format-Number (Get-Percentile $thresholds.ToArray() 0.50)) / $(Format-Number (Get-Percentile $thresholds.ToArray() 0.95)) |")
$report.Add("| Decisions | $(if ($shadowDecisions.Count) { ($shadowDecisions.GetEnumerator() | Sort-Object Name | ForEach-Object { "$($_.Name)=$($_.Value)" }) -join ', ' } else { 'n/a' }) |")
$report.Add("")
$report.Add("Expected: finite values, no parse errors, reflection rate roughly 2–15% of writes. Zero events means the window did not run or `log_level` is not DEBUG.")
$report.Add("")
$report.Add("## 2. Ibis tool telemetry")
$report.Add("")
$report.Add("| Metric | Value |")
$report.Add("|---|---|")
$report.Add("| Records since window start | $telemetryRecords |")
$report.Add("| Distinct sessions | $($telemetrySessions.Count) |")
$report.Add("| Output chars (all tools) | $telemetryChars |")
$report.Add("| Bad JSONL lines | $telemetryBadLines |")
$report.Add("| Calls per session p50 / p95 | $(Format-Number (Get-Percentile $sessionCallValues 0.50) 1) / $(Format-Number (Get-Percentile $sessionCallValues 0.95) 1) |")
$report.Add("")
$report.Add("| Tool | Calls |")
$report.Add("|---|---|")
if ($toolCounts.Count) {
    foreach ($entry in ($toolCounts.GetEnumerator() | Sort-Object Value -Descending)) {
        $report.Add("| $($entry.Name) | $($entry.Value) |")
    }
} else {
    $report.Add("| _none_ | 0 |")
}
$report.Add("")
$report.Add("## 3. Recall smoke (live CLI, read-only)")
$report.Add("")
if ($recallRuns.Count) {
    $report.Add("| Run | OK | Chars | Tokens est. | Latency ms | Exit |")
    $report.Add("|---|---|---|---|---|---|")
    $i = 1
    foreach ($run in $recallRuns) {
        $report.Add("| $i | $($run.Ok) | $($run.Chars) | $($run.TokensEst) | $($run.Ms) | $($run.Exit) |")
        $i++
    }
    $latencies = @($recallRuns | ForEach-Object { [double]$_.Ms })
    $report.Add("")
    $report.Add("Latency p50/p95: $(Format-Number (Get-Percentile $latencies 0.50) 1) / $(Format-Number (Get-Percentile $latencies 0.95) 1) ms (plugin timeout is 5000 ms).")
} else {
    $report.Add("_Not run: the shadow daemon is down or ``-NoLive`` was passed._")
}
$report.Add("")
$report.Add("## 4. Dynamics eval (T5.1, offline)")
$report.Add("")
if ($evalReport -and $evalReport.aggregate) {
    $a = $evalReport.aggregate
    $report.Add("| Metric | Value | Gate |")
    $report.Add("|---|---|---|")
    $report.Add("| Cases | $($a.passed)/$($a.cases) | all pass |")
    $report.Add("| Amnesia | $($a.amnesia) | 0 |")
    $report.Add("| Medium unexpected stale | $($a.medium_unexpected) | 0 |")
    $report.Add("| Decay regret | $(Format-Number $a.regret) | < 0.02 |")
    $report.Add("| Token savings | $(Format-Number $a.token_savings) | >= 0.15 |")
    $report.Add("| Promotion matched | $($a.promotion_matched)/$($a.promotion_checks) | all |")
    $report.Add("| Promoted | $($a.promoted) | > 0 |")
    $report.Add("| Non-collapse max cos | $(Format-Number $a.non_collapse_max_cos 6) | low |")
    $report.Add("")
    $report.Add("Report: ``$evalPath``")
} else {
    $report.Add("_Not run: ``ibis eval dynamics`` is unavailable or the dataset is missing. T5.1 must land first._")
}
$report.Add("")
$report.Add("## 5. Errors and warnings")
$report.Add("")
$report.Add("- ERROR lines: $errorCount")
$report.Add("- WARN lines: $warnCount")
if ($errorMessages.Count) {
    $report.Add("")
    $report.Add("Top ERROR messages:")
    foreach ($entry in ($errorMessages.GetEnumerator() | Sort-Object Value -Descending | Select-Object -First 8)) {
        $report.Add("- ($($entry.Value)x) $($entry.Name)")
    }
}
if ($warnMessages.Count) {
    $report.Add("")
    $report.Add("Top WARN messages:")
    foreach ($entry in ($warnMessages.GetEnumerator() | Sort-Object Value -Descending | Select-Object -First 8)) {
        $report.Add("- ($($entry.Value)x) $($entry.Name)")
    }
}
$report.Add("")
$report.Add("## 6. Decision checklist (2-week gate)")
$report.Add("")
$report.Add("- [ ] At least 14 days elapsed since window start.")
$report.Add("- [ ] At least 10 active sessions and 20 memory writes in the window.")
$report.Add("- [ ] Recall smoke OK in all 3 runs; p95 <= 300 ms warm.")
$report.Add("- [ ] Shadow signals: no parse errors; reflection rate 2–15%.")
$report.Add("- [ ] Telemetry: no missing sessions; tool calls observable.")
$report.Add("- [ ] Eval: amnesia 0, medium unexpected 0, regret < 2%, savings >= 15%, promotion 12/12.")
$report.Add("- [ ] Error rate < 1%; no unresolved `memory dynamics` ERROR lines.")
$report.Add("- [ ] User rating >= 4/5 and at least 3 useful-recall anecdotes.")
$report.Add("- [ ] Rollback tested (mode=shadow/off) and baseline unchanged.")
$report.Add("")
$report.Add("Enforce order when green: **ingest -> retrieval -> promotion -> decay_sweep**, one subsystem at a time.")
$report.Add("")
$report.Add("## 7. Next actions")
$report.Add("")
if ($shadowEvents -eq 0 -and $telemetryRecords -eq 0) {
    $report.Add("- The shadow window has no data yet. Start the daemon (``wq9-shadow-start.ps1``) and use OpenCode with the shadow plugin wrapper.")
} elseif ($errorCount -gt 0) {
    $report.Add("- Inspect the ERROR lines before any enforce flip; fix the subsystem and extend the window.")
} else {
    $report.Add("- Review the checklist; if green, flip **ingest** to enforce and keep the other three off for 48–72 h.")
}
$report.Add("")

$reportText = ($report -join "`n")
if (-not $NoWrite) {
    $reportPath = Join-Path $reviewsDir ("review-{0}.md" -f $now.ToString("yyyy-MM-dd"))
    Set-Content -Path $reportPath -Value $reportText -Encoding utf8
    Set-Content -Path (Join-Path $reviewsDir "LATEST.md") -Value $reportText -Encoding utf8
    $indexPath = Join-Path $reviewsDir "index.tsv"
    if (-not (Test-Path $indexPath)) {
        Set-Content -Path $indexPath -Value "date`tsessions`ttool_calls`tshadow_events`terrors`trecall_p95_ms`treport" -Encoding utf8
    }
    $p95 = if ($recallRuns.Count) { Format-Number (Get-Percentile @($recallRuns | ForEach-Object { [double]$_.Ms }) 0.95) 1 } else { "n/a" }
    Add-Content -Path $indexPath -Value ("{0}`t{1}`t{2}`t{3}`t{4}`t{5}`t{6}" -f $now.ToString("yyyy-MM-dd"), $telemetrySessions.Count, $telemetryRecords, $shadowEvents, $errorCount, $p95, $reportPath) -Encoding utf8
    Write-Host "Review written: $reportPath"
    Write-Host "Sessions=$($telemetrySessions.Count) tool_calls=$telemetryRecords shadow_events=$shadowEvents errors=$errorCount recall_p95_ms=$p95"
} else {
    Write-Host $reportText
}
