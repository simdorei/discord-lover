param([string]$Case)
$ErrorActionPreference = 'Stop'
$ScriptDir = $env:TRAY_CONTRACT_ROOT
$RuntimeMode = 'rust'
. (Join-Path $ScriptDir 'codex-discord-tray-runtime.ps1')

Add-Type -TypeDefinition @'
using System;
using System.Collections.Generic;
using System.Threading;

public sealed class CdrMutexOwner : IDisposable
{
    private readonly ManualResetEvent _ready = new ManualResetEvent(false);
    private readonly ManualResetEvent _release = new ManualResetEvent(false);
    private readonly Thread _thread;
    private readonly List<string> _names = new List<string>();
    private readonly List<Mutex> _handles = new List<Mutex>();
    private readonly List<bool> _owned = new List<bool>();
    private readonly bool _abandon;
    private Exception _error;
    private bool _disposed;

    public CdrMutexOwner(bool abandon, params string[] names)
    {
        _abandon = abandon;
        foreach (string name in names) { _names.Add(name); }
        _thread = new Thread(Run);
        _thread.IsBackground = true;
        _thread.SetApartmentState(ApartmentState.STA);
        _thread.Start();
        try
        {
            WaitReady();
        }
        catch
        {
            // Signal release and join bounded; dispose only after the thread actually exited.
            try { _release.Set(); }
            catch { }
            bool exited = false;
            try { exited = _thread.Join(5000); }
            catch { }
            if (exited) { DisposeResources(); }
            throw;
        }
    }

    private void Run()
    {
        try
        {
            for (int i = 0; i < _names.Count; i++)
            {
                Mutex mutex = new Mutex(false, _names[i]);
                bool owned = false;
                try
                {
                    try { owned = mutex.WaitOne(5000); }
                    catch (AbandonedMutexException) { owned = true; }
                }
                finally { _handles.Add(mutex); _owned.Add(owned); }
                if (!owned) { throw new TimeoutException("owner_wait_timeout"); }
            }
            _ready.Set();
            if (_abandon) { return; }
            if (!_release.WaitOne(10000)) { throw new TimeoutException("owner_release_timeout"); }
            ReleaseOwned();
        }
        catch (Exception ex)
        {
            _error = ex;
            try { ReleaseOwned(); }
            catch (Exception cleanup)
            {
                _error = new Exception(ex.Message + " | cleanup: " + cleanup.Message, ex);
            }
            _ready.Set();
        }
    }

    private void ReleaseOwned()
    {
        for (int i = _handles.Count - 1; i >= 0; i--)
        {
            if (_owned[i])
            {
                _owned[i] = false;
                _handles[i].ReleaseMutex();
            }
        }
    }

    public void WaitReady()
    {
        if (!_ready.WaitOne(5000)) { throw new TimeoutException("owner_ready_timeout"); }
        if (_error != null) { throw _error; }
    }

    public void Join()
    {
        if (!_thread.Join(5000)) { throw new TimeoutException("owner_join_timeout"); }
        if (_error != null) { throw _error; }
    }

    public void Stop()
    {
        _release.Set();
        Join();
    }

    private void DisposeResources()
    {
        foreach (Mutex handle in _handles) { handle.Dispose(); }
        _handles.Clear();
        _ready.Dispose();
        _release.Dispose();
    }

    public void Dispose()
    {
        if (_disposed) { return; }
        bool exited = false;
        try
        {
            _release.Set();
            exited = _thread.Join(5000);
            if (!exited) { throw new TimeoutException("owner_dispose_join_timeout"); }
            _disposed = true;
            if (_error != null) { throw _error; }
        }
        finally
        {
            // Only dispose after the thread actually exited; never dispose objects a live thread could use.
            if (exited) { DisposeResources(); }
        }
    }

    public static bool CanAcquire(string name)
    {
        Mutex mutex = new Mutex(false, name);
        bool acquired = false;
        Exception failure = null;
        Thread probe = new Thread(delegate()
        {
            try
            {
                try
                {
                    try { acquired = mutex.WaitOne(0); }
                    catch (AbandonedMutexException) { acquired = true; }
                }
                finally
                {
                    if (acquired) { mutex.ReleaseMutex(); }
                }
            }
            catch (Exception ex) { failure = ex; }
        });
        probe.IsBackground = true;
        probe.SetApartmentState(ApartmentState.STA);
        probe.Start();
        if (!probe.Join(5000))
        {
            // Thread may still access the mutex; do not dispose it.
            throw new TimeoutException("probe_join_timeout");
        }
        try
        {
            if (failure != null) { throw failure; }
        }
        finally
        {
            mutex.Dispose();
        }
        return acquired;
    }
}
'@

