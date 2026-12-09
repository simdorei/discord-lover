[CmdletBinding()]
param([switch]$Once, [switch]$VersionOnce)

$ErrorActionPreference = 'Stop'
# The launcher can pass a PowerShell 7 module path to Windows PowerShell.
# Load the utility module for this host explicitly before status verification.
Import-Module -Name (Join-Path $PSHOME 'Modules\Microsoft.PowerShell.Utility\Microsoft.PowerShell.Utility.psd1') -ErrorAction Stop
$ScriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$TrayScriptPath = $PSCommandPath
$TrayRuntimePath = Join-Path $ScriptDir 'codex-discord-tray-runtime.ps1'
$TrayRestartRuntimePath = Join-Path $ScriptDir 'codex-discord-tray-restart-runtime.ps1'
$HeadlessLauncher = Join-Path $ScriptDir 'codex-discord-bot-headless.vbs'
$LauncherLogPath = Join-Path $ScriptDir 'discord_launcher.log'
$BotLogPath = Join-Path $ScriptDir 'codex_discord_rust.log'
$StoppedGraceSeconds = 30
$script:MissingSince = $null
$script:LastRunningStatus = $null
$script:LastTrayIcon = $null
$script:LastStatusError = $null
$script:LastStatusErrorAt = [datetime]::MinValue
$script:ExitAllFailureDiagnostic = $null
$script:VersionProbe = $null
$script:VersionProbeStarted = [datetime]::MinValue
$script:VersionProbeLastCompleted = [datetime]::MinValue
$script:VersionProbeBotPid = -1

function Write-LauncherLog {
    param([string]$Message)
    # Diagnostics must never terminate the UI or its error/cleanup handler.
    try {
        $line = ($Message -replace '[\r\n]+', ' ')
        if ($line.Length -gt 700) { $line = $line.Substring(0, 700) }
        $timestamp = (Get-Date).ToString('s')
        Add-Content -LiteralPath $LauncherLogPath -Encoding UTF8 -ErrorAction Stop -Value "[$timestamp] pid=$PID $line"
    } catch { }
}

function Write-TrayStatusError {
    param([string]$Diagnostic)
    $now = [datetime]::UtcNow
    if ($null -eq $script:LastStatusError -or ($now - $script:LastStatusErrorAt).TotalSeconds -ge 60) {
        Write-LauncherLog "tray_status_unavailable $Diagnostic"
        $script:LastStatusErrorAt = $now
    }
    $script:LastStatusError = $Diagnostic
}

function Limit-TrayText {
    param([string]$Text)
    if ($Text.Length -le 63) { return $Text }
    return $Text.Substring(0, 60) + '...'
}

try {
    foreach ($runtimePath in @($TrayRuntimePath, $TrayRestartRuntimePath)) {
        if (-not (Test-Path -LiteralPath $runtimePath -PathType Leaf)) {
            throw "tray runtime script not found: $runtimePath"
        }
    }
    . $TrayRuntimePath
    $RuntimeMode = Resolve-TrayRuntimeMode
    . $TrayRestartRuntimePath
} catch {
    Write-LauncherLog "tray_initialization_failed type=$($_.Exception.GetType().FullName) error=$($_.Exception.Message)"
    throw
}

if ($Once) {
    $status = Get-BotStatus
    if ($status.State -eq 'unknown') { Write-Output 'unknown'; exit 2 }
    if ($status.Running) { Write-Output "running pid=$($status.Pid)"; exit 0 }
    Write-Output 'stopped'
    exit 1
}

if ($VersionOnce) {
    Get-TrayCodexVersions | ConvertTo-Json -Compress
    exit 0
}

function Start-TrayVersionProbe {
    if ($null -ne $script:VersionProbe -or
        ([datetime]::UtcNow - $script:VersionProbeLastCompleted).TotalSeconds -lt 60) { return }
    try {
        $start = New-Object Diagnostics.ProcessStartInfo
        $start.FileName = Join-Path $PSHOME 'powershell.exe'
        $start.Arguments = '-NoProfile -NonInteractive -ExecutionPolicy Bypass -File "' + $TrayScriptPath + '" -VersionOnce'
        $start.WorkingDirectory = $ScriptDir
        $start.UseShellExecute = $false
        $start.CreateNoWindow = $true
        $start.RedirectStandardOutput = $true
        $script:VersionProbe = [Diagnostics.Process]::Start($start)
        $script:VersionProbeStarted = [datetime]::UtcNow
    } catch {
        $script:VersionProbeLastCompleted = [datetime]::UtcNow
        $desktopVersionItem.Text = 'Codex app server file: unavailable'
        $discordVersionItem.Text = 'Discord app server file: unavailable'
        Write-LauncherLog "tray_version_probe_start_failed type=$($_.Exception.GetType().FullName)"
    }
}

