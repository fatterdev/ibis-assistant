#requires -Version 5.1
<#
.SYNOPSIS
    Nightly live-eval gate for Ibis (WQ-12 F10).

.DESCRIPTION
    Runs the deterministic replay gate and, when the local services are up, the
    live memory-capture gate (Strix/OpenAI-compatible) plus the SurrealDB-backed
    retrieval/observations evals. It is a local scheduled job, not a GitHub
    Actions runner: the repository default CI stays replay-only.

    The job never starts StrixServer/StrixEmbed (manual services). It starts a
    private SurrealDB sidecar on 127.0.0.1:38000 when the DB evals are enabled
    and stops it at the end unless -KeepDb is set.

.PARAMETER IbisBin
    Path to ibis.exe. Default: target\release\ibis.exe, then target\debug\ibis.exe.

.PARAMETER SurrealBin
    Path to surreal.exe. Default: IBIS_SURREAL_BIN / SURREAL_BIN, then
    target\release\surreal.exe / target\debug\surreal.exe.

.PARAMETER Repeat
    Live memory-capture runs aggregated by median (1-10, default 3).

.PARAMETER SkipLive
    Run only the deterministic replay gate (no Strix model calls).

.PARAMETER SkipDbEval
    Skip the retrieval/observations evals and the SurrealDB sidecar.

.PARAMETER PreflightOnly
    Check the binaries and required ports, write the summary, and exit.

.PARAMETER KeepDb
    Leave the SurrealDB sidecar this run started alive for inspection.

.PARAMETER RetentionDays
    Delete run directories older than N days under OutRoot (default 30, 0 = keep).

.EXAMPLE
    powershell -NoProfile -ExecutionPolicy Bypass -File scripts\nightly-live-eval.ps1 -Repeat 3
#>
[CmdletBinding()]
param(
    [string]$IbisBin = "",
    [string]$SurrealBin = "",
    [string]$Model = "qwen3.8-27b",
    [string]$ProviderUrl = "http://127.0.0.1:8080/v1",
    [int]$Repeat = 3,
    [string]$OutRoot = "",
    [string]$SurrealData = "",
    [switch]$SkipLive,
    [switch]$SkipDbEval,
    [switch]$PreflightOnly,
    [switch]$KeepDb,
    [int]$RetentionDays = 30,
    [switch]$Quiet
)

$ErrorActionPreference = "Stop"
$script:RepoRoot = Split-Path -Parent $PSScriptRoot
$script:RunId = Get-Date -Format "yyyyMMdd-HHmmss"
$script:OutRoot = if ($OutRoot) { $OutRoot } else { Join-Path $script:RepoRoot "artifacts\eval\nightly" }
$script:RunDir = Join-Path $script:OutRoot $script:RunId
$script:LogPath = Join-Path $script:RunDir "nightly.log"
$script:SummaryPath = Join-Path $script:RunDir "summary.json"
$script:StartedDb = $false
$script:DbProcess = $null
$script:Steps = New-Object System.Collections.ArrayList

function Write-Log {
    param([string]$Message)
    $line = "[{0}] {1}" -f (Get-Date -Format "yyyy-MM-dd HH:mm:ss"), $Message
    Add-Content -Path $script:LogPath -Value $line -Encoding UTF8
    if (-not $Quiet) { Write-Host $line }
}

function Test-TcpPort {
    param([string]$HostName = "127.0.0.1", [int]$Port, [int]$TimeoutMs = 1000)
    $client = New-Object System.Net.Sockets.TcpClient
    try {
        $iar = $client.BeginConnect($HostName, $Port, $null, $null)
        if (-not $iar.AsyncWaitHandle.WaitOne($TimeoutMs)) { return $false }
        $client.EndConnect($iar)
        return $true
    } catch {
        return $false
    } finally {
        $client.Close()
    }
}

