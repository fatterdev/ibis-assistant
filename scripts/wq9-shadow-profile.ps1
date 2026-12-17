# WQ-9 T5.2 - write the shadow-window profile into the isolated store.
#
# The 2026-12-16 gate was invalid because the store ran with
# ingest/promotion/decay_sweep disabled (the runbook section 4.4 values), so no
# `dynamics_shadow` lines or maintenance counters were produced. This script
# applies the profile the shadow README requires, idempotently, and keeps a
# backup of the previous config.
#
#   pwsh -NoProfile -File .\scripts\wq9-shadow-profile.ps1
#   pwsh -NoProfile -File .\scripts\wq9-shadow-profile.ps1 -ShadowRoot <path>

[CmdletBinding()]
param(
    [string]$ShadowRoot = "C:\Users\fabio\.local\share\opencode\ibis-shadow-wq9"
)

$ErrorActionPreference = "Stop"

function Ensure-Object {
    param($Parent, [string]$Name)
    if (-not $Parent.PSObject.Properties[$Name]) {
        $Parent | Add-Member -NotePropertyName $Name -NotePropertyValue ([pscustomobject]@{})
    }
    return $Parent.$Name
}

$configPath = Join-Path $ShadowRoot "config.json"
if (-not (Test-Path $configPath)) {
    throw "Shadow config not found: $configPath"
}

$config = Get-Content $configPath -Raw | ConvertFrom-Json
$memory = Ensure-Object $config "memory"
$dynamics = Ensure-Object $memory "dynamics"
$ingest = Ensure-Object $dynamics "ingest"
$retrieval = Ensure-Object $dynamics "retrieval"
$promotion = Ensure-Object $dynamics "promotion"
$decay = Ensure-Object $dynamics "decay_sweep"
$access = Ensure-Object $dynamics "access_log"

$dynamics.enabled = $true
$dynamics.mode = "shadow"
$ingest.enabled = $true
$retrieval.enabled = $false
$promotion.enabled = $true
$decay.enabled = $true
$access.enabled = $true
$config.auto_scan = $false

Copy-Item -LiteralPath $configPath -Destination "$configPath.bak-wq9-profile" -Force
$config | ConvertTo-Json -Depth 40 | Set-Content -LiteralPath $configPath -Encoding utf8

Write-Host "Shadow profile written to $configPath"
Write-Host "  memory.dynamics.enabled      = true"
Write-Host "  memory.dynamics.mode         = shadow"
Write-Host "  ingest.enabled               = true"
Write-Host "  retrieval.enabled            = false"
Write-Host "  promotion.enabled            = true"
Write-Host "  decay_sweep.enabled          = true"
Write-Host "  access_log.enabled           = true"
Write-Host "  auto_scan                    = false"
Write-Host ""
Write-Host "Next: copy the published 0.3.0 binary to $ShadowRoot\bin\ibis.exe,"
Write-Host "restart the daemon with wq9-shadow-start.ps1, then reset window-start.txt."
