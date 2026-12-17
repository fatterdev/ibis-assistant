# WQ-11 T2.4 - H2 owner-proof kit (review time on the three T0.1 fixture families).
#
# This is an explicit operator action. It starts an isolated daemon on temporary
# ports with `log_ingestion.version_aware.enabled=true` and
# `log_ingestion.review.enabled=true`, copies the committed legacy/monorepo/
# rolling fixtures under its own `logs_root`, and waits for the five sources.
# It never touches the personal store or the WQ-9 shadow store.
#
#   pwsh -NoProfile -File .\scripts\wq11-h2-review-kit.ps1
#   # open the printed Settings URL, review every source, fill the worksheet
#   pwsh -NoProfile -File .\scripts\wq11-h2-review-kit.ps1 -Action Collect
#   pwsh -NoProfile -File .\scripts\wq11-h2-review-kit.ps1 -Action Stop
#
# The owner signs the worksheet; the evidence doc records the result. The
# script is deterministic: a fresh root is prepared unless -Keep is passed.

[CmdletBinding()]
param(
    [ValidateSet("Start", "Stop", "Status", "Collect")]
    [string]$Action = "Start",
    [string]$Root = (Join-Path $env:TEMP "opencode\ibis-wq11-h2-kit"),
    [string]$Binary = "",
    [int]$Port = 3055,
    [int]$DbPort = 18035,
    [int]$WaitSecs = 120,
    [switch]$Keep,
    [switch]$NoStart
)

$ErrorActionPreference = "Stop"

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

function Get-DaemonPid {
    $pidPath = Join-Path $Root "daemon.pid"
    if (-not (Test-Path $pidPath)) { return $null }
    $value = (Get-Content $pidPath -ErrorAction SilentlyContinue | Select-Object -First 1)
    if (-not $value) { return $null }
    $proc = Get-Process -Id ([int]$value) -ErrorAction SilentlyContinue
    if ($proc) { return $proc.Id }
    return $null
}

function Stop-KitDaemon {
    $daemonPid = Get-DaemonPid
    if ($daemonPid) {
        Stop-Process -Id $daemonPid -Force -ErrorAction SilentlyContinue
        Write-Host "Stopped kit daemon pid $daemonPid."
    } else {
        Write-Host "No kit daemon is running."
    }
    Remove-Item (Join-Path $Root "daemon.pid") -Force -ErrorAction SilentlyContinue
}

function Get-KitSources {
    $base = "http://127.0.0.1:$Port"
    return Invoke-RestMethod -Uri "$base/api/v1/logs/sources?limit=50" -TimeoutSec 10
}

function Write-KitConfig {
    $configPath = Join-Path $Root "config.json"
    $workspace = Join-Path $Root "workspace"
    $config = [ordered]@{
        runtime_mode = "personal"
        mode = "sse"
        port = $Port
        bind_address = "127.0.0.1"
        db_url = "ws://127.0.0.1:$DbPort/rpc"
        db_data_path = (Join-Path $Root "db")
        db = [ordered]@{ mode = "embedded"; required = $true }
        runtime = [ordered]@{
            role = "all"
            leases = [ordered]@{ enabled = $false }
        }
        logs_root = (Join-Path $Root "logs")
        log_file = (Join-Path $Root "daemon.log")
        log_level = "INFO"
        auto_scan = $false
        discovery_root = $Root
        workspace = $workspace
        projects = @(
            [ordered]@{ name = "ibis"; working_repo_path = $workspace }
        )
        memory = [ordered]@{
            capture = [ordered]@{ mode = "off" }
            dynamics = [ordered]@{ enabled = $false }
        }
        ai = [ordered]@{
            consolidation = [ordered]@{ enabled = $false }
            observations = [ordered]@{ enabled = $false }
        }
        log_ingestion = [ordered]@{
            http = [ordered]@{ enabled = $true; mode = "sync"; api_key = "" }
            version_aware = [ordered]@{ enabled = $true }
            review = [ordered]@{ enabled = $true }
        }
    }
    $config | ConvertTo-Json -Depth 20 | Set-Content -Path $configPath -Encoding utf8
    return $configPath
}

