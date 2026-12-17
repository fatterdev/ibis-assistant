# WQ-9 T5.2/T5.3 — start the isolated shadow daemon.
#
# This is an explicit operator action. It is NOT run by the review automation
# and it is not a Windows service. Stop it with wq9-shadow-stop.ps1.
#
#   pwsh -NoProfile -File .\scripts\wq9-shadow-start.ps1
#
# The daemon uses the shadow config (<ShadowRoot>\config.json), the isolated
# store (<ShadowRoot>\db), the isolated log (<ShadowRoot>\plugin.log) and the
# dedicated ports 3031 (HTTP MCP) / 18011 (embedded SurrealDB). No personal
# store is touched.

[CmdletBinding()]
param(
    [string]$ShadowRoot = "C:\Users\fabio\.local\share\opencode\ibis-shadow-wq9",
    [string]$RepoRoot = "C:\Users\fabio\.local\share\opencode\worktree\936ebc\wq9-t41",
    [int]$Port = 3031,
    [int]$SurrealPort = 18011,
    [int]$StartupTimeoutSecs = 90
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

$configPath = Join-Path $ShadowRoot "config.json"
$bin = Join-Path $ShadowRoot "bin\ibis.exe"
$pidPath = Join-Path $ShadowRoot "daemon.pid"
$stdout = Join-Path $ShadowRoot "daemon.stdout.log"
$stderr = Join-Path $ShadowRoot "daemon.stderr.log"
$logPath = Join-Path $ShadowRoot "plugin.log"

if (-not (Test-Path $configPath)) { throw "Missing shadow config: $configPath" }
if (-not (Test-Path $bin)) { throw "Missing shadow binary: $bin (see the shadow README for the rebuild command)" }

if (Test-Path $pidPath) {
    $oldPid = (Get-Content $pidPath -ErrorAction SilentlyContinue | Select-Object -First 1)
    if ($oldPid -and (Get-Process -Id ([int]$oldPid) -ErrorAction SilentlyContinue)) {
        throw "Shadow daemon already running (pid $oldPid). Use wq9-shadow-stop.ps1 first."
    }
    Remove-Item $pidPath -Force -ErrorAction SilentlyContinue
}

if (Test-TcpPort "127.0.0.1" $Port) { throw "Port $Port is already in use (HTTP MCP)." }
if (Test-TcpPort "127.0.0.1" $SurrealPort) { throw "Port $SurrealPort is already in use (SurrealDB)." }

# The daemon runs `personal` so the WQ-9 maintenance loop (promotion /
# decay_sweep) can run after the enforce flip. The config, DB, logs and ports
# are all explicit and isolated; `IBIS_DATA_DIR` is still set for CLI bridge
# discovery.
$env:IBIS_DATA_DIR = $ShadowRoot
$env:IBIS_MCP_URL = "http://127.0.0.1:$Port/mcp"
$env:PORT = "$Port"
$env:SURREAL_URL = "ws://127.0.0.1:$SurrealPort/rpc"
$env:RUNTIME_MODE = "personal"

Write-Host "Starting shadow daemon from $ShadowRoot ..."
$proc = Start-Process -FilePath $bin `
    -ArgumentList @("run", "--mode", "sse", "--port", "$Port", "--log-level", "DEBUG") `
    -WorkingDirectory $ShadowRoot `
    -RedirectStandardOutput $stdout `
    -RedirectStandardError $stderr `
    -PassThru -WindowStyle Hidden

Set-Content -Path $pidPath -Value $proc.Id -Encoding ascii

$deadline = (Get-Date).AddSeconds($StartupTimeoutSecs)
$ready = $false
while ((Get-Date) -lt $deadline) {
    if ($proc.HasExited) { break }
    if (Test-TcpPort "127.0.0.1" $Port 500) { $ready = $true; break }
    Start-Sleep -Milliseconds 500
}

if (-not $ready) {
    Write-Host "Shadow daemon did not answer on 127.0.0.1:$Port within $StartupTimeoutSecs s."
    if (Test-Path $logPath) { Get-Content $logPath -Tail 40 }
    if (-not $proc.HasExited) { Stop-Process -Id $proc.Id -Force -ErrorAction SilentlyContinue }
    Remove-Item $pidPath -Force -ErrorAction SilentlyContinue
    exit 1
}

$startPath = Join-Path $ShadowRoot "window-start.txt"
if (-not (Test-Path $startPath)) {
    Set-Content -Path $startPath -Value (Get-Date).ToString("o") -Encoding ascii
}

Write-Host "Shadow daemon ready."
Write-Host "  pid         $($proc.Id)"
Write-Host "  HTTP MCP    http://127.0.0.1:$Port/mcp"
Write-Host "  SurrealDB   ws://127.0.0.1:$SurrealPort/rpc"
Write-Host "  store       $ShadowRoot"
Write-Host "  log         $logPath"
Write-Host ""
Write-Host "Smoke (no model, read-only):"
Write-Host "  `$env:IBIS_DATA_DIR='$ShadowRoot'; `$env:IBIS_MCP_URL='http://127.0.0.1:$Port/mcp'; `$env:RUNTIME_MODE='plugin'"
Write-Host "  & '$bin' memory session --format text --limit 5 --max-chars 2400 --workspace '$RepoRoot'"
