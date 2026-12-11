<#
.SYNOPSIS
    Update / repair the AuditReady client-mode installation on this machine.

.DESCRIPTION
    Downloads the latest (or a specific) AuditReady release, replaces the
    binary and helper scripts, repairs the per-user AuditReady-Client scheduled
    task, and restarts it. The main AuditReady task is stopped and started again
    too - Windows keeps the running .exe locked - but its settings and
    configuration are left untouched.

.PARAMETER Version
    Release tag to install (default: latest).

.PARAMETER InstallDir
    Directory containing auditready.exe (default: C:\Program Files\AuditReady).

.PARAMETER ConfigDir
    Directory containing appsettings.json (default: C:\ProgramData\AuditReady).

.PARAMETER ClientTaskName
    Name of the per-user client scheduled task (default: AuditReady-Client).

.PARAMETER MainTaskName
    Name of the main agent scheduled task (default: AuditReady). Only used to
    stop/start it around the binary replacement.

.PARAMETER RegisterWatchdog
    Also register the watchdog-client-windows.ps1 watchdog task so the client
    stays running after crashes.

.EXAMPLE
    # Update the client-mode binary/task and repair settings
    .\update-client-windows.ps1

.EXAMPLE
    # Update to a specific release and register the crash watchdog
    .\update-client-windows.ps1 -Version v1.2.3 -RegisterWatchdog
#>
#Requires -RunAsAdministrator
param(
    [string]$Version = "latest",
    [string]$InstallDir = "C:\Program Files\AuditReady",
    [string]$ConfigDir = "C:\ProgramData\AuditReady",
    [string]$ClientTaskName = "AuditReady-Client",
    [string]$MainTaskName = "AuditReady",
    [switch]$RegisterWatchdog,
    [switch]$Detached
)

$ErrorActionPreference = "Stop"

# Relaunch this update hidden and outside the calling agent's process tree.
# Task Scheduler ends a task by terminating its whole job object, so an update
# started from the client agent was killed at its own Stop-ScheduledTask: the
# binary was replaced, the client stayed stopped, and only a reboot brought the
# tray app back. Win32_Process.Create launches outside that job object;
# conhost --headless keeps the console hidden because Windows Terminal ignores
# -WindowStyle Hidden.
function Start-DetachedUpdate {
    param([string]$LogFile)

    $logDir = Split-Path $LogFile -Parent
    New-Item -ItemType Directory -Path $logDir -Force | Out-Null

    # The agent runs script jobs from a temp file that it deletes as soon as
    # this process exits, so detach onto a private copy.
    $scriptDir = Join-Path $logDir "updates"
    New-Item -ItemType Directory -Path $scriptDir -Force | Out-Null
    Get-ChildItem -Path $scriptDir -Filter "*.ps1" -ErrorAction SilentlyContinue |
        Where-Object { $_.LastWriteTime -lt (Get-Date).AddDays(-2) } |
        Remove-Item -Force -ErrorAction SilentlyContinue
    $copy = Join-Path $scriptDir ("{0}-{1}.ps1" -f `
        [IO.Path]::GetFileNameWithoutExtension($PSCommandPath), [guid]::NewGuid().ToString("N"))
    Copy-Item -LiteralPath $PSCommandPath -Destination $copy -Force

    $psArgs = @(
        "-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass",
        "-File", "`"$copy`"", "-Detached"
    )
    $inner = "--headless powershell.exe " + ($psArgs -join " ")
    try {
        $result = Invoke-CimMethod -ClassName Win32_Process -MethodName Create -Arguments @{
            CommandLine      = "conhost.exe $inner"
            CurrentDirectory = (Split-Path $PSCommandPath -Parent)
        }
        if ($result.ReturnValue -ne 0) {
            throw "Win32_Process.Create returned $($result.ReturnValue)"
        }
    } catch {
        # Last resort when the WMI provider is unavailable on this machine.
        Start-Process -FilePath "conhost.exe" -ArgumentList $inner -WindowStyle Hidden
    }

    Write-Host "AuditReady client update detached; log: $LogFile"
}

# Start a task and confirm it actually reached Running. Start-ScheduledTask
# returns before the process exists and can fail for a task whose Run-As is the
# Users group, so fall back to schtasks /Run rather than leaving the app down
# until the next logon.
function Start-AuditReadyTask {
    param([string]$Name)

    if (-not (Get-ScheduledTask -TaskName $Name -ErrorAction SilentlyContinue)) { return }
    try {
        Start-ScheduledTask -TaskName $Name -ErrorAction Stop
    } catch {
        Write-Host "  $Name : Start-ScheduledTask failed ($($_.Exception.Message)); retrying with schtasks /Run."
        & schtasks.exe /Run /TN $Name *> $null
    }
    for ($i = 0; $i -lt 10; $i++) {
        Start-Sleep -Seconds 1
        if ((Get-ScheduledTask -TaskName $Name -ErrorAction SilentlyContinue).State -eq "Running") { return }
    }
    Write-Warning "$Name did not start; it will run at the next logon. Check Get-ScheduledTaskInfo $Name."
}

