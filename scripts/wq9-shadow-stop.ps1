# WQ-9 T5.2/T5.3 — stop the isolated shadow daemon.
#
#   pwsh -NoProfile -File .\scripts\wq9-shadow-stop.ps1
#
# Stops only the process recorded in <ShadowRoot>\daemon.pid. The embedded
# SurrealDB sidecar is owned by the daemon (Windows job object), so it goes
# away with its parent. If the daemon is already gone, this is a no-op.

[CmdletBinding()]
param(
    [string]$ShadowRoot = "C:\Users\fabio\.local\share\opencode\ibis-shadow-wq9"
)

$ErrorActionPreference = "Stop"
$pidPath = Join-Path $ShadowRoot "daemon.pid"

if (-not (Test-Path $pidPath)) {
    Write-Host "No shadow daemon pid file at $pidPath (already stopped)."
    exit 0
}

$raw = Get-Content $pidPath -ErrorAction SilentlyContinue | Select-Object -First 1
$daemonPid = 0
if (-not [int]::TryParse([string]$raw, [ref]$daemonPid)) {
    Write-Host "Invalid pid file content '$raw'; removing it."
    Remove-Item $pidPath -Force -ErrorAction SilentlyContinue
    exit 0
}

$proc = Get-Process -Id $daemonPid -ErrorAction SilentlyContinue
if (-not $proc) {
    Write-Host "Shadow daemon pid $daemonPid is not running; removing stale pid file."
    Remove-Item $pidPath -Force -ErrorAction SilentlyContinue
    exit 0
}

Write-Host "Stopping shadow daemon pid $daemonPid ..."
# /T also covers any sidecar that outlived the job object; /F is the last
# resort. The daemon's normal shutdown path is still preferred when the
# console is available; this script is the headless fallback.
& taskkill.exe /PID $daemonPid /T /F 2>&1 | Out-Null
Start-Sleep -Milliseconds 800

if (Get-Process -Id $daemonPid -ErrorAction SilentlyContinue) {
    Stop-Process -Id $daemonPid -Force -ErrorAction SilentlyContinue
    Start-Sleep -Milliseconds 400
}

Remove-Item $pidPath -Force -ErrorAction SilentlyContinue
Write-Host "Shadow daemon stopped. The isolated store is kept for review/rollback."
