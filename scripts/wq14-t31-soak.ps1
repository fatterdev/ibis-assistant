# WQ-14 T3.1 - reproducible health collector soak.
#
# Default: 24 h (86400 s). Use -Smoke for the bounded 10-minute gate.
# The script starts an isolated SurrealDB 4.0 sidecar when nothing is listening
# on the port, sets the live-test env, runs the soak test with --nocapture and
# writes the output to a timestamped log. The sidecar is stopped in `finally`.
#
# Examples:
#   pwsh -NoProfile -File scripts/wq14-t31-soak.ps1 -Smoke
#   pwsh -NoProfile -File scripts/wq14-t31-soak.ps1 -Seconds 86400
#
# The real 24 h run is time-gated; T3.1 remains `partial` until this completes
# and the summary is recorded in docs/planning/2026-11-30-wq14-t31-evidence.md.

[CmdletBinding()]
param(
    [int]$Seconds = 86400,
    [switch]$Smoke,
    [int]$Port = 38000,
    [string]$SurrealExe = 'C:\devbin\cargo\bin\surreal.exe',
    [string]$DataDir = 'C:\Users\fabio\AppData\Local\Temp\opencode\wq14-t31-soak',
    [string]$OutDir = 'C:\Users\fabio\AppData\Local\Temp\opencode\wq14-t31-soak\logs'
)

$ErrorActionPreference = 'Stop'
if ($Smoke) { $Seconds = 600 }

$root = Split-Path -Parent $PSScriptRoot
$timestamp = Get-Date -Format 'yyyyMMdd-HHmmss'
$dbDir = Join-Path $DataDir 'db'
New-Item -ItemType Directory -Force -Path $DataDir | Out-Null
New-Item -ItemType Directory -Force -Path $dbDir | Out-Null
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null

function Test-Port {
    param([int]$Port)
    # A TCP connect is authoritative; Get-NetTCPConnection can miss a
    # listening socket depending on the shell's privileges.
    $client = New-Object Net.Sockets.TcpClient
    try {
        $client.Connect('127.0.0.1', $Port)
        return $true
    } catch {
        return $false
    } finally {
        $client.Dispose()
    }
}

$url = "ws://127.0.0.1:$Port"
$started = $false
$proc = $null
$exitCode = 1
try {
    if (-not (Test-Port -Port $Port)) {
        if (-not (Test-Path -LiteralPath $SurrealExe)) {
            throw "SurrealDB 4.0 binary not found: $SurrealExe"
        }
        $surrealLog = Join-Path $OutDir "surreal-$timestamp.log"
        $dbUrl = 'surrealkv://' + ($dbDir -replace '\\', '/')
        Write-Host "starting SurrealDB 4.0 on 127.0.0.1:$Port (path $dbDir)"
        $proc = Start-Process -FilePath $SurrealExe -ArgumentList @(
            'start', '--bind', "127.0.0.1:$Port", '--username', 'root', '--password', 'root', $dbUrl
        ) -RedirectStandardOutput $surrealLog -RedirectStandardError "$surrealLog.err" -PassThru -WindowStyle Hidden
        $started = $true
        $ready = $false
        for ($i = 0; $i -lt 120; $i++) {
            Start-Sleep -Milliseconds 500
            if (Test-Port -Port $Port) { $ready = $true; break }
            if ($proc.HasExited) { break }
        }
        if (-not $ready) {
            throw "SurrealDB did not listen on 127.0.0.1:$Port; see $surrealLog"
        }
    } else {
        Write-Host "using the SurrealDB already listening on 127.0.0.1:$Port"
    }

    $env:IBIS_SPIKE_SURREAL_URL = $url
    $env:IBIS_LIVE_REQUIRED = '1'
    $env:IBIS_SOAK_SECS = "$Seconds"
    $env:IBIS_SOAK_DB_PATH = $dbDir
    if ($Smoke) {
        # Bounded smoke: exercise light/full/rollup several times.
        $env:IBIS_SOAK_LIGHT_SECS = '5'
        $env:IBIS_SOAK_FULL_SECS = '30'
        $env:IBIS_SOAK_ROLLUP_SECS = '30'
    } else {
        # Real 24 h run: production light/full cadence, hourly rollup so the
        # retention/outcome path runs 24 times in the window.
        $env:IBIS_SOAK_LIGHT_SECS = '60'
        $env:IBIS_SOAK_FULL_SECS = '900'
        $env:IBIS_SOAK_ROLLUP_SECS = '3600'
    }
    $testLog = Join-Path $OutDir "soak-$timestamp.log"
    Write-Host "soak seconds=$Seconds log=$testLog"
    Push-Location $root
    try {
        & cargo test -p ibis-server --test live_health_soak -- --ignored --test-threads=1 --nocapture 2>&1 |
            Tee-Object -FilePath $testLog
        $exitCode = $LASTEXITCODE
    } finally {
        Pop-Location
    }
    Write-Host "soak exit=$exitCode log=$testLog"
    if ($exitCode -ne 0) {
        throw "soak test failed (exit $exitCode); see $testLog"
    }
} finally {
    if ($started -and $null -ne $proc -and -not $proc.HasExited) {
        Write-Host "stopping SurrealDB pid=$($proc.Id)"
        Stop-Process -Id $proc.Id -Force -ErrorAction SilentlyContinue
    }
}