$parentPid = (Get-CimInstance Win32_Process -Filter "ProcessId=$PID").ParentProcessId
$parentName = (Get-Process -Id $parentPid -ErrorAction SilentlyContinue).ProcessName
if (-not $Detached -and ($parentName -eq "auditready" -or -not [Environment]::UserInteractive)) {
    $logFile = Join-Path $env:ProgramData "AuditReady\update-client.log"
    Start-DetachedUpdate -LogFile $logFile
    exit 0
}
if ($Detached) {
    # No console to write to: record the detached run for later diagnosis.
    try {
        Start-Transcript -Path (Join-Path $env:ProgramData "AuditReady\update-client.log") -Append | Out-Null
    } catch {}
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

Write-Host "Updating AuditReady client mode to $Version for $Target..."

$TmpDir = Join-Path $env:TEMP "auditready-client-update-$([System.Guid]::NewGuid())"
New-Item -ItemType Directory -Path $TmpDir -Force | Out-Null

try {
    $ZipPath = Join-Path $TmpDir $Asset
    Invoke-WebRequest -Uri $DownloadUrl -OutFile $ZipPath -UseBasicParsing

    Expand-Archive -Path $ZipPath -DestinationPath $TmpDir -Force
    $ExtractedDir = Join-Path $TmpDir "auditready"

    # Stop the client scheduled task before replacing the running executable.
    # The main AuditReady task runs the same .exe, so it must be stopped too:
    # Windows keeps the image locked and the copy would fail otherwise. It is
    # started again below, so this is still a client-focused update.
    $clientTask = Get-ScheduledTask -TaskName $ClientTaskName -ErrorAction SilentlyContinue
    if ($clientTask) {
        Stop-ScheduledTask -TaskName $ClientTaskName -ErrorAction SilentlyContinue
    }
    $mainTask = Get-ScheduledTask -TaskName $MainTaskName -ErrorAction SilentlyContinue
    if ($mainTask) {
        Stop-ScheduledTask -TaskName $MainTaskName -ErrorAction SilentlyContinue
    }

    # Stopping the task is asynchronous and best-effort: kill any lingering
    # auditready processes, then wait for the file lock on the executable to be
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

    # Recreate or repair the client task so it has the current binary path and
    # the auto-restart / unlimited-runtime settings.
    $ConfigPath = Join-Path $ConfigDir "appsettings.json"
    if (-not (Test-Path $ConfigPath)) {
        throw "No configuration at $ConfigPath. Cannot refresh client task."
    }

    if ($clientTask) {
        Stop-ScheduledTask -TaskName $ClientTaskName -ErrorAction SilentlyContinue
        Unregister-ScheduledTask -TaskName $ClientTaskName -Confirm:$false -ErrorAction SilentlyContinue
        Start-Sleep -Seconds 1
    }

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

    Register-ScheduledTask -TaskName $ClientTaskName `
        -Action $clientAction -Trigger $clientTrigger -Principal $clientPrincipal -Settings $clientSettings -Force | Out-Null

    # Start it immediately for the currently logged-in user.
    Start-AuditReadyTask -Name $ClientTaskName

    # Bring the main agent back too - it was stopped only to unlock the binary.
    if ($mainTask) {
        Start-AuditReadyTask -Name $MainTaskName
    }

    Write-Host ""
    Write-Host "AuditReady client mode $Version is installed and running."
    Write-Host "  Status: Get-ScheduledTaskInfo $ClientTaskName"

    if ($RegisterWatchdog) {
        $watchdog = Join-Path $InstallDir "watchdog-client-windows.ps1"
        if (Test-Path $watchdog) {
            & $watchdog -RegisterTask -ClientTaskName $ClientTaskName
        } else {
            Write-Warning "watchdog-client-windows.ps1 not found in $InstallDir; skipping watchdog registration."
        }
    }
} finally {
    # Never return with the agent down because the update failed half-way: the
    # main task is stopped before the binary is replaced, so make sure both the
    # client and the main task are running again on success *and* on error.
    Start-AuditReadyTask -Name $ClientTaskName
    Start-AuditReadyTask -Name $MainTaskName
    Remove-Item -Path $TmpDir -Recurse -Force -ErrorAction SilentlyContinue
}