function Initialize-KitRoot {
    if (-not $Keep -and (Test-Path $Root)) {
        Stop-KitDaemon
        Remove-Item -Recurse -Force $Root
    }
    foreach ($dir in @(
        $Root,
        (Join-Path $Root "db"),
        (Join-Path $Root "logs\legacy"),
        (Join-Path $Root "logs\monorepo\api"),
        (Join-Path $Root "logs\rolling"),
        (Join-Path $Root "workspace")
    )) {
        New-Item -ItemType Directory -Force -Path $dir | Out-Null
    }

    $repo = Split-Path -Parent $PSScriptRoot
    $fixtures = Join-Path $repo "evaluations\logs"
    $copies = @(
        @("legacy\app.log", "logs\legacy\app.log"),
        @("monorepo\api\orders.log", "logs\monorepo\api\orders.log"),
        @("monorepo\api\billing.log", "logs\monorepo\api\billing.log"),
        @("rolling\orders@v1.log", "logs\rolling\orders@v1.log"),
        @("rolling\orders@v2.log", "logs\rolling\orders@v2.log")
    )
    foreach ($pair in $copies) {
        $source = Join-Path $fixtures $pair[0]
        $target = Join-Path $Root $pair[1]
        if (-not (Test-Path $source)) { throw "Missing fixture: $source" }
        Copy-Item -Path $source -Destination $target -Force
    }

    # A tiny git repo keeps the daemon's project preflight deterministic and
    # makes it obvious that the kit never points at a real workspace.
    $workspace = Join-Path $Root "workspace"
    if (-not (Test-Path (Join-Path $workspace ".git"))) {
        git -C $workspace init -q
        Set-Content -Path (Join-Path $workspace "README.md") -Value "# WQ-11 H2 review kit" -Encoding utf8
        git -C $workspace add README.md
        git -C $workspace -c user.name="Ibis H2 kit" -c user.email="ibis-h2@example.invalid" commit -q -m "seed"
    }
}

function Resolve-Binary {
    if ($Binary) {
        if (-not (Test-Path $Binary)) { throw "Missing binary: $Binary" }
        return (Resolve-Path $Binary).Path
    }
    $repo = Split-Path -Parent $PSScriptRoot
    foreach ($candidate in @(
        (Join-Path $repo "target\debug\ibis.exe"),
        (Join-Path $repo "target\release\ibis.exe")
    )) {
        if (Test-Path $candidate) { return $candidate }
    }
    throw "No ibis.exe under target\debug or target\release; pass -Binary."
}