function Resolve-FirstExisting {
    param([string[]]$Candidates)
    foreach ($candidate in $Candidates) {
        if ($candidate -and (Test-Path -LiteralPath $candidate -PathType Leaf)) {
            return (Resolve-Path -LiteralPath $candidate).Path
        }
    }
    return ""
}

function Resolve-IbisBin {
    if ($IbisBin) {
        $resolved = Resolve-FirstExisting @($IbisBin)
        if (-not $resolved) { throw "ibis.exe not found at -IbisBin '$IbisBin'" }
        return $resolved
    }
    $resolved = Resolve-FirstExisting @(
        (Join-Path $script:RepoRoot "target\release\ibis.exe"),
        (Join-Path $script:RepoRoot "target\debug\ibis.exe")
    )
    if (-not $resolved) {
        throw "ibis.exe not found. Build it (cargo build -p ibis-server --bin ibis) or pass -IbisBin."
    }
    return $resolved
}

function Resolve-SurrealBin {
    if ($SurrealBin) {
        $resolved = Resolve-FirstExisting @($SurrealBin)
        if (-not $resolved) { throw "surreal.exe not found at -SurrealBin '$SurrealBin'" }
        return $resolved
    }
    $fromEnv = @($env:IBIS_SURREAL_BIN, $env:SURREAL_BIN) | Where-Object { $_ }
    $resolved = Resolve-FirstExisting (@($fromEnv) + @(
        (Join-Path $script:RepoRoot "target\release\surreal.exe"),
        (Join-Path $script:RepoRoot "target\debug\surreal.exe")
    ))
    if (-not $resolved) {
        throw "surreal.exe not found. Set IBIS_SURREAL_BIN/SURREAL_BIN or pass -SurrealBin, or use -SkipDbEval."
    }
    return $resolved
}

function Add-StepResult {
    param([string]$Name, [int]$ExitCode, [string]$Report, [string]$Log)
    [void]$script:Steps.Add([ordered]@{
        name = $Name
        exit = $ExitCode
        report = $Report
        log = $Log
    })
}

function Invoke-EvalStep {
    param(
        [string]$Name,
        [string[]]$Arguments,
        [string]$ReportPath
    )
    $stepLog = Join-Path $script:RunDir ("{0}.log" -f $Name)
    Write-Log ("==> {0}" -f $Name)
    Write-Log ("    {0} {1}" -f $script:IbisPath, ($Arguments -join " "))
    $output = & $script:IbisPath @Arguments 2>&1
    $code = $LASTEXITCODE
    $output | Out-File -FilePath $stepLog -Encoding UTF8
    if (-not $Quiet) { $output | ForEach-Object { Write-Host $_ } }
    Write-Log ("<== {0}: exit {1}" -f $Name, $code)
    Add-StepResult -Name $Name -ExitCode $code -Report $ReportPath -Log $stepLog
    return $code
}

