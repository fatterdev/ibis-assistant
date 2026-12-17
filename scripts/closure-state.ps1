# 0.3.0 closure state probe / handoff checkpoint.
#
# Read-only by default. `-Update` takes the lease (unless another owner holds
# an active lease and -Force is not set), refreshes the live soak counters and
# appends a checkpoint. The script never commits and never starts a soak or a
# workspace test.
#
# Examples:
#   pwsh -NoProfile -File scripts/closure-state.ps1
#   pwsh -NoProfile -File scripts/closure-state.ps1 -Json
#   pwsh -NoProfile -File scripts/closure-state.ps1 -Update -Checkpoint "12:00 check" -NextAction "17:00 check"

[CmdletBinding()]
param(
    [string]$StatePath,
    [string]$SurrealExe = 'C:\devbin\cargo\bin\surreal.exe',
    [string]$Owner = $env:OPENCODE_SESSION_ID,
    [string]$Checkpoint,
    [string]$NextAction,
    [string]$NextCheckpoint,
    [switch]$Json,
    [switch]$Update,
    [switch]$Force
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
if (-not $StatePath) {
    $StatePath = Join-Path $root 'docs\planning\2026-12-01-closure-state.json'
}
if (-not (Test-Path -LiteralPath $StatePath)) {
    throw "closure state not found: $StatePath"
}
if (-not $Owner) { $Owner = 'unknown' }

function Convert-ToOffset {
    param($Value)
    if ($null -eq $Value) { return $null }
    if ($Value -is [datetimeoffset]) { return $Value }
    if ($Value -is [datetime]) { return [datetimeoffset]$Value }
    return [datetimeoffset]::Parse([string]$Value, [Globalization.CultureInfo]::InvariantCulture)
}

$now = Get-Date
$state = Get-Content -LiteralPath $StatePath -Raw | ConvertFrom-Json

# --- lease -----------------------------------------------------------------
if ($Update -and -not $Force -and $state.owner -and $state.owner -ne $Owner -and $state.lease_until) {
    $until = Convert-ToOffset $state.lease_until
    if ($until -gt [datetimeoffset]::Now) {
        throw "state lease held by '$($state.owner)' until $($state.lease_until); read-only, or use -Force after checking"
    }
}

# --- git -------------------------------------------------------------------
Push-Location $root
try {
    $branch = (& git rev-parse --abbrev-ref HEAD).Trim()
    $head = (& git rev-parse --short HEAD).Trim()
    $dirty = @(& git status --porcelain).Count
} finally {
    Pop-Location
}

# --- soak ------------------------------------------------------------------
$soak = $state.soak
$alive = $false
if ($soak.pid) {
    $alive = $null -ne (Get-Process -Id ([int]$soak.pid) -ErrorAction SilentlyContinue)
}
$final = $null
if ($soak.log -and (Test-Path -LiteralPath $soak.log)) {
    $final = Select-String -LiteralPath $soak.log -Pattern '^SOAK seconds=' -ErrorAction SilentlyContinue |
        Select-Object -Last 1
}
$counts = $null
if ($alive -and $soak.port -and $soak.db -and (Test-Path -LiteralPath $SurrealExe)) {
    $sql = 'SELECT count() AS value FROM health_snapshot GROUP ALL; ' +
        'SELECT count() AS value FROM metric_sample GROUP ALL; ' +
        'SELECT count() AS value FROM health_advice GROUP ALL;'
    try {
        $out = $sql | & $SurrealExe sql --endpoint "ws://127.0.0.1:$($soak.port)" `
            --namespace $soak.ns --database $soak.db --username root --password root `
            --hide-welcome 2>$null
        $values = [regex]::Matches(($out -join ' '), 'value:\s*(\d+)') |
            ForEach-Object { $_.Groups[1].Value }
        if ($values.Count -ge 3) {
            $counts = "snapshots=$($values[0]) samples=$($values[1]) advice=$($values[2])"
        } else {
            $counts = 'query returned no counts'
        }
    } catch {
        $counts = 'query failed'
    }
}
$eta = $null
$elapsed = $null
if ($soak.started_at) {
    $started = Convert-ToOffset $soak.started_at
    $eta = $started.AddHours(24)
    $elapsed = (([datetimeoffset]$now) - $started).ToString('hh\:mm')
}
$status = if ($final) { 'done' } elseif ($alive) { 'running' } else { 'not-running' }

# --- update ----------------------------------------------------------------
if ($Update) {
    $state.updated_at = $now.ToString('o')
    $state.owner = $Owner
    $state.lease_until = $now.AddHours(4).ToString('o')
    $state.branch = $branch
    $state.head = $head
    $state.soak.status = $status
    $state.soak.last_check = $now.ToString('o')
    if ($eta) { $state.soak.eta = $eta.ToString('o') }
    if ($counts) { $state.soak.counts = $counts }
    if ($final) { $state.soak.result = $final.Line.Trim() }
    if ($NextAction) { $state.next_action = $NextAction }
    if ($NextCheckpoint) { $state.next_checkpoint = $NextCheckpoint }
    if ($Checkpoint) {
        $entry = [ordered]@{
            at = $now.ToString('o')
            session = $Owner
            action = $Checkpoint
            result = "soak=$status $counts"
            next = $state.next_action
        }
        $state.checkpoints = @($state.checkpoints) + [pscustomobject]$entry
    }
    $state | ConvertTo-Json -Depth 10 | Set-Content -LiteralPath $StatePath -Encoding utf8
}

# --- report ----------------------------------------------------------------
$report = [ordered]@{
    at = $now.ToString('o')
    objective = $state.objective
    owner = $state.owner
    lease_until = $state.lease_until
    branch = $branch
    head = $head
    dirty_files = $dirty
    soak = [ordered]@{
        status = $status
        attempt = $soak.attempt
        pid = $soak.pid
        port = $soak.port
        db = $soak.db
        started_at = $soak.started_at
        elapsed = $elapsed
        eta = if ($eta) { $eta.ToString('o') } else { $null }
        counts = $counts
        result = if ($final) { $final.Line.Trim() } else { $null }
        log = $soak.log
    }
    gates = $state.gates
    next_action = $state.next_action
    open_decisions = $state.open_decisions
}

if ($Json) {
    $report | ConvertTo-Json -Depth 10
} else {
    Write-Host '== 0.3.0 closure state =='
    Write-Host "at:        $($report.at)"
    Write-Host "objective: $($report.objective)"
    Write-Host "owner:     $($report.owner) (lease until $($report.lease_until))"
    Write-Host "branch:    $branch @ $head (dirty=$dirty)"
    Write-Host "soak:      $status attempt=$($soak.attempt) pid=$($soak.pid) port=$($soak.port) elapsed=$elapsed eta=$($report.soak.eta)"
    if ($counts) { Write-Host "counts:    $counts" }
    if ($final) { Write-Host "result:    $($final.Line.Trim())" }
    Write-Host "next:      $($state.next_action)"
    if ($state.open_decisions) {
        Write-Host 'decisions:'
        foreach ($decision in $state.open_decisions) { Write-Host "  - $decision" }
    }
}
