# WQ-9 T5.2/T5.3 — optional seed for the isolated shadow store.
#
# Adds a small set of durable team rules/decisions so the recall path has
# something to retrieve before the first captured sessions are distilled.
# It is idempotent only by content, not by title: re-running adds duplicates.
#
#   pwsh -NoProfile -File .\scripts\wq9-shadow-seed.ps1
#   pwsh -NoProfile -File .\scripts\wq9-shadow-seed.ps1 -DryRun
#
# The script refuses to run unless IBIS_DATA_DIR is the shadow store, and it
# requires the shadow daemon to be up. It never writes to a personal store.

[CmdletBinding()]
param(
    [string]$ShadowRoot = "C:\Users\fabio\.local\share\opencode\ibis-shadow-wq9",
    [string]$RepoRoot = "C:\Users\fabio\.local\share\opencode\worktree\936ebc\wq9-t41",
    [string]$Project = "ibis",
    [string]$SeedFile = "",
    [switch]$DryRun
)

$ErrorActionPreference = "Stop"

if (-not $SeedFile) { $SeedFile = Join-Path $RepoRoot "scripts\wq9-shadow\seed-memories.json" }
if (-not (Test-Path $SeedFile)) { throw "Seed file not found: $SeedFile" }

$resolvedShadow = [System.IO.Path]::GetFullPath($ShadowRoot).TrimEnd('\')
$envDataDir = [string]$env:IBIS_DATA_DIR
if ($envDataDir) {
    $resolvedEnv = [System.IO.Path]::GetFullPath($envDataDir).TrimEnd('\')
    if ($resolvedEnv -ne $resolvedShadow) {
        throw "Refusing to seed: IBIS_DATA_DIR=$envDataDir is not the shadow store $resolvedShadow"
    }
}

$bin = Join-Path $ShadowRoot "bin\ibis.exe"
if (-not (Test-Path $bin)) { throw "Shadow binary not found: $bin" }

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

if (-not $DryRun -and -not (Test-TcpPort "127.0.0.1" 3031)) {
    throw "Shadow daemon is not answering on 127.0.0.1:3031. Start it with wq9-shadow-start.ps1 first."
}

$env:IBIS_DATA_DIR = $resolvedShadow
$env:IBIS_MCP_URL = "http://127.0.0.1:3031/mcp"
$env:RUNTIME_MODE = "plugin"

$memories = Get-Content -Raw $SeedFile | ConvertFrom-Json
if (-not $memories) { throw "No memories in $SeedFile" }

$ok = 0
$failed = 0
foreach ($memory in $memories) {
    $title = [string]$memory.title
    $kind = [string]$memory.kind
    $content = [string]$memory.content
    if (-not $title -or -not $kind -or -not $content) {
        Write-Host "SKIP malformed seed entry: $title"
        $failed++
        continue
    }
    if ($DryRun) {
        Write-Host "DRY  $kind | $title"
        continue
    }
    $output = & $bin memory add --project $Project --kind $kind --title $title --text $content --visibility team --confidence 0.9 2>&1
    if ($LASTEXITCODE -eq 0) {
        $ok++
        Write-Host "OK   $kind | $title"
    } else {
        $failed++
        Write-Host "FAIL $kind | $title"
        Write-Host ($output | Select-Object -First 3)
    }
}

Write-Host ""
Write-Host "Seed finished: ok=$ok failed=$failed$(if ($DryRun) { ' (dry run)' })"
if ($failed -gt 0) { exit 1 }