function Start-KitDaemon {
    $exe = Resolve-Binary
    $configPath = Write-KitConfig
    $stdout = Join-Path $Root "daemon.stdout.log"
    $stderr = Join-Path $Root "daemon.stderr.log"
    $pidPath = Join-Path $Root "daemon.pid"

    if (Get-DaemonPid) { throw "Kit daemon already running; use -Action Stop first." }
    if (Test-TcpPort "127.0.0.1" $Port) { throw "Port $Port is already in use." }
    if (Test-TcpPort "127.0.0.1" $DbPort) { throw "Port $DbPort is already in use." }

    # The ambient shell may carry the plugin runtime (the OpenCode/VSIX
    # environment sets RUNTIME_MODE=plugin and IBIS_DATA_DIR). The kit is a
    # personal daemon with its own store; pin every override explicitly.
    $env:RUNTIME_MODE = "personal"
    $env:IBIS_DATA_DIR = $Root
    $env:IBIS_MCP_URL = "http://127.0.0.1:$Port/mcp"
    $env:SURREAL_URL = "ws://127.0.0.1:$DbPort/rpc"

    $proc = Start-Process -FilePath $exe `
        -ArgumentList @("run", "--mode", "sse", "--port", "$Port", "--config", "`"$configPath`"", "--log-level", "INFO") `
        -WorkingDirectory $Root `
        -RedirectStandardOutput $stdout `
        -RedirectStandardError $stderr `
        -PassThru -WindowStyle Hidden
    Set-Content -Path $pidPath -Value $proc.Id -Encoding ascii

    $deadline = (Get-Date).AddSeconds($WaitSecs)
    while ((Get-Date) -lt $deadline) {
        if ($proc.HasExited) {
            throw "Kit daemon exited with code $($proc.ExitCode). See $stderr."
        }
        if (Test-TcpPort "127.0.0.1" $Port 500) { break }
        Start-Sleep -Milliseconds 500
    }
    if (-not (Test-TcpPort "127.0.0.1" $Port 500)) {
        throw "Kit daemon did not answer on 127.0.0.1:$Port within $WaitSecs s."
    }

    $sources = $null
    while ((Get-Date) -lt $deadline) {
        try {
            $sources = Get-KitSources
            if ($sources.sources.Count -ge 5) { break }
        } catch {
            # The API is up before the watcher has seeded every source.
        }
        Start-Sleep -Milliseconds 750
    }
    if (-not $sources -or $sources.sources.Count -lt 5) {
        $count = if ($sources) { $sources.sources.Count } else { 0 }
        throw "Expected 5 log sources, saw $count. Check $(Join-Path $Root 'daemon.log')."
    }

    $hash = (Get-FileHash -Algorithm SHA256 $exe).Hash
    $configHash = (Get-FileHash -Algorithm SHA256 $configPath).Hash
    $base = "http://127.0.0.1:$Port"
    $started = Get-Date

    Write-Host ""
    Write-Host "WQ-11 H2 review kit ready."
    Write-Host "  root        $Root"
    Write-Host "  daemon      pid $($proc.Id), $base"
    Write-Host "  settings    $base/settings/  -> Logs tab"
    Write-Host "  binary      $exe"
    Write-Host "  sha256      $hash"
    Write-Host "  config      $configPath"
    Write-Host "  config hash $configHash"
    Write-Host ""
    Write-Host ("{0,-10} {1,-14} {2,-8} {3,-10} {4,-8} {5}" -f "PROJECT", "PATTERN", "STATE", "VERSION", "CONF", "COMMIT")
    foreach ($source in $sources.sources) {
        $version = if ($source.version_ref) { $source.version_ref } else { "n/a" }
        $commit = if ($source.resolved_commit) { $source.resolved_commit } else { "n/a" }
        Write-Host ("{0,-10} {1,-14} {2,-8} {3,-10} {4,-8} {5}" -f `
            $source.project, $source.pattern, $source.state, $version, $source.confidence, $commit)
    }
    Write-Host ""
    Write-Host "Open the Settings URL, go to Logs, and time each source."
    Write-Host "Then run: pwsh -NoProfile -File .\scripts\wq11-h2-review-kit.ps1 -Action Collect"
    Write-Host "Stop with: pwsh -NoProfile -File .\scripts\wq11-h2-review-kit.ps1 -Action Stop"
    Write-Host ""

    $meta = [ordered]@{
        generated_at = $started.ToString("o")
        root = $Root
        base_url = $base
        binary = $exe
        binary_sha256 = $hash
        config = $configPath
        config_sha256 = $configHash
        daemon_pid = $proc.Id
        sources = $sources.sources
        counts = $sources.counts
    }
    $meta | ConvertTo-Json -Depth 20 | Set-Content -Path (Join-Path $Root "kit.json") -Encoding utf8
}

