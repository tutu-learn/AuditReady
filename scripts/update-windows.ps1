#Requires -RunAsAdministrator
<#
.SYNOPSIS
    Update an existing AuditReady installation to the latest (or a given) release.

.DESCRIPTION
    Keeps the existing configuration and scheduled task; only replaces the
    binary and helper scripts.

.PARAMETER Version
    Release tag to install (default: latest).

.PARAMETER InstallDir
    Directory containing auditready.exe (default: C:\Program Files\AuditReady).

.PARAMETER ConfigDir
    Directory containing appsettings.json (default: C:\ProgramData\AuditReady).

.PARAMETER TaskName
    Name of the scheduled task (default: AuditReady).

.EXAMPLE
    .\update-windows.ps1

.EXAMPLE
    .\update-windows.ps1 -Version v1.2.3
#>
param(
    [string]$Version = "latest",
    [string]$InstallDir = "C:\Program Files\AuditReady",
    [string]$ConfigDir = "C:\ProgramData\AuditReady",
    [string]$TaskName = "AuditReady"
)

$ErrorActionPreference = "Stop"

# If launched by the running AuditReady agent, re-run detached so the update
# survives the scheduled task/process being stopped while the binary is replaced.
$parentPid = (Get-CimInstance Win32_Process -Filter "ProcessId=$PID").ParentProcessId
$parentName = (Get-Process -Id $parentPid -ErrorAction SilentlyContinue).ProcessName
if (-not $env:AUDITREADY_UPDATE_DETACHED -and ($parentName -eq "auditready" -or -not [Environment]::UserInteractive)) {
    $env:AUDITREADY_UPDATE_DETACHED = "1"
    $logFile = Join-Path $env:ProgramData "AuditReady\update.log"
    New-Item -ItemType Directory -Path (Split-Path $logFile) -Force | Out-Null
    Start-Process -FilePath "powershell.exe" `
        -ArgumentList "-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File", "`"$PSCommandPath`"" `
        -WindowStyle Hidden `
        -RedirectStandardOutput $logFile `
        -RedirectStandardError ($logFile + ".err")
    Write-Host "AuditReady update detached; log: $logFile"
    exit 0
}

