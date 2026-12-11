#Requires -RunAsAdministrator
<#
.SYNOPSIS
    Restart the AuditReady agent scheduled task.

.PARAMETER TaskName
    Name of the scheduled task (default: AuditReady).

.EXAMPLE
    .\restart-windows.ps1
#>
param(
    [string]$TaskName = "AuditReady"
)

$ErrorActionPreference = "Stop"

# Start a task and give it a moment to reach Running. Start-ScheduledTask
# returns before the process exists and can fail for a task whose Run-As is the
# Users group; schtasks /Run is the fallback.
function Start-AuditReadyTask {
    param([string]$Name)

    if (-not (Get-ScheduledTask -TaskName $Name -ErrorAction SilentlyContinue)) { return }
    try {
        Start-ScheduledTask -TaskName $Name -ErrorAction Stop
    } catch {
        & schtasks.exe /Run /TN $Name *> $null
    }
    for ($i = 0; $i -lt 10; $i++) {
        Start-Sleep -Seconds 1
        if ((Get-ScheduledTask -TaskName $Name -ErrorAction SilentlyContinue).State -eq "Running") { return }
    }
    Write-Warning "$Name did not start; it will run at the next logon. Check Get-ScheduledTaskInfo $Name."
}

$task = Get-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue
if (-not $task) {
    throw "Scheduled task $TaskName not found. Is AuditReady installed?"
}

Stop-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue
Start-Sleep -Seconds 2
Start-AuditReadyTask -Name $TaskName

Write-Host "AuditReady restarted successfully."
Write-Host "  Status: Get-ScheduledTaskInfo $TaskName"

# Also restart the per-user client-mode task when it is installed.
$clientTaskName = "AuditReady-Client"
$clientTask = Get-ScheduledTask -TaskName $clientTaskName -ErrorAction SilentlyContinue
if ($clientTask) {
    Stop-ScheduledTask -TaskName $clientTaskName -ErrorAction SilentlyContinue
    Start-Sleep -Seconds 2
    Start-AuditReadyTask -Name $clientTaskName
    Write-Host "AuditReady-Client restarted successfully."
}
