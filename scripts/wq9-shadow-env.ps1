# WQ-9 T5.2/T5.3 — shadow environment (dot-source this file).
#
#   . .\scripts\wq9-shadow-env.ps1
#   # then run `ibis ...` or launch OpenCode from this same shell
#
# It only sets process environment variables for the current shell and its
# children. It never starts the daemon and never writes the user's global
# OpenCode config.
#
# The shadow store is isolated from every personal Ibis store:
#   store     C:\Users\fabio\.local\share\opencode\ibis-shadow-wq9
#   HTTP MCP  http://127.0.0.1:3031/mcp
#   SurrealDB ws://127.0.0.1:18011/rpc

[CmdletBinding()]
param(
    [string]$ShadowRoot = "C:\Users\fabio\.local\share\opencode\ibis-shadow-wq9",
    [string]$RepoRoot = "C:\Users\fabio\.local\share\opencode\worktree\936ebc\wq9-t41",
    [int]$Port = 3031,
    [int]$SurrealPort = 18011
)

$ErrorActionPreference = "Stop"

if (-not (Test-Path (Join-Path $ShadowRoot "config.json"))) {
    throw "Shadow config not found: $ShadowRoot\config.json"
}
$bin = Join-Path $ShadowRoot "bin\ibis.exe"
if (-not (Test-Path $bin)) {
    throw "Shadow binary not found: $bin (see the shadow README for the rebuild command)"
}

$env:IBIS_DATA_DIR = $ShadowRoot
$env:IBIS_BIN = $bin
$env:IBIS_MCP_URL = "http://127.0.0.1:$Port/mcp"
$env:RUNTIME_MODE = "plugin"   # CLI config discovery -> <IBIS_DATA_DIR>\config.json
$env:PORT = "$Port"
$env:SURREAL_URL = "ws://127.0.0.1:$SurrealPort/rpc"
$env:IBIS_OPENCODE_RECALL = "1"
$env:IBIS_OPENCODE_RECALL_CHARS = "2400"
$env:IBIS_OPENCODE_TELEMETRY = "1"
$env:IBIS_OPENCODE_AUTOALLOW_READONLY = "0"

Write-Host "Ibis shadow environment:"
Write-Host "  IBIS_DATA_DIR  $env:IBIS_DATA_DIR"
Write-Host "  IBIS_BIN       $env:IBIS_BIN"
Write-Host "  IBIS_MCP_URL   $env:IBIS_MCP_URL"
Write-Host "  SURREAL_URL    $env:SURREAL_URL"
Write-Host "  RUNTIME_MODE   $env:RUNTIME_MODE (CLI only; the daemon uses personal)"
Write-Host ""
Write-Host "Start the shadow daemon (explicit action, not automatic):"
Write-Host "  pwsh -NoProfile -File `"$RepoRoot\scripts\wq9-shadow-start.ps1`""