$primaryName = Get-CdrTrayMutexName $ScriptDir
$gateName = $primaryName + '_Admission'
$otherRoot = Join-Path $env:TEMP ('cdr_admission_other_' + [Guid]::NewGuid().ToString('N'))
$otherName = Get-CdrTrayMutexName $otherRoot

$traySource = Get-Content -LiteralPath (Join-Path $ScriptDir 'codex-discord-tray.ps1') -Raw
$anchorStart = '$mutexName = Get-CdrTrayMutexName $ScriptDir'
$anchorEnd = 'if (-not $mutexOwned) {'
$startCount = ([regex]::Matches($traySource, [regex]::Escape($anchorStart))).Count
$endCount = ([regex]::Matches($traySource, [regex]::Escape($anchorEnd))).Count
if ($startCount -ne 1 -or $endCount -ne 1) { throw 'tray_acquire_anchors_missing' }
$start = $traySource.IndexOf($anchorStart, [StringComparison]::Ordinal)
$end = $traySource.IndexOf($anchorEnd, [StringComparison]::Ordinal)
if ($end -le $start) { throw 'tray_acquire_anchors_invalid' }
$trayAcquire = [ScriptBlock]::Create($traySource.Substring($start, $end - $start))

function New-ExtraHandle {
    param([string]$Name)
    return (New-Object Threading.Mutex($false, $Name))
}

function Assert-TrayTimeout {
    param([scriptblock]$Action)
    $failed = $false
    try { $null = & $Action }
    catch {
        $failed = $true
        if (-not ($_.Exception -is [TimeoutException])) { throw "unexpected exception type: $($_.Exception.GetType().FullName)" }
        if ($_.Exception.Message -cne 'tray_mutex_admission_timeout') { throw "unexpected message: $($_.Exception.Message)" }
    }
    if (-not $failed) { throw 'tray acquire unexpectedly succeeded' }
}