function Update-TrayVersionProbe {
    if ($null -eq $script:VersionProbe) { return }
    $discardStale = $false
    try {
        if (-not $script:VersionProbe.HasExited) {
            if (([datetime]::UtcNow - $script:VersionProbeStarted).TotalSeconds -lt 20) { return }
            $script:VersionProbe.Kill()
            throw 'version_probe_timed_out'
        }
        if ($script:VersionProbe.ExitCode -ne 0) { throw 'version_probe_failed' }
        $versionInfo = $script:VersionProbe.StandardOutput.ReadToEnd() | ConvertFrom-Json -ErrorAction Stop
        if ($null -eq $versionInfo -or [string]::IsNullOrWhiteSpace([string]$versionInfo.Desktop) -or
            [string]::IsNullOrWhiteSpace([string]$versionInfo.Discord)) { throw 'version_probe_invalid' }
        if ([int]$versionInfo.BotPid -ne $script:VersionProbeBotPid -and $versionInfo.Discord -ne 'unavailable') {
            $discardStale = $true
            return
        }
        $desktopVersionItem.Text = 'Codex app server file: ' + [string]$versionInfo.Desktop
        $discordVersionItem.Text = 'Discord app server file: ' + [string]$versionInfo.Discord
        Write-LauncherLog "tray_version_probe_completed desktop=$($versionInfo.Desktop) discord=$($versionInfo.Discord)"
    } catch {
        $desktopVersionItem.Text = 'Codex app server file: unavailable'
        $discordVersionItem.Text = 'Discord app server file: unavailable'
        Write-LauncherLog "tray_version_probe_failed type=$($_.Exception.GetType().FullName)"
    } finally {
        if ($script:VersionProbe.HasExited -or ([datetime]::UtcNow - $script:VersionProbeStarted).TotalSeconds -ge 20) {
            $script:VersionProbe.Dispose()
            $script:VersionProbe = $null
            $script:VersionProbeLastCompleted = if ($discardStale) { [datetime]::MinValue } else { [datetime]::UtcNow }
        }
    }
}

