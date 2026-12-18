[CmdletBinding(DefaultParameterSetName = 'Audit')]
param(
    [Parameter(ParameterSetName = 'Audit')]
    [switch]$Audit,

    [Parameter(ParameterSetName = 'Apply')]
    [switch]$Apply,

    [Parameter(ParameterSetName = 'Restore')]
    [switch]$Restore,

    [switch]$Json
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$AuPolicyPath = 'HKLM:\SOFTWARE\Policies\Microsoft\Windows\WindowsUpdate\AU'
$PowerSessionPath = 'HKLM:\SYSTEM\CurrentControlSet\Control\Session Manager\Power'
$PowerControlPath = 'HKLM:\SYSTEM\CurrentControlSet\Control\Power'
$CrashControlPath = 'HKLM:\SYSTEM\CurrentControlSet\Control\CrashControl'
$WinlogonPath = 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Winlogon'
$UsbSubgroupGuid = '2a737441-1930-4402-8d77-b2bebba308a3'
$UsbSuspendGuid = '48e6b7a6-50f5-4782-a5d4-53bb8f07e226'
$UpdateOrchPath = '\Microsoft\Windows\UpdateOrchestrator\'
$UpdateOrchTasks = @(
    'Reboot_AC',
    'Reboot_Battery',
    'Schedule Maintenance Work',
    'Schedule Wake To Work',
    'Schedule Work'
)

function Test-IsAdministrator {
    $principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
    return $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
}

function Get-RegistryValueOrNull {
    param(
        [Parameter(Mandatory)][string]$Path,
        [Parameter(Mandatory)][string]$Name
    )
    if (-not (Test-Path -LiteralPath $Path)) { return $null }
    $props = Get-ItemProperty -LiteralPath $Path -ErrorAction SilentlyContinue
    if ($null -eq $props) { return $null }
    $prop = $props.PSObject.Properties[$Name]
    if ($null -eq $prop) { return $null }
    return $prop.Value
}

function Get-PowerCfgAcInt {
    param(
        [Parameter(Mandatory)][string]$Subgroup,
        [Parameter(Mandatory)][string]$Setting
    )
    $lines = & powercfg /query SCHEME_CURRENT $Subgroup $Setting 2>$null
    if ($LASTEXITCODE -ne 0 -or $null -eq $lines) { return $null }
    $hexValues = New-Object System.Collections.Generic.List[string]
    foreach ($line in $lines) {
        if ($line -match ':\s*(0x[0-9a-fA-F]+)\s*$') {
            $hexValues.Add($Matches[1])
        }
    }
    if ($hexValues.Count -ge 2) {
        # Locale-independent: powercfg always prints AC index second-to-last and DC index last.
        return [Convert]::ToInt32($hexValues[$hexValues.Count - 2], 16)
    }
    if ($hexValues.Count -eq 1) {
        return [Convert]::ToInt32($hexValues[0], 16)
    }
    return $null
}

function Get-UnattendedHostAudit {
    $os = Get-CimInstance Win32_OperatingSystem -ErrorAction SilentlyContinue
    $board = Get-CimInstance Win32_BaseBoard -ErrorAction SilentlyContinue
    $bios = Get-CimInstance Win32_BIOS -ErrorAction SilentlyContinue
    $localUser = Get-CimInstance Win32_UserAccount -Filter "LocalAccount=True AND Name='$env:USERNAME'" -ErrorAction SilentlyContinue

    $autoAdminLogon = Get-RegistryValueOrNull -Path $WinlogonPath -Name 'AutoAdminLogon'
    $passwordRequired = if ($null -ne $localUser) { [bool]$localUser.PasswordRequired } else { $null }
    $autoLogonMode = if ([string]$autoAdminLogon -eq '1') {
        'AutoAdminLogon'
    } elseif ($passwordRequired -eq $false) {
        'BlankPasswordLocalAccount'
    } else {
        'ManualPasswordRequired'
    }

    $noAutoUpdate = Get-RegistryValueOrNull -Path $AuPolicyPath -Name 'NoAutoUpdate'
    $auOptions = Get-RegistryValueOrNull -Path $AuPolicyPath -Name 'AUOptions'
    $noAutoReboot = Get-RegistryValueOrNull -Path $AuPolicyPath -Name 'NoAutoRebootWithLoggedOnUsers'

    $isAdmin = Test-IsAdministrator
    $orchStates = [ordered]@{}
    $orchFound = 0
    $orchAllDisabled = $true
    foreach ($name in $UpdateOrchTasks) {
        $task = Get-ScheduledTask -TaskPath $UpdateOrchPath -TaskName $name -ErrorAction SilentlyContinue
        if ($null -eq $task) {
            $orchStates[$name] = 'NotFound'
        } else {
            $orchFound++
            $stateStr = $task.State.ToString()
            $orchStates[$name] = $stateStr
            if ($stateStr -ne 'Disabled') { $orchAllDisabled = $false }
        }
    }
    $orchOk = if ($orchFound -eq 0 -and -not $isAdmin) { $false } else { $orchAllDisabled }
    $orchValue = if ($orchFound -eq 0 -and -not $isAdmin) {
        'RequiresAdminToInspect'
    } elseif ($orchFound -eq 0) {
        'NonePresent'
    } else {
        ($orchStates.GetEnumerator() | ForEach-Object { "$($_.Key)=$($_.Value)" }) -join ', '
    }

    $standbyAc = Get-PowerCfgAcInt -Subgroup 'SUB_SLEEP' -Setting 'STANDBYIDLE'
    $hibernateAc = Get-PowerCfgAcInt -Subgroup 'SUB_SLEEP' -Setting 'HIBERNATEIDLE'
    $monitorAc = Get-PowerCfgAcInt -Subgroup 'SUB_VIDEO' -Setting 'VIDEOIDLE'
    $diskAc = Get-PowerCfgAcInt -Subgroup 'SUB_DISK' -Setting 'DISKIDLE'
    $usbSuspendAc = Get-PowerCfgAcInt -Subgroup $UsbSubgroupGuid -Setting $UsbSuspendGuid
    $hibernateEnabled = Get-RegistryValueOrNull -Path $PowerControlPath -Name 'HibernateEnabled'
    $hibernateDefault = Get-RegistryValueOrNull -Path $PowerControlPath -Name 'HibernateEnabledDefault'
    $hibernateEff = if ($null -ne $hibernateEnabled) { [int]$hibernateEnabled } elseif ($null -ne $hibernateDefault) { [int]$hibernateDefault } else { $null }
    $hibernateDisplay = if ($null -ne $hibernateEnabled) { "enabled=$hibernateEnabled,ac=$hibernateAc" } else { "enabled=default($hibernateDefault),ac=$hibernateAc" }
    $fastStartup = Get-RegistryValueOrNull -Path $PowerSessionPath -Name 'HiberbootEnabled'
    $autoRebootBsod = Get-RegistryValueOrNull -Path $CrashControlPath -Name 'AutoReboot'

    $botTask = Get-ScheduledTask -TaskName 'Codex Discord Bot' -ErrorAction SilentlyContinue
    $tsSvc = Get-Service -Name 'Tailscale' -ErrorAction SilentlyContinue

    $checks = @(
        [ordered]@{ item = 'AutoLogon'; ok = ($autoLogonMode -ne 'ManualPasswordRequired'); value = $autoLogonMode; target = 'BlankPasswordLocalAccount or AutoAdminLogon (manual setup)' }
        [ordered]@{ item = 'WU_NoAutoUpdate'; ok = ($noAutoUpdate -eq 1); value = $noAutoUpdate; target = 1 }
        [ordered]@{ item = 'WU_AUOptions'; ok = ($auOptions -eq 2); value = $auOptions; target = 2 }
        [ordered]@{ item = 'WU_NoAutoRebootWithLoggedOnUsers'; ok = ($noAutoReboot -eq 1); value = $noAutoReboot; target = 1 }
        [ordered]@{ item = 'WU_UpdateOrchestratorDisabled'; ok = $orchOk; value = $orchValue; target = 'All Disabled' }
        [ordered]@{ item = 'Power_StandbyAcSec'; ok = ($standbyAc -eq 0); value = $standbyAc; target = 0 }
        [ordered]@{ item = 'Power_HibernateEnabled'; ok = ($hibernateEff -eq 0 -and ($null -eq $hibernateAc -or $hibernateAc -eq 0)); value = $hibernateDisplay; target = 'enabled=0,ac=0' }
        [ordered]@{ item = 'Power_MonitorAcSec'; ok = ($monitorAc -eq 0); value = $monitorAc; target = 0 }
        [ordered]@{ item = 'Power_FastStartupHiberboot'; ok = ($fastStartup -eq 0); value = $fastStartup; target = 0 }
        [ordered]@{ item = 'Power_DiskTimeoutAcSec'; ok = ($diskAc -eq 0); value = $diskAc; target = 0 }
        [ordered]@{ item = 'Power_UsbSelectiveSuspendAc'; ok = ($usbSuspendAc -eq 0); value = $usbSuspendAc; target = 0 }
        [ordered]@{ item = 'Crash_AutoRebootOnBsod'; ok = ($autoRebootBsod -eq 1); value = $autoRebootBsod; target = 1 }
        [ordered]@{ item = 'Task_CodexDiscordBot'; ok = ($null -ne $botTask -and $botTask.State.ToString() -ne 'Disabled'); value = if ($botTask) { $botTask.State.ToString() } else { 'Missing' }; target = 'Ready/Running' }
        [ordered]@{ item = 'Service_Tailscale'; ok = ($null -ne $tsSvc -and $tsSvc.Status.ToString() -eq 'Running'); value = if ($tsSvc) { "$($tsSvc.Status)/$($tsSvc.StartType)" } else { 'NotInstalled' }; target = 'Running/Automatic' }
    )

    return [ordered]@{
        host = $env:COMPUTERNAME
        is_admin = (Test-IsAdministrator)
        os = if ($os) { "$($os.Caption) ($($os.BuildNumber))" } else { '' }
        board = if ($board) { "$($board.Manufacturer) $($board.Product)".Trim() } else { '' }
        bios = if ($bios) { "$($bios.Manufacturer) $($bios.SMBIOSBIOSVersion)".Trim() } else { '' }
        bios_ac_power_note = 'BIOS setting (Restore AC Power Loss = Power On) cannot be changed from Windows on consumer boards. Use `shutdown /r /fw /t 0` to enter UEFI directly.'
        checks = $checks
    }
}

function Invoke-ApplyUnattendedSettings {
    if (-not (Test-IsAdministrator)) {
        throw 'Administrator privileges are required for -Apply. Re-run from an elevated PowerShell prompt.'
    }

    # 1. Windows Update GPO policy (block auto-update and auto-reboot while logged on)
    New-Item -Path $AuPolicyPath -Force | Out-Null
    Set-ItemProperty -Path $AuPolicyPath -Name 'NoAutoUpdate' -Type DWord -Value 1
    Set-ItemProperty -Path $AuPolicyPath -Name 'AUOptions' -Type DWord -Value 2
    Set-ItemProperty -Path $AuPolicyPath -Name 'NoAutoRebootWithLoggedOnUsers' -Type DWord -Value 1

    # 2. Disable UpdateOrchestrator forced reboot/work tasks
    foreach ($name in $UpdateOrchTasks) {
        $task = Get-ScheduledTask -TaskPath $UpdateOrchPath -TaskName $name -ErrorAction SilentlyContinue
        if ($null -ne $task -and $task.State.ToString() -ne 'Disabled') {
            Disable-ScheduledTask -TaskPath $UpdateOrchPath -TaskName $name | Out-Null
        }
    }

    # 3. Power, sleep, hibernate, fast startup, disk idle, USB selective suspend, BSOD auto-reboot
    & powercfg /hibernate off | Out-Null
    & powercfg /change standby-timeout-ac 0 | Out-Null
    & powercfg /change monitor-timeout-ac 0 | Out-Null
    & powercfg /change disk-timeout-ac 0 | Out-Null
    & powercfg /setacvalueindex SCHEME_CURRENT $UsbSubgroupGuid $UsbSuspendGuid 0 | Out-Null
    & powercfg /setactive SCHEME_CURRENT | Out-Null

    Set-ItemProperty -Path $PowerSessionPath -Name 'HiberbootEnabled' -Type DWord -Value 0
    Set-ItemProperty -Path $CrashControlPath -Name 'AutoReboot' -Type DWord -Value 1
}

function Invoke-RestoreDefaultSettings {
    if (-not (Test-IsAdministrator)) {
        throw 'Administrator privileges are required for -Restore. Re-run from an elevated PowerShell prompt.'
    }

    if (Test-Path -LiteralPath $AuPolicyPath) {
        foreach ($name in @('NoAutoUpdate', 'AUOptions', 'NoAutoRebootWithLoggedOnUsers')) {
            Remove-ItemProperty -LiteralPath $AuPolicyPath -Name $name -ErrorAction SilentlyContinue
        }
    }

    foreach ($name in $UpdateOrchTasks) {
        $task = Get-ScheduledTask -TaskPath $UpdateOrchPath -TaskName $name -ErrorAction SilentlyContinue
        if ($null -ne $task -and $task.State.ToString() -eq 'Disabled') {
            Enable-ScheduledTask -TaskPath $UpdateOrchPath -TaskName $name | Out-Null
        }
    }

    & powercfg /change disk-timeout-ac 20 | Out-Null
    & powercfg /setacvalueindex SCHEME_CURRENT $UsbSubgroupGuid $UsbSuspendGuid 1 | Out-Null
    & powercfg /setactive SCHEME_CURRENT | Out-Null
    Set-ItemProperty -Path $PowerSessionPath -Name 'HiberbootEnabled' -Type DWord -Value 1
}

if ($Apply) {
    Invoke-ApplyUnattendedSettings
} elseif ($Restore) {
    Invoke-RestoreDefaultSettings
}

$report = Get-UnattendedHostAudit
if ($Json) {
    $report | ConvertTo-Json -Depth 6
    exit 0
}

Write-Host "Host: $($report.host) | Admin: $($report.is_admin) | OS: $($report.os)"
Write-Host "Board: $($report.board) | BIOS: $($report.bios)"
Write-Host "BIOS AC Restore: $($report.bios_ac_power_note)"
Write-Host ""
foreach ($c in $report.checks) {
    $tag = if ($c.ok) { '[OK]  ' } else { '[WARN]' }
    Write-Host ("{0} {1,-34} current={2} (target: {3})" -f $tag, $c.item, $c.value, $c.target)
}