# Windows Task Scheduler gives a console program a visible terminal window.
# Launch the agent through a headless conhost instead so nothing ever appears
# (conhost --headless: Windows 10 1809+ / Server 2019+). Idempotent: tasks that
# already use it are left alone; this also repairs tasks made by older scripts.
function Set-HiddenLaunch([string]$Name) {
    $t = Get-ScheduledTask -TaskName $Name -ErrorAction SilentlyContinue
    if (-not $t) { return }
    $a = $t.Actions[0]
    if ($a.Execute -imatch 'conhost' -or $a.Execute -notmatch 'auditready\.exe$') { return }
    $na = New-ScheduledTaskAction -Execute "conhost.exe" `
        -Argument ('--headless "{0}" {1}' -f $a.Execute, $a.Arguments)
    Set-ScheduledTask -TaskName $Name -Action $na | Out-Null
    Write-Host "Repaired $Name to launch without a console window."
}

$Repo = "tutu-learn/AuditReady"
$Target = "x86_64-pc-windows-msvc"

$BinaryPath = Join-Path $InstallDir "auditready.exe"
if (-not (Test-Path $BinaryPath)) {
    throw "No existing installation at $BinaryPath. Use install-windows.ps1 for a fresh install."
}

# Resolve version.
if ($Version -eq "latest") {
    $release = Invoke-RestMethod -Uri "https://api.github.com/repos/$Repo/releases/latest" -UseBasicParsing
    $Version = $release.tag_name
    if (-not $Version) {
        throw "Failed to determine latest version"
    }
}

$Asset = "auditready-${Target}.zip"
$DownloadUrl = "https://github.com/$Repo/releases/download/$Version/$Asset"

Write-Host "Updating AuditReady to $Version for $Target..."

$TmpDir = Join-Path $env:TEMP "auditready-update-$([System.Guid]::NewGuid())"
New-Item -ItemType Directory -Path $TmpDir -Force | Out-Null

try {
    $ZipPath = Join-Path $TmpDir $Asset
    Invoke-WebRequest -Uri $DownloadUrl -OutFile $ZipPath -UseBasicParsing

    Expand-Archive -Path $ZipPath -DestinationPath $TmpDir -Force
    $ExtractedDir = Join-Path $TmpDir "auditready"

    # Stop the scheduled task before replacing the running executable.
    $task = Get-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue
    if ($task) {
        Stop-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue

        # Repair tasks registered before the 72h fix: Task Scheduler's default
        # ExecutionTimeLimit (PT72H) force-stops the agent ~3 days after task
        # start, and nothing restarts it until reboot. Updating the binary
        # alone never touches the task settings, so enforce PT0S (unlimited).
        if ($task.Settings.ExecutionTimeLimit -ne "PT0S") {
            $task.Settings.ExecutionTimeLimit = "PT0S"
            Set-ScheduledTask -TaskName $TaskName -Settings $task.Settings | Out-Null
            Write-Host "Repaired scheduled task settings (removed 72h execution time limit)."
        }
    }

    # Repair older client tasks that were created without automatic restart settings.
    $clientTaskName = "AuditReady-Client"
    $clientTask = Get-ScheduledTask -TaskName $clientTaskName -ErrorAction SilentlyContinue
    if ($clientTask) {
        $repaired = $false
        if ($clientTask.Settings.ExecutionTimeLimit -ne "PT0S") {
            $clientTask.Settings.ExecutionTimeLimit = "PT0S"
            $repaired = $true
        }
        if ($clientTask.Settings.RestartCount -lt 3) {
            $clientTask.Settings.RestartCount = 3
            $clientTask.Settings.RestartInterval = "PT1M"
            $repaired = $true
        }
        if ($repaired) {
            Set-ScheduledTask -TaskName $clientTaskName -Settings $clientTask.Settings | Out-Null
            Write-Host "Repaired client task settings (unlimited runtime + auto-restart on failure)."
        }
    }

    Set-HiddenLaunch $TaskName
    Set-HiddenLaunch "AuditReady-Client"

    # Stopping the task is asynchronous and best-effort: kill any lingering
    # agent processes, then wait for the file lock on the executable to be
    # released before overwriting it.
    Get-Process -Name "auditready" -ErrorAction SilentlyContinue |
        Stop-Process -Force -ErrorAction SilentlyContinue
    $unlocked = $false
    for ($i = 0; $i -lt 15; $i++) {
        try {
            $stream = [System.IO.File]::Open($BinaryPath, 'Open', 'ReadWrite', 'None')
            $stream.Close()
            $unlocked = $true
            break
        } catch {
            Start-Sleep -Seconds 1
        }
    }
    if (-not $unlocked) {
        throw "$BinaryPath is still locked by another process after 15s."
    }

    # Update binary.
    Copy-Item -Path (Join-Path $ExtractedDir "auditready.exe") `
        -Destination $BinaryPath -Force
    Write-Host "Updated $BinaryPath"

    # Update helper scripts if present in the release archive.
    $scripts = @(
        "restart-windows.ps1",
        "update-token-windows.ps1",
        "update-windows.ps1",
        "update-client-windows.ps1",
        "enable-client-mode-windows.ps1",
        "watchdog-client-windows.ps1"
    )
    foreach ($script in $scripts) {
        $source = Join-Path $ExtractedDir $script
        if (Test-Path $source) {
            Copy-Item -Path $source -Destination (Join-Path $InstallDir $script) -Force
            Write-Host "Updated ${InstallDir}\${script}"
        }
    }

    # Ensure config directory exists.
    New-Item -ItemType Directory -Path $ConfigDir -Force | Out-Null

    # Start the scheduled task again.
    if ($task) {
        Start-ScheduledTask -TaskName $TaskName
        Write-Host ""
        Write-Host "AuditReady $Version is installed and running."
        Write-Host "  Status: Get-ScheduledTaskInfo $TaskName"
    } else {
        Write-Host "No $TaskName task found; binary updated. Start the agent manually."
    }

    # The process kill above also stops the per-user client-mode agent, whose
    # task only triggers AtLogon — without a restart it stays down (no tray
    # icon) until the next logon. Packages installed through the store never ran
    # install-windows.ps1 -ClientMode, so create the task when it is missing on
    # a workstation (ProductType 1; servers are left alone), then start it.
    $clientTaskName = "AuditReady-Client"
    $ConfigPath = Join-Path $ConfigDir "appsettings.json"
    $isWorkstation = (Get-CimInstance Win32_OperatingSystem).ProductType -eq 1
    if (-not (Get-ScheduledTask -TaskName $clientTaskName -ErrorAction SilentlyContinue) `
            -and $isWorkstation -and (Test-Path $ConfigPath)) {
        $clientAction = New-ScheduledTaskAction -Execute "conhost.exe" `
            -Argument "--headless `"$BinaryPath`" --config `"$ConfigPath`" --mode client"
        $clientTrigger = New-ScheduledTaskTrigger -AtLogon
        $clientPrincipal = New-ScheduledTaskPrincipal -GroupId "BUILTIN\Users" -RunLevel Limited
        $clientSettings = New-ScheduledTaskSettingsSet `
            -AllowStartIfOnBatteries `
            -DontStopIfGoingOnBatteries `
            -MultipleInstances IgnoreNew `
            -RestartCount 3 `
            -RestartInterval (New-TimeSpan -Minutes 1) `
            -ExecutionTimeLimit ([TimeSpan]::Zero)
        Register-ScheduledTask -TaskName $clientTaskName `
            -Action $clientAction -Trigger $clientTrigger -Principal $clientPrincipal -Settings $clientSettings -Force | Out-Null
        Write-Host "  Client: registered $clientTaskName (it was missing)."
    }
    if (Get-ScheduledTask -TaskName $clientTaskName -ErrorAction SilentlyContinue) {
        Start-ScheduledTask -TaskName $clientTaskName
        Write-Host "  Client: $clientTaskName started."
        Write-Host "  Its tray icon should appear in the notification area within a few seconds."
    }
} finally {
    Remove-Item -Path $TmpDir -Recurse -Force -ErrorAction SilentlyContinue
}