function Start-Surreal {
    param([string]$Bin)
    if (Test-TcpPort -Port 38000) {
        Write-Log "SurrealDB already reachable on 127.0.0.1:38000; using it and leaving it running."
        return
    }
    $dataDir = if ($SurrealData) { $SurrealData } else { Join-Path $script:RunDir "surreal-data" }
    New-Item -ItemType Directory -Force -Path $dataDir | Out-Null
    $absData = (Resolve-Path -LiteralPath $dataDir).Path
    $dbOut = Join-Path $script:RunDir "surreal.log"
    $dbErr = Join-Path $script:RunDir "surreal.err.log"
    $dbArg = "surrealkv://{0}" -f $absData
    if ($dbArg -match "\s") { $dbArg = '"{0}"' -f $dbArg }
    $args = @(
        "start",
        "--user", "root",
        "--pass", "root",
        "--bind", "127.0.0.1:38000",
        $dbArg
    )
    Write-Log ("==> surreal start (data {0})" -f $absData)
    $script:DbProcess = Start-Process -FilePath $Bin -ArgumentList $args -PassThru `
        -WindowStyle Hidden -RedirectStandardOutput $dbOut -RedirectStandardError $dbErr
    $script:StartedDb = $true
    for ($i = 0; $i -lt 30; $i++) {
        if (Test-TcpPort -Port 38000) {
            Write-Log "SurrealDB ready on 127.0.0.1:38000."
            return
        }
        Start-Sleep -Seconds 1
    }
    throw "SurrealDB did not become ready on 127.0.0.1:38000 (see $dbErr)."
}

function Stop-Surreal {
    if (-not $script:StartedDb) { return }
    if ($KeepDb) {
        Write-Log ("Keeping the SurrealDB sidecar (pid {0}) because -KeepDb was set." -f $script:DbProcess.Id)
        return
    }
    try {
        if ($script:DbProcess -and -not $script:DbProcess.HasExited) {
            Write-Log ("Stopping the SurrealDB sidecar (pid {0})." -f $script:DbProcess.Id)
            Stop-Process -Id $script:DbProcess.Id -Force -ErrorAction SilentlyContinue
        }
    } catch {
        Write-Log ("WARN: could not stop SurrealDB: {0}" -f $_.Exception.Message)
    }
}

function Remove-OldRuns {
    if ($RetentionDays -le 0) { return }
    $cutoff = (Get-Date).AddDays(-$RetentionDays)
    Get-ChildItem -LiteralPath $script:OutRoot -Directory -ErrorAction SilentlyContinue |
        Where-Object { $_.Name -match "^\d{8}-\d{6}$" -and $_.LastWriteTime -lt $cutoff } |
        ForEach-Object {
            Write-Log ("Retention: removing {0}" -f $_.FullName)
            Remove-Item -LiteralPath $_.FullName -Recurse -Force -ErrorAction SilentlyContinue
        }
}

function Write-Summary {
    param([string]$Status, [int]$ExitCode, [string]$Error)
    $summary = [ordered]@{
        run_id = $script:RunId
        status = $Status
        exit = $ExitCode
        error = $Error
        started_at = $script:StartedAt
        finished_at = (Get-Date).ToString("o")
        repo = $script:RepoRoot
        ibis_bin = $script:IbisPath
        surreal_bin = $script:SurrealPath
        model = $Model
        provider_url = $ProviderUrl
        repeat = $Repeat
        skip_live = [bool]$SkipLive
        skip_db_eval = [bool]$SkipDbEval
        surreal_started_by_run = $script:StartedDb
        steps = $script:Steps
    }
    $summary | ConvertTo-Json -Depth 6 | Set-Content -Path $script:SummaryPath -Encoding UTF8
}

function Try-OpenIssue {
    param([string]$Body)
    if ($env:IBIS_NIGHTLY_GH_ISSUE -ne "1") { return }
    if (-not (Get-Command gh -ErrorAction SilentlyContinue)) {
        Write-Log "WARN: IBIS_NIGHTLY_GH_ISSUE=1 but gh is not on PATH; skipping the issue."
        return
    }
    $title = "Nightly live eval failed: {0}" -f $script:RunId
    try {
        $Body | & gh issue create --title $title --body-file - 2>&1 | ForEach-Object { Write-Log $_ }
    } catch {
        Write-Log ("WARN: gh issue create failed: {0}" -f $_.Exception.Message)
    }
}

$script:StartedAt = (Get-Date).ToString("o")
New-Item -ItemType Directory -Force -Path $script:RunDir | Out-Null
Set-Content -Path $script:LogPath -Value "" -Encoding UTF8
Write-Log ("Ibis nightly live eval {0}" -f $script:RunId)
Write-Log ("Repo: {0}" -f $script:RepoRoot)

$exitCode = 0
$status = "pass"
$errorText = ""
try {
    $script:IbisPath = Resolve-IbisBin
    Write-Log ("Ibis: {0}" -f $script:IbisPath)

    if (-not $SkipLive -and -not (Test-TcpPort -Port 8080)) {
        throw "StrixServer is not reachable on 127.0.0.1:8080. Start the manual Windows service (StrixServer) and re-run; the job never starts it."
    }

    $script:SurrealPath = ""
    if (-not $SkipDbEval) {
        $script:SurrealPath = Resolve-SurrealBin
        Write-Log ("SurrealDB: {0}" -f $script:SurrealPath)
    }

    if ($PreflightOnly) {
        Write-Log "Preflight only: binaries and ports are ready."
        $status = "preflight"
        $exitCode = 0
        return
    }

    if (-not $SkipDbEval) { Start-Surreal -Bin $script:SurrealPath }

    # 1. Deterministic gate: committed replay responses, no model.
    $replayReport = Join-Path $script:RunDir "memory-capture-replay.json"
    $code = Invoke-EvalStep -Name "memory-capture-replay" -ReportPath $replayReport -Arguments @(
        "eval", "memory-capture",
        "--dataset", "evaluations/memory_capture/cases.yaml",
        "--provider", "replay",
        "--out", $replayReport
    )
    if ($code -ne 0) { $exitCode = 1; $status = "fail"; $errorText = "memory-capture replay failed" }

    # 2. Live gate: the real extractor, median over -Repeat runs.
    if (-not $SkipLive -and $exitCode -eq 0) {
        $liveReport = Join-Path $script:RunDir "memory-capture-live.json"
        $code = Invoke-EvalStep -Name "memory-capture-live" -ReportPath $liveReport -Arguments @(
            "eval", "memory-capture",
            "--dataset", "evaluations/memory_capture/cases.yaml",
            "--provider", "openai_compat",
            "--url", $ProviderUrl,
            "--model", $Model,
            "--api-key", "local",
            "--repeat", "$Repeat",
            "--out", $liveReport
        )
        if ($code -ne 0) { $exitCode = 1; $status = "fail"; $errorText = "memory-capture live failed" }
    }

    # 3. SurrealDB-backed deterministic evals.
    if (-not $SkipDbEval -and $exitCode -eq 0) {
        $retrievalReport = Join-Path $script:RunDir "retrieval-offline.json"
        $code = Invoke-EvalStep -Name "retrieval-offline" -ReportPath $retrievalReport -Arguments @(
            "eval", "retrieval",
            "--dataset", "evaluations/retrieval/dataset.yaml",
            "--embedder", "offline",
            "--min-recall-5", "0.75",
            "--db", ("nightly_{0}" -f $script:RunId),
            "--out", $retrievalReport
        )
        if ($code -ne 0) { $exitCode = 1; $status = "fail"; $errorText = "retrieval eval failed" }
    }
    if (-not $SkipDbEval -and $exitCode -eq 0) {
        $observationsReport = Join-Path $script:RunDir "observations.json"
        $code = Invoke-EvalStep -Name "observations" -ReportPath $observationsReport -Arguments @(
            "eval", "observations",
            "--dataset", "evaluations/observations/dataset.yaml",
            "--db", ("nightly_{0}" -f $script:RunId),
            "--out", $observationsReport
        )
        if ($code -ne 0) { $exitCode = 1; $status = "fail"; $errorText = "observations eval failed" }
    }
} catch {
    $exitCode = 2
    $status = "error"
    $errorText = $_.Exception.Message
    Write-Log ("ERROR: {0}" -f $errorText)
} finally {
    Stop-Surreal
    Remove-OldRuns
    Write-Summary -Status $status -ExitCode $exitCode -Error $errorText
    Write-Log ("Result: {0} (exit {1}); summary {2}" -f $status, $exitCode, $script:SummaryPath)
    if ($exitCode -ne 0) {
        $tail = (Get-Content -Path $script:LogPath -Tail 80 -ErrorAction SilentlyContinue) -join "`n"
        Try-OpenIssue -Body ("Nightly live eval failed ({0}).`n`n{1}`n`n{2}" -f $status, $errorText, $tail)
    }
}
exit $exitCode

