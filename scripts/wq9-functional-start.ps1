#!/usr/bin/env pwsh
# Start the isolated WQ-9 functional-test daemon (test store only).
#
#   pwsh -NoProfile -File scripts/wq9-functional-start.ps1
#   pwsh -NoProfile -File scripts/wq9-functional-start.ps1 -ResetDb
#
# The daemon resolves config.json from its own directory (bin/) first, so bin/
# gets a byte-identical copy of the store config: cfg.log_file stays the store's
# plugin.log and cfg.db_data_path creates no store\bin\db directory.
# Ports 3034 (HTTP MCP) / 18014 (SurrealDB) never collide with the shadow
# window (3031/18011) or the soak store (3032/18012). Each start truncates
# plugin.log so boot and structural timings are per-run.
# -ResetDb wipes <Root>\db only (repo + evidence are kept).
#
# The ast-grep config root must be the store root (sgconfig.yml + rules/), NOT
# bin/: find_sg_config_dir() accepts any directory holding sgconfig.yml, so a
# copy beside sg makes bin/ the source root and the sync copies an empty rule
# set onto itself (sg scan then matches nothing for every language).

[CmdletBinding()]
param(
    [string]$Root = "C:\Users\fabio\.local\share\opencode\ibis-test-wq9",
    [int]$Port = 3034,
    [int]$SurrealPort = 18014,
    [int]$StartupTimeoutSecs = 600,
    [switch]$ResetDb
)

$ErrorActionPreference = "Stop"

if ($Port -ne 3034 -or $SurrealPort -ne 18014) {
    throw "Refusing non-test ports ($Port/$SurrealPort); this script owns 3034/18014."
}
if ($Root -notmatch 'ibis-test-wq9$') {
    throw "Refusing a non-test root: $Root"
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

$configPath = Join-Path $Root "config.json"
$bin = Join-Path $Root "bin\ibis.exe"
$pidPath = Join-Path $Root "daemon.pid"
$logPath = Join-Path $Root "plugin.log"

if (-not (Test-Path $configPath)) { throw "Missing test config: $configPath" }
if (-not (Test-Path $bin)) { throw "Missing test binary: $bin" }

if (Test-Path $pidPath) {
    $oldPid = Get-Content $pidPath -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($oldPid -and (Get-Process -Id ([int]$oldPid) -ErrorAction SilentlyContinue)) {
        throw "Test daemon already running (pid $oldPid). Stop it with scripts/wq9-shadow-stop.ps1 -ShadowRoot $Root."
    }
    Remove-Item $pidPath -Force -ErrorAction SilentlyContinue
}
if (Test-TcpPort "127.0.0.1" $Port) { throw "Port $Port is already in use." }
if (Test-TcpPort "127.0.0.1" $SurrealPort) { throw "Port $SurrealPort is already in use." }

if ($ResetDb) {
    $db = Join-Path $Root "db"
    if (Test-Path $db) { Remove-Item $db -Recurse -Force }
    Write-Host "Reset the test database ($db)."
}

# Remove artefacts that would make bin/ look like the ast-grep source root.
$staleBinConfig = Join-Path $Root "bin\sgconfig.yml"
$staleBinRules = Join-Path $Root "bin\rules"
if (Test-Path $staleBinConfig) {
    Remove-Item $staleBinConfig -Force
    Write-Host "Removed bin\sgconfig.yml so the store root stays the ast-grep source root."
}
if (Test-Path $staleBinRules) {
    Remove-Item $staleBinRules -Recurse -Force
    Write-Host "Removed bin\rules (copied by an earlier run)."
}

# The store root must own a real rule set; the daemon syncs it into bin/.
$rootConfig = Join-Path $Root "sgconfig.yml"
$rootRules = Join-Path $Root "rules"
if (-not (Test-Path $rootConfig) -or -not (Test-Path $rootRules)) {
    throw "Missing ast-grep assets in the store root ($rootConfig / $rootRules); copy them from the repo's sgconfig.yml + rules/."
}
$ruleCount = (Get-ChildItem $rootRules -File | Measure-Object).Count
if ($ruleCount -eq 0) { throw "The store rule set is empty: $rootRules" }
Write-Host "ast-grep source root: $Root ($ruleCount rule files)"

Copy-Item $configPath (Join-Path $Root "bin\config.json") -Force
Set-Content -Path $logPath -Value "" -Encoding utf8

$env:IBIS_DATA_DIR = $Root
$env:SURREAL_URL = "ws://127.0.0.1:$SurrealPort/rpc"
$env:RUNTIME_MODE = "personal"
$env:LOG_LEVEL = "DEBUG"

$startedAt = Get-Date
$proc = Start-Process -FilePath $bin `
    -ArgumentList @("run", "--mode", "sse", "--port", "$Port") `
    -WorkingDirectory $Root `
    -RedirectStandardOutput (Join-Path $Root "daemon.stdout.log") `
    -RedirectStandardError (Join-Path $Root "daemon.stderr.log") `
    -PassThru -WindowStyle Hidden

Set-Content -Path $pidPath -Value $proc.Id -Encoding ascii

$deadline = (Get-Date).AddSeconds($StartupTimeoutSecs)
$ready = $false
while ((Get-Date) -lt $deadline) {
    if ($proc.HasExited) { break }
    if (Test-TcpPort "127.0.0.1" $Port 500) { $ready = $true; break }
    Start-Sleep -Milliseconds 1000
}

if (-not $ready) {
    Write-Host "Test daemon did not answer on 127.0.0.1:$Port within $StartupTimeoutSecs s."
    Get-Content $logPath -Tail 20 -ErrorAction SilentlyContinue
    if (-not $proc.HasExited) { Stop-Process -Id $proc.Id -Force -ErrorAction SilentlyContinue }
    Remove-Item $pidPath -Force -ErrorAction SilentlyContinue
    exit 1
}

$bootMs = [int]((Get-Date) - $startedAt).TotalMilliseconds
Write-Host "Test daemon ready in $bootMs ms (pid $($proc.Id)), store $Root"
Write-Host "  HTTP MCP  http://127.0.0.1:$Port/mcp"
Write-Host "  SurrealDB ws://127.0.0.1:$SurrealPort/rpc"
Write-Host "  log       $logPath"
