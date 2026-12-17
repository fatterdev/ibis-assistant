# Deterministic handoff audit for the 0.3.0 closure.
#
# Read-only. Checks:
# - OpenCode sessions (session_v2): active/idle, current directory, collision
#   risk in the closure worktree;
# - session_inbox: pending non-synthetic items in the last 2 h;
# - automations: failed closure/soak jobs, active duplicate closeouts;
# - closure state + runbook: JSON validity, required headings, size/token
#   budget, lease, next checkpoint, last checkpoint age;
# - soak: process alive and final SOAK line.
#
# It prints one compact JSON object. Exit code is always 0; the `notify` flag
# is the contract for the notifier automation.
#
# Usage:
#   pwsh -NoProfile -File scripts/handoff-audit.ps1

[CmdletBinding()]
param(
    [string]$StatePath,
    [string]$RunbookPath,
    [string]$DbPath = 'C:\Users\fabio\.local\share\opencode\opencode.db',
    [string]$SqliteExe = 'C:\devbin\android-sdk\platform-tools\sqlite3.exe'
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
if (-not $StatePath) { $StatePath = Join-Path $root 'docs\planning\2026-12-01-closure-state.json' }
if (-not $RunbookPath) { $RunbookPath = Join-Path $root 'docs\planning\2026-12-01-0.3.0-closure-runbook.md' }

function Convert-ToOffset {
    param($Value)
    if ($null -eq $Value) { return $null }
    if ($Value -is [datetimeoffset]) { return $Value }
    if ($Value -is [datetime]) { return [datetimeoffset]$Value }
    return [datetimeoffset]::Parse([string]$Value, [Globalization.CultureInfo]::InvariantCulture)
}

function Normalize-Path {
    param([string]$Value)
    if (-not $Value) { return '' }
    return ($Value -replace '\\', '/').TrimEnd('/').ToLowerInvariant()
}

$now = Get-Date
$nowOffset = [datetimeoffset]$now
$nowEpochMs = [long]($nowOffset.ToUnixTimeMilliseconds())
$ownerActions = New-Object System.Collections.Generic.List[string]
$alerts = New-Object System.Collections.Generic.List[string]

# --- docs ------------------------------------------------------------------
$state = $null
$stateValid = $false
$stateChars = 0
$runbookChars = 0
$headingsOk = $false
if (Test-Path -LiteralPath $StatePath) {
    $rawState = Get-Content -LiteralPath $StatePath -Raw
    $stateChars = $rawState.Length
    try {
        $state = $rawState | ConvertFrom-Json
        $stateValid = $true
    } catch {
        $alerts.Add("closure-state.json is not valid JSON: $($_.Exception.Message)")
    }
} else {
    $alerts.Add("closure-state.json missing: $StatePath")
}
if (Test-Path -LiteralPath $RunbookPath) {
    $rawRunbook = Get-Content -LiteralPath $RunbookPath -Raw
    $runbookChars = $rawRunbook.Length
    $required = @('Critical path', 'Handoff', 'Checkpoint', 'Decision gate', 'WQ-9')
    $missing = @($required | Where-Object { $rawRunbook -notmatch [regex]::Escape($_) })
    $headingsOk = $missing.Count -eq 0
    if (-not $headingsOk) { $alerts.Add("runbook missing sections: $($missing -join ', ')") }
} else {
    $alerts.Add("closure runbook missing: $RunbookPath")
}
$stateTokens = [math]::Round($stateChars / 4)
$runbookTokens = [math]::Round($runbookChars / 4)
if ($stateChars -gt 8192) { $alerts.Add("closure-state.json is $stateChars chars (>8 KiB); handoff payload too large") }
if ($runbookChars -gt 24576) { $alerts.Add("closure runbook is $runbookChars chars (>24 KiB); keep it scannable") }

# --- lease / checkpoints ---------------------------------------------------
$leaseActive = $false
$leaseOwner = $null
if ($state -and $state.lease_until) {
    $until = Convert-ToOffset $state.lease_until
    $leaseActive = $until -gt $nowOffset
    $leaseOwner = $state.owner
    if (-not $leaseActive) { $alerts.Add("closure lease expired at $($state.lease_until); next session can take it") }
}
if ($state -and $state.next_checkpoint) {
    $next = Convert-ToOffset $state.next_checkpoint
    if ($nowOffset -gt $next.AddMinutes(15)) {
        $ownerActions.Add("checkpoint overdue: $($state.next_checkpoint) (next_action: $($state.next_action))")
    }
} else {
    $alerts.Add("state has no next_checkpoint")
}
if ($state -and $state.checkpoints -and $state.checkpoints.Count -gt 0) {
    $lastAt = Convert-ToOffset ($state.checkpoints[-1].at)
    if ($lastAt -and ($nowOffset - $lastAt).TotalHours -gt 4) {
        $alerts.Add("last checkpoint is older than 4 h ($($state.checkpoints[-1].at))")
    }
}

# --- soak ------------------------------------------------------------------
$soak = if ($state) { $state.soak } else { $null }
$soakAlive = $false
$soakFinal = $null
if ($soak -and $soak.pid) {
    $soakAlive = $null -ne (Get-Process -Id ([int]$soak.pid) -ErrorAction SilentlyContinue)
}
if ($soak -and $soak.log -and (Test-Path -LiteralPath $soak.log)) {
    $soakFinal = Select-String -LiteralPath $soak.log -Pattern '^SOAK seconds=' -ErrorAction SilentlyContinue |
        Select-Object -Last 1
}
if ($soakFinal) {
    if (-not ($soak -and $soak.result)) {
        $ownerActions.Add("soak completed: read the SOAK line and run the decision gate")
    }
} elseif ($soak -and $soak.status -eq 'running' -and -not $soakAlive) {
    $ownerActions.Add("soak is not running and has no SOAK result; diagnose before the closure")
}

# --- OpenCode sessions -----------------------------------------------------
$sessions = @()
$inbox = @()
$automations = @()
if (Test-Path -LiteralPath $DbPath) {
    try {
        $sessionSql = "SELECT id, directory, title, time_updated, time_busy, time_idle, time_suspended, idle_outcome FROM session_v2 ORDER BY time_updated DESC LIMIT 12;"
        $sessionJson = (& $SqliteExe -cmd '.timeout 2000' -json $DbPath $sessionSql 2>$null) -join "`n"
        if ($sessionJson) { $sessions = @($sessionJson | ConvertFrom-Json) }
    } catch {
        $alerts.Add("session_v2 query failed: $($_.Exception.Message)")
    }
    try {
        $inboxSql = "SELECT session_id, type, delivery, time_created FROM session_inbox ORDER BY time_created DESC LIMIT 50;"
        $inboxJson = (& $SqliteExe -cmd '.timeout 2000' -json $DbPath $inboxSql 2>$null) -join "`n"
        if ($inboxJson) { $inbox = @($inboxJson | ConvertFrom-Json) }
    } catch {
        $alerts.Add("session_inbox query failed: $($_.Exception.Message)")
    }
    try {
        $autoSql = "SELECT name, status, next_due_at, last_outcome, failures FROM automation WHERE name LIKE '0.3.0 closure%' OR name LIKE 'WQ-14%' OR name LIKE '%closeout%' ORDER BY name;"
        $autoJson = (& $SqliteExe -cmd '.timeout 2000' -json $DbPath $autoSql 2>$null) -join "`n"
        if ($autoJson) { $automations = @($autoJson | ConvertFrom-Json) }
    } catch {
        $alerts.Add("automation query failed: $($_.Exception.Message)")
    }
} else {
    $alerts.Add("OpenCode DB missing: $DbPath")
}

# The shell automation does not inherit OPENCODE_SESSION_ID. The state owner
# is the expected writer/lease holder; fall back to it so the audit does not
# report the current writer as "another active session".
$currentId = if ($env:OPENCODE_SESSION_ID) { $env:OPENCODE_SESSION_ID } elseif ($state) { $state.owner } else { '' }
$current = @($sessions | Where-Object { $_.id -eq $currentId }) | Select-Object -First 1
$closureDir = Normalize-Path $root
$currentDir = if ($current) { Normalize-Path $current.directory } else { '' }
$currentDirMatches = ($currentDir -ne '' -and $currentDir -eq $closureDir)
if ($current -and -not $currentDirMatches) {
    $alerts.Add("current session dir '$($current.directory)' != closure '$root'; consider opencode.session.move")
}

$active = @()
foreach ($session in $sessions) {
    $busy = if ($null -ne $session.time_busy) { [long]$session.time_busy } else { 0 }
    $idle = if ($null -ne $session.time_idle) { [long]$session.time_idle } else { 0 }
    # `time_busy`/`time_idle` are timestamps; the most recent one wins.
    # `time_suspended` is a timestamp too, not a boolean flag.
    if ($busy -gt $idle) { $active += $session }
}
$activeIds = @($active | ForEach-Object { $_.id })
$activeOther = @($active | Where-Object { $_.id -ne $currentId -and $_.id -ne $leaseOwner })
$activeInClosure = @($activeOther | Where-Object { (Normalize-Path $_.directory) -eq $closureDir })
if ($activeInClosure.Count -gt 0) {
    # Informational: the lease is the write protection. Treating this as an
    # owner action makes the notifier ping its own session in a loop.
    $alerts.Add("another active session is in the closure worktree: $($activeInClosure.id -join ', ')")
}

# Only real owner-facing items count. `synthetic`/`steer` are automation
# prompts (including this notifier's own), so counting them creates a loop.
$pendingInbox = @($inbox | Where-Object {
    $created = if ($null -ne $_.time_created) { [long]$_.time_created } else { 0 }
    $created -gt ($nowEpochMs - 2 * 60 * 60 * 1000) -and $_.type -match 'question|permission|handoff|owner|ask'
})
if ($pendingInbox.Count -gt 0) {
    $ownerActions.Add("session_inbox has $($pendingInbox.Count) pending item(s) in the last 2 h")
}

$failedAutos = @($automations | Where-Object { $_.last_outcome -eq 'failed' -or ([int]$_.failures) -gt 0 })
if ($failedAutos.Count -gt 0) {
    $ownerActions.Add("automation failure: $($failedAutos.name -join ', ')")
}
$activeCloseouts = @($automations | Where-Object { $_.name -match 'closeout' -and $_.status -eq 'active' })
if ($activeCloseouts.Count -gt 0) {
    $ownerActions.Add("active closeout automation present: $($activeCloseouts.name -join ', '); pause it to keep one writer")
}

# --- report ----------------------------------------------------------------
$summary = if ($ownerActions.Count -gt 0) {
    "owner action required: $($ownerActions -join ' | ')"
} elseif ($alerts.Count -gt 0) {
    "alerts: $($alerts -join ' | ')"
} else {
    "handoff clean: state/runbook valid, no pending owner action"
}

$report = [ordered]@{
    at = $now.ToString('o')
    notify = ($ownerActions.Count -gt 0)
    owner_actions = @($ownerActions)
    alerts = @($alerts)
    sessions = [ordered]@{
        current = $currentId
        current_dir = $currentDir
        current_dir_matches_closure = $currentDirMatches
        active = @($active | ForEach-Object {
            [ordered]@{
                id = $_.id
                dir = $_.directory
                title = $_.title
                updated = $_.time_updated
            }
        })
        active_in_closure = @($activeInClosure | ForEach-Object { $_.id })
        idle_count = @($sessions | Where-Object { $activeIds -notcontains $_.id }).Count
    }
    inbox = [ordered]@{
        pending = $pendingInbox.Count
        items = @($pendingInbox | ForEach-Object { [ordered]@{ session = $_.session_id; type = $_.type; delivery = $_.delivery } })
    }
    automations = [ordered]@{
        failed = @($failedAutos | ForEach-Object { [ordered]@{ name = $_.name; outcome = $_.last_outcome; failures = $_.failures } })
        active_closeout = @($activeCloseouts | ForEach-Object { $_.name })
    }
    docs = [ordered]@{
        state_valid = $stateValid
        state_chars = $stateChars
        state_tokens_est = $stateTokens
        runbook_chars = $runbookChars
        runbook_tokens_est = $runbookTokens
        headings_ok = $headingsOk
    }
    lease = [ordered]@{
        owner = $leaseOwner
        active = $leaseActive
        until = if ($state) { $state.lease_until } else { $null }
    }
    soak = [ordered]@{
        status = if ($soak) { $soak.status } else { $null }
        pid = if ($soak) { $soak.pid } else { $null }
        alive = $soakAlive
        final = if ($soakFinal) { $soakFinal.Line.Trim() } else { $null }
    }
    next_checkpoint = if ($state) { $state.next_checkpoint } else { $null }
    next_action = if ($state) { $state.next_action } else { $null }
    summary = $summary
}

$report | ConvertTo-Json -Depth 8