function Update-TrayStatus {
    try {
        if (-not [string]::IsNullOrWhiteSpace($script:ExitAllFailureDiagnostic)) {
            $failText = "전체 종료 실패 ($($script:ExitAllFailureDiagnostic))"
            $statusItem.Text = $failText
            if ($null -ne $mcpStatusItem -and (Get-Command Get-McpTrayStatus -ErrorAction SilentlyContinue)) {
                try { $mcpStatusItem.Text = (Get-McpTrayStatus -Root $ScriptDir).Text } catch { }
            }
            $notify.Text = Limit-TrayText $failText
            if ($script:LastTrayIcon -ne 'Error') {
                $notify.Icon = [Drawing.SystemIcons]::Error
                $script:LastTrayIcon = 'Error'
            }
            return
        }
        $status = Get-BotStatus
        if ($status.State -eq 'unknown') {
            # An observation error is not a stopped/restarting or healthy result.
            $script:MissingSince = $null
            $script:LastRunningStatus = $null
            Write-TrayStatusError $status.Diagnostic
        } else {

            if ($status.Running) {
                $script:MissingSince = $null
                $script:LastRunningStatus = $status
            } else {
                if ($null -eq $script:MissingSince) { $script:MissingSince = Get-Date }
                $missingSeconds = ((Get-Date) - $script:MissingSince).TotalSeconds
                if ($null -ne $script:LastRunningStatus -and $missingSeconds -lt $StoppedGraceSeconds) {
                    $status = [pscustomobject]@{
                        State = 'restarting'; Running = $false; Pid = $null
                        Text = "Codex Discord bridge restarting (last PID $($script:LastRunningStatus.Pid))"
                        Icon = 'Application'
                    }
                }
            }
        }
        $statusItem.Text = $status.Text
        $observedBotPid = if ($status.Running) { [int]$status.Pid } else { 0 }
        if ($observedBotPid -ne $script:VersionProbeBotPid) {
            $script:VersionProbeBotPid = $observedBotPid
            $script:VersionProbeLastCompleted = [datetime]::MinValue
            $discordVersionItem.Text = if ($observedBotPid -gt 0) { 'Discord app server file: checking...' } else { 'Discord app server file: not running' }
            Start-TrayVersionProbe
        }
        if ($null -ne $mcpStatusItem -and (Get-Command Get-McpTrayStatus -ErrorAction SilentlyContinue)) {
            try { $mcpStatusItem.Text = (Get-McpTrayStatus -Root $ScriptDir).Text } catch { }
        }
        $notify.Text = Limit-TrayText $status.Text
        $nextIcon = $status.Icon
        if ($script:LastTrayIcon -ne $nextIcon) {
            $notify.Icon = if ($nextIcon -eq 'Application') { [Drawing.SystemIcons]::Application } else { [Drawing.SystemIcons]::Warning }
            $script:LastTrayIcon = $nextIcon
        }
        # Recovery is real only after BOTH observation and UI publication succeed.
        if ($status.State -ne 'unknown' -and $null -ne $script:LastStatusError) {
            Write-LauncherLog 'tray_status_recovered'
            $script:LastStatusError = $null
        }
    } catch {
        $script:MissingSince = $null
        $script:LastRunningStatus = $null
        $script:LastTrayIcon = $null
        Write-TrayStatusError "ui_refresh_failed type=$($_.Exception.GetType().FullName)"
        # Even a broken UI object or logging destination cannot escape a timer tick.
        try { $statusItem.Text = 'Codex Discord bridge status unavailable' } catch { }
        try { $notify.Text = 'Codex Discord bridge status unavailable'; $notify.Icon = [Drawing.SystemIcons]::Warning } catch { }
    }
}

function Invoke-TrayExitAllAction {
    param([int]$GraceTimeoutMs = 45000)
    try {
        $exitRes = Invoke-CdrTrayExitAll -Root $ScriptDir -GraceTimeoutMs $GraceTimeoutMs
        if ($exitRes.AllStopped -and -not $exitRes.KeepTrayOpen) {
            $script:ExitAllFailureDiagnostic = $null
            try { $notify.Visible = $false } catch { }
            if ($null -ne [Windows.Forms.Application]) {
                try { [Windows.Forms.Application]::Exit() } catch { }
            }
            return $exitRes
        } else {
            $script:ExitAllFailureDiagnostic = "Bot=$($exitRes.BotStopped), MCP=$($exitRes.McpStopped)"
            Write-LauncherLog "tray_exit_all_partial_failure diagnostic=$($exitRes.Diagnostic)"
            Update-TrayStatus
            try {
                $notify.ShowBalloonTip(4000, 'Codex Discord bridge', '일부 구성요소 종료에 실패하여 트레이를 유지합니다.', [Windows.Forms.ToolTipIcon]::Error)
            } catch { }
            return $exitRes
        }
    } catch {
        $script:ExitAllFailureDiagnostic = 'exception'
        Write-LauncherLog "tray_exit_request_failed type=$($_.Exception.GetType().FullName) error=$($_.Exception.Message)"
        try { $notify.Icon = [Drawing.SystemIcons]::Error; $script:LastTrayIcon = 'Error' } catch { }
        throw
    }
}