$owner = $null
$gateOwner = $null
$heldGate = $null
$heldGateOwned = $false
$primary = $null
$primaryOwned = $false
$extra = @()
try {
    switch ($Case) {
        'ownership' {
            if (Get-CdrTrayMutexBusy $primaryName) { throw 'absent primary reported busy' }
            $owner = [CdrMutexOwner]::new($false, [string[]]@($primaryName))
            if (-not (Get-CdrTrayMutexBusy $primaryName)) { throw 'other-thread owner not reported busy' }
            $owner.Stop()
            if (Get-CdrTrayMutexBusy $primaryName) { throw 'stopped owner still reported busy' }
            $heldGate = Enter-CdrTrayMutexAdmission $primaryName
            $heldGateOwned = $true
            if (Get-CdrTrayMutexBusy $otherName) { throw 'held gate blocked a different root' }
            if ([CdrMutexOwner]::CanAcquire($gateName)) { throw 'held gate probe acquired the gate' }
            $heldGate.ReleaseMutex()
            $heldGateOwned = $false
            if (-not [CdrMutexOwner]::CanAcquire($gateName)) { throw 'released gate probe stayed busy' }
            $heldGate.Dispose()
            $heldGate = $null
        }
        'fresh' {
            $owner = [CdrMutexOwner]::new($false, [string[]]@($gateName))
            $mutex = $null; $mutexOwned = $false
            Assert-TrayTimeout $trayAcquire
            $opened = $false
            $existing = $null
            try { $existing = [Threading.Mutex]::OpenExisting($primaryName); $opened = $true }
            catch [Threading.WaitHandleCannotBeOpenedException] { $opened = $false }
            if ($opened) {
                try { $existing.Dispose() } finally { throw 'primary object existed before the gate was entered' }
            }
            $owner.Stop()
            $mutex = $null; $mutexOwned = $false
            . $trayAcquire
            $primary = $mutex
            $primaryOwned = $mutexOwned
            if (-not $mutexOwned) { throw 'tray acquire did not own the primary' }
            if ([CdrMutexOwner]::CanAcquire($primaryName)) { throw 'owned primary probe acquired it' }
            $primary.ReleaseMutex()
            $primaryOwned = $false
            if (-not [CdrMutexOwner]::CanAcquire($primaryName)) { throw 'released primary probe stayed busy' }
        }
        'retained' {
            $extra = @(New-ExtraHandle $primaryName)
            $owner = [CdrMutexOwner]::new($false, [string[]]@($gateName, $primaryName))
            $mutex = $null; $mutexOwned = $false
            Assert-TrayTimeout $trayAcquire
            $owner.Stop()
            $mutex = $null; $mutexOwned = $false
            . $trayAcquire
            $primary = $mutex
            $primaryOwned = $mutexOwned
            if (-not $mutexOwned) { throw 'retained tray acquire did not own the primary' }
            if ([CdrMutexOwner]::CanAcquire($primaryName)) { throw 'retained owned primary probe acquired it' }
            $primary.ReleaseMutex()
            $primaryOwned = $false
            if (-not [CdrMutexOwner]::CanAcquire($primaryName)) { throw 'retained released primary probe stayed busy' }
        }
        'timeout' {
            $owner = [CdrMutexOwner]::new($false, [string[]]@($gateName))
            $watch = [Diagnostics.Stopwatch]::StartNew()
            Assert-TrayTimeout { Get-CdrTrayMutexBusy $primaryName }
            $watch.Stop()
            if ($watch.ElapsedMilliseconds -ge 5000) { throw "admission wait was not bounded: $($watch.ElapsedMilliseconds)ms" }
            $other = Enter-CdrTrayMutexAdmission $otherName
            try {
                if ([CdrMutexOwner]::CanAcquire($otherName + '_Admission')) { throw 'independent root gate probe acquired it' }
                if (Get-CdrTrayMutexBusy $otherName) { throw 'distinct root reported busy' }
            } finally { $other.ReleaseMutex(); $other.Dispose() }
            $owner.Stop()
            if (Get-CdrTrayMutexBusy $primaryName) { throw 'stopped gate owner still reported busy' }
        }
        'abandoned' {
            $owner = [CdrMutexOwner]::new($true, [string[]]@($primaryName))
            $owner.Join()
            if (Get-CdrTrayMutexBusy $primaryName) { throw 'abandoned primary reported busy' }
            if (-not [CdrMutexOwner]::CanAcquire($primaryName)) { throw 'abandoned primary probe stayed busy' }
            $gateOwner = [CdrMutexOwner]::new($true, [string[]]@($gateName))
            $gateOwner.Join()
            $heldGate = Enter-CdrTrayMutexAdmission $primaryName
            $heldGateOwned = $true
            if ($null -eq $heldGate) { throw 'abandoned admission returned no gate' }
            if ([CdrMutexOwner]::CanAcquire($gateName)) { throw 'live abandoned gate probe acquired it' }
            $heldGate.ReleaseMutex()
            $heldGateOwned = $false
            if (-not [CdrMutexOwner]::CanAcquire($gateName)) { throw 'released abandoned gate probe stayed busy' }
            $heldGate.Dispose()
            $heldGate = $null
        }
        default { throw "unknown fixture case:$Case" }
    }
}
finally {
    $cleanupErrors = @()
    if ($primaryOwned) {
        try { $primary.ReleaseMutex() } catch { $cleanupErrors += $_ }
    }
    if ($null -ne $primary) {
        try { $primary.Dispose() } catch { $cleanupErrors += $_ }
    }
    if ($null -ne $heldGate) {
        if ($heldGateOwned) {
            try { $heldGate.ReleaseMutex() } catch { $cleanupErrors += $_ }
        }
        try { $heldGate.Dispose() } catch { $cleanupErrors += $_ }
    }
    for ($i = 0; $i -lt $extra.Count; $i++) {
        try { $extra[$i].Dispose() } catch { $cleanupErrors += $_ }
    }
    if ($null -ne $gateOwner) {
        try { $gateOwner.Dispose() } catch { $cleanupErrors += $_ }
    }
    if ($null -ne $owner) {
        try { $owner.Dispose() } catch { $cleanupErrors += $_ }
    }
    if ($cleanupErrors.Count -gt 0) {
        throw ($cleanupErrors | ForEach-Object { $_.Exception.Message }) -join '; '
    }
}
Write-Output "PASS admission=$Case"
