#requires -Version 5.1
<#
.SYNOPSIS
    Register or remove the Ibis nightly live-eval task (WQ-12 F10).

.DESCRIPTION
    Creates a current-user Task Scheduler job that runs the hidden VBS launcher
    daily. It needs no elevation and never starts StrixServer/StrixEmbed; the
    nightly script checks those manual services and fails open with an
    actionable log entry when they are down.

.PARAMETER At
    Local daily start time (default 03:30).

.PARAMETER TaskName
    Task Scheduler name (default "Ibis Nightly Live Eval").

.PARAMETER Unregister
    Remove the task instead of creating it.
#>
[CmdletBinding()]
param(
    [string]$At = "03:30",
    [string]$TaskName = "Ibis Nightly Live Eval",
    [switch]$Unregister
)

$ErrorActionPreference = "Stop"
$vbs = Join-Path $PSScriptRoot "nightly-live-eval.vbs"
$ps1 = Join-Path $PSScriptRoot "nightly-live-eval.ps1"
if (-not (Test-Path -LiteralPath $vbs)) { throw "Missing launcher: $vbs" }
if (-not (Test-Path -LiteralPath $ps1)) { throw "Missing script: $ps1" }

if ($Unregister) {
    $existing = Get-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue
    if ($existing) {
        Unregister-ScheduledTask -TaskName $TaskName -Confirm:$false
        Write-Host "Removed scheduled task '$TaskName'."
    } else {
        Write-Host "Scheduled task '$TaskName' was not registered."
    }
    return
}

$action = New-ScheduledTaskAction -Execute "wscript.exe" -Argument ("//B //Nologo `"{0}`"" -f $vbs)
$trigger = New-ScheduledTaskTrigger -Daily -At $At
$settings = New-ScheduledTaskSettingsSet `
    -StartWhenAvailable `
    -DontStopOnIdleEnd `
    -ExecutionTimeLimit (New-TimeSpan -Hours 2) `
    -MultipleInstances IgnoreNew

Register-ScheduledTask `
    -TaskName $TaskName `
    -Action $action `
    -Trigger $trigger `
    -Settings $settings `
    -RunLevel Limited `
    -Description "Ibis nightly live-eval gate: replay + Strix live memory-capture + SurrealDB retrieval/observations. See docs/nightly_live_eval.md." `
    -Force | Out-Null

$task = Get-ScheduledTask -TaskName $TaskName
$info = Get-ScheduledTaskInfo -TaskName $TaskName
Write-Host ("Registered '{0}' ({1}), next run {2}." -f $task.TaskName, $task.State, $info.NextRunTime)
Write-Host "Run it now with: Start-ScheduledTask -TaskName '$TaskName'"