$notify = $null; $menu = $null; $timer = $null; $mutex = $null
$mutexOwned = $false
try {
    Add-Type -AssemblyName System.Windows.Forms
    Add-Type -AssemblyName System.Drawing
    [Windows.Forms.Application]::EnableVisualStyles()
    $mutexName = Get-CdrTrayMutexName $ScriptDir
    # Short admission gate around only the primary acquire; released before any UI or process work.
    $admission = Enter-CdrTrayMutexAdmission $mutexName
    try {
        $mutex = New-Object Threading.Mutex($false, $mutexName)
        try { $mutexOwned = $mutex.WaitOne(0) }
        catch [Threading.AbandonedMutexException] { $mutexOwned = $true }
    } finally {
        try { $admission.ReleaseMutex() } finally { $admission.Dispose() }
    }
    if (-not $mutexOwned) {
        Write-LauncherLog "tray_duplicate_exit script=$PSCommandPath"
        exit 0
    }

    $notify = New-Object Windows.Forms.NotifyIcon
    $notify.Icon = [Drawing.SystemIcons]::Information
    $notify.Text = 'Codex Discord bridge starting'
    $notify.Visible = $true
    $menu = New-Object Windows.Forms.ContextMenuStrip
    $statusItem = New-Object Windows.Forms.ToolStripMenuItem
    $statusItem.Text = 'Starting...'
    $statusItem.Enabled = $false
    [void]$menu.Items.Add($statusItem)

    $mcpStatusItem = New-Object Windows.Forms.ToolStripMenuItem
    $mcpStatusItem.Text = 'Codex Remote MCP: checking...'
    $mcpStatusItem.Enabled = $false
    [void]$menu.Items.Add($mcpStatusItem)

    $desktopVersionItem = New-Object Windows.Forms.ToolStripMenuItem
    $desktopVersionItem.Text = 'Codex app server file: checking...'
    $desktopVersionItem.Enabled = $false
    [void]$menu.Items.Add($desktopVersionItem)
    $discordVersionItem = New-Object Windows.Forms.ToolStripMenuItem
    $discordVersionItem.Text = 'Discord app server file: checking...'
    $discordVersionItem.Enabled = $false
    [void]$menu.Items.Add($discordVersionItem)
    $menu.Add_Opening({ Start-TrayVersionProbe; Update-TrayVersionProbe })

    # Optional feature initialization cannot break existing restart/status controls.
    try {
        . (Join-Path $ScriptDir 'codex-discord-tray-agy.ps1')
        Initialize-CdrAgyTray -Menu $menu -Root $ScriptDir
    } catch { Write-LauncherLog "tray_agy_unavailable type=$($_.Exception.GetType().FullName)" }

    $openLogItem = New-Object Windows.Forms.ToolStripMenuItem
    $openLogItem.Text = 'Open bot log'
    $openLogItem.Add_Click({
        try {
            if (Test-Path -LiteralPath $BotLogPath) { Start-Process -FilePath 'notepad.exe' -ArgumentList @("`"$BotLogPath`"") }
        } catch { Write-LauncherLog "tray_open_log_failed type=$($_.Exception.GetType().FullName)" }
    })
    [void]$menu.Items.Add($openLogItem)
    $openFolderItem = New-Object Windows.Forms.ToolStripMenuItem
    $openFolderItem.Text = 'Open bridge folder'
    $openFolderItem.Add_Click({
        try { Start-Process -FilePath 'explorer.exe' -ArgumentList @("`"$ScriptDir`"") }
        catch { Write-LauncherLog "tray_open_folder_failed type=$($_.Exception.GetType().FullName)" }
    })
    [void]$menu.Items.Add($openFolderItem)

    $startBotItem = New-Object Windows.Forms.ToolStripMenuItem
    $startBotItem.Text = 'Start bot'
    $startBotItem.Add_Click({
        try {
            $script:ExitAllFailureDiagnostic = $null
            Request-BotStart -Root $ScriptDir
            $notify.ShowBalloonTip(3000, 'Codex Discord bridge', 'Bot start requested.', [Windows.Forms.ToolTipIcon]::Info)
            Update-TrayStatus
        } catch {
            Write-LauncherLog "tray_start_bot_failed type=$($_.Exception.GetType().FullName) error=$($_.Exception.Message)"
            try { $notify.ShowBalloonTip(3000, 'Codex Discord bridge', 'Bot start request failed. Check discord_launcher.log.', [Windows.Forms.ToolTipIcon]::Error) } catch { }
        }
    })
    [void]$menu.Items.Add($startBotItem)

    $stopBotItem = New-Object Windows.Forms.ToolStripMenuItem
    $stopBotItem.Text = 'Stop bot'
    $stopBotItem.Add_Click({
        try {
            $script:ExitAllFailureDiagnostic = $null
            $stopRes = Request-BotStop -Root $ScriptDir
            if ($stopRes.Stopped) {
                $notify.ShowBalloonTip(3000, 'Codex Discord bridge', 'Bot stopped (MCP unaffected).', [Windows.Forms.ToolTipIcon]::Info)
            } else {
                $notify.ShowBalloonTip(3000, 'Codex Discord bridge', 'Bot stop did not complete cleanly.', [Windows.Forms.ToolTipIcon]::Warning)
            }
            Update-TrayStatus
        } catch {
            Write-LauncherLog "tray_stop_bot_failed type=$($_.Exception.GetType().FullName) error=$($_.Exception.Message)"
            try { $notify.ShowBalloonTip(3000, 'Codex Discord bridge', 'Bot stop request failed. Check discord_launcher.log.', [Windows.Forms.ToolTipIcon]::Error) } catch { }
        }
    })
    [void]$menu.Items.Add($stopBotItem)

    $restartItem = New-Object Windows.Forms.ToolStripMenuItem
    $restartItem.Text = 'Restart bot'
    $restartItem.Add_Click({
        try {
            $script:ExitAllFailureDiagnostic = $null
            Request-BotRestart
            $notify.ShowBalloonTip(3000, 'Codex Discord bridge', 'Restart requested.', [Windows.Forms.ToolTipIcon]::Info)
        } catch {
            Write-LauncherLog "tray_restart_failed type=$($_.Exception.GetType().FullName) error=$($_.Exception.Message)"
            try { $notify.ShowBalloonTip(3000, 'Codex Discord bridge', 'Restart request failed. Check discord_launcher.log.', [Windows.Forms.ToolTipIcon]::Error) } catch { }
        }
    })
    [void]$menu.Items.Add($restartItem)
    $forceRestartItem = New-Object Windows.Forms.ToolStripMenuItem
    $forceRestartItem.Text = 'Force restart bot + app-server (interrupt work)'
    $forceRestartItem.Add_Click({
        try {
            $script:ExitAllFailureDiagnostic = $null
            Request-BotForceRestart
            $notify.ShowBalloonTip(3000, 'Codex Discord bridge', 'Force restart requested. Active work will be interrupted.', [Windows.Forms.ToolTipIcon]::Warning)
        } catch {
            Write-LauncherLog "tray_force_restart_failed type=$($_.Exception.GetType().FullName) error=$($_.Exception.Message)"
            try { $notify.ShowBalloonTip(3000, 'Codex Discord bridge', 'Force restart request failed. Check discord_launcher.log.', [Windows.Forms.ToolTipIcon]::Error) } catch { }
        }
    })
    [void]$menu.Items.Add($forceRestartItem)
    [void]$menu.Items.Add((New-Object Windows.Forms.ToolStripSeparator))
    $exitItem = New-Object Windows.Forms.ToolStripMenuItem
    $exitItem.Text = '전체 종료'
    $exitItem.Add_Click({
        try { Invoke-TrayExitAllAction | Out-Null } catch { }
    })
    [void]$menu.Items.Add($exitItem)
    $notify.ContextMenuStrip = $menu

    $timer = New-Object Windows.Forms.Timer
    $timer.Interval = 5000
    $timer.Add_Tick({ Update-TrayStatus; Update-TrayVersionProbe; if ($menu.Visible) { Start-TrayVersionProbe } })
    Write-LauncherLog "tray_start script=$PSCommandPath"
    Update-TrayStatus
    Start-TrayVersionProbe
    $timer.Start()
    [Windows.Forms.Application]::Run()
} catch {
    Write-LauncherLog "tray_fatal type=$($_.Exception.GetType().FullName) error=$($_.Exception.Message)"
    throw
} finally {
    try {if (Get-Command Close-CdrAgyTray -ErrorAction SilentlyContinue) {Close-CdrAgyTray}} catch { }
    # Each release is independent: partial initialization must not leak ownership.
    if ($null -ne $timer) { try { $timer.Stop() } catch { }; try { $timer.Dispose() } catch { } }
    if ($null -ne $script:VersionProbe) {
        try { if (-not $script:VersionProbe.HasExited) { $script:VersionProbe.Kill() } } catch { }
        try { $script:VersionProbe.Dispose() } catch { }
    }
    if ($null -ne $notify) { try { $notify.Visible = $false } catch { }; try { $notify.Dispose() } catch { } }
    if ($null -ne $menu) { try { $menu.Dispose() } catch { } }
    if ($null -ne $mutex) {
        if ($mutexOwned) { try { $mutex.ReleaseMutex() } catch { Write-LauncherLog 'tray_mutex_release_failed' } }
        try { $mutex.Dispose() } catch { }
    }
    Write-LauncherLog "tray_exit script=$PSCommandPath"
}