function Write-Worksheet {
    $sources = Get-KitSources
    $metaPath = Join-Path $Root "kit.json"
    $meta = if (Test-Path $metaPath) { Get-Content $metaPath -Raw | ConvertFrom-Json } else { $null }
    $preSources = @{}
    if ($meta) {
        foreach ($pre in $meta.sources) { $preSources[$pre.id] = $pre }
    }
    $lines = [System.Collections.Generic.List[string]]::new()
    $lines.Add("# WQ-11 H2 owner proof - timing worksheet")
    $lines.Add("")
    $lines.Add("**Date:** $(Get-Date -Format 'yyyy-MM-dd HH:mm')")
    $lines.Add("**Root:** ``$Root``")
    $lines.Add("**Settings:** http://127.0.0.1:$Port/settings/ -> Logs")
    if ($meta) {
        $lines.Add("**Binary SHA256:** ``$($meta.binary_sha256)``")
        $lines.Add("**Config SHA256:** ``$($meta.config_sha256)``")
    }
    $lines.Add("")
    $lines.Add("Criteria (WQ-11 H2): auto-confirmed >= 70% of the rows that need a")
    $lines.Add("decision (auto + review); review <= 1 minute per source.")
    $lines.Add("")
    $lines.Add("Expected = state at Start; Actual = state after the review actions.")
    $lines.Add("")
    $lines.Add("| # | Project | Pattern | Expected | Actual | Start | End | Seconds | Action | Note |")
    $lines.Add("|---|---|---|---|---|---|---|---|---|---|")
    $index = 1
    foreach ($source in $sources.sources) {
        $expected = if ($preSources.ContainsKey($source.id)) { $preSources[$source.id].state } else { $source.state }
        $lines.Add("| $index | $($source.project) | ``$($source.pattern)`` | $expected | $($source.state) | | | | | |")
        $index += 1
    }
    $lines.Add("")
    if ($meta) {
        $lines.Add("At start: auto=$($meta.counts.auto) review=$($meta.counts.review) manual=$($meta.counts.manual) stale=$($meta.counts.stale)")
    }
    $lines.Add("Current:  auto=$($sources.counts.auto) review=$($sources.counts.review) manual=$($sources.counts.manual) stale=$($sources.counts.stale)")
    $lines.Add("")
    $lines.Add("## Owner sign-off")
    $lines.Add("")
    $lines.Add("- [ ] I reviewed every row in the Logs tab.")
    $lines.Add("- [ ] The review of each review row took <= 1 minute.")
    $lines.Add("- [ ] Auto-confirmed rows are >= 70% of (auto + review) at start.")
    $lines.Add("- [ ] Screenshot of the Logs tab attached.")
    $lines.Add("")
    $lines.Add("Name: ____________________  Date: ____________________")
    $lines.Add("")
    $lines.Add("Notes:")
    $lines.Add("")
    $worksheetPath = Join-Path $Root "worksheet.md"
    Set-Content -Path $worksheetPath -Value ($lines -join "`n") -Encoding utf8
    Write-Host "Worksheet: $worksheetPath"
    return $worksheetPath
}

function Collect-Evidence {
    $sources = Get-KitSources
    $details = @()
    foreach ($source in $sources.sources) {
        $encoded = [uri]::EscapeDataString($source.id)
        $detail = Invoke-RestMethod -Uri "http://127.0.0.1:$Port/api/v1/logs/sources/$encoded" -TimeoutSec 10
        $details += $detail
    }
    $evidence = [ordered]@{
        generated_at = (Get-Date).ToString("o")
        list = $sources
        details = $details
    }
    $evidencePath = Join-Path $Root "evidence.json"
    $evidence | ConvertTo-Json -Depth 20 | Set-Content -Path $evidencePath -Encoding utf8
    $worksheet = Write-Worksheet
    Write-Host "Evidence:  $evidencePath"
    Write-Host "Worksheet: $worksheet"
}

switch ($Action) {
    "Start" {
        Initialize-KitRoot
        if ($NoStart) {
            $configPath = Write-KitConfig
            Write-Host "Prepared $Root (no daemon started)."
            Write-Host "Config: $configPath"
            return
        }
        Start-KitDaemon
    }
    "Stop" {
        Stop-KitDaemon
    }
    "Status" {
        $sources = Get-KitSources
        $sources | ConvertTo-Json -Depth 10
    }
    "Collect" {
        Collect-Evidence
    }
}
