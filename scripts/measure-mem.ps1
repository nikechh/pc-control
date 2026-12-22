<#
.SYNOPSIS
    Measures a program's memory use (PLAN.md, 15A) and, for long-running programs,
    its average CPU use (PLAN-audio-mirror.md, 15A).

.DESCRIPTION
    CLI programs: runs the program to completion and reports its peak working set.
    Long-running programs (GUI, audio mirror): pass -IdleSeconds; the script waits that
    long, reports current and peak working set and the average CPU use over that time
    (as % of one core), then closes the program.

.EXAMPLE
    .\scripts\measure-mem.ps1 -Exe .\target\release\pcctl.exe -ArgumentList list
.EXAMPLE
    .\scripts\measure-mem.ps1 -Exe .\target\release\pc-control.exe -IdleSeconds 10 -BudgetMB 25
.EXAMPLE
    .\scripts\measure-mem.ps1 -Exe .\target\release\pcctl.exe -ArgumentList audio,mirror,--to,MAG -IdleSeconds 30 -BudgetMB 5 -CpuBudgetPercent 1
#>
param(
    [Parameter(Mandatory)][string]$Exe,
    [string[]]$ArgumentList = @(),
    [int]$IdleSeconds = 0,
    [double]$BudgetMB = 0,
    [double]$CpuBudgetPercent = 0
)

$ErrorActionPreference = 'Stop'

Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class MemInfo {
    [StructLayout(LayoutKind.Sequential)]
    public struct Counters {
        public uint cb; public uint PageFaultCount;
        public UIntPtr PeakWorkingSetSize; public UIntPtr WorkingSetSize;
        public UIntPtr QuotaPeakPagedPoolUsage; public UIntPtr QuotaPagedPoolUsage;
        public UIntPtr QuotaPeakNonPagedPoolUsage; public UIntPtr QuotaNonPagedPoolUsage;
        public UIntPtr PagefileUsage; public UIntPtr PeakPagefileUsage;
    }
    [DllImport("psapi.dll", SetLastError = true)]
    static extern bool GetProcessMemoryInfo(IntPtr process, out Counters counters, uint size);
    public static Counters Read(IntPtr process) {
        Counters c;
        if (!GetProcessMemoryInfo(process, out c, (uint)Marshal.SizeOf(typeof(Counters))))
            throw new System.ComponentModel.Win32Exception(Marshal.GetLastWin32Error());
        return c;
    }
}
'@

$startArgs = @{ FilePath = (Resolve-Path $Exe).Path; PassThru = $true; NoNewWindow = $true }
if ($ArgumentList.Count -gt 0) { $startArgs.ArgumentList = $ArgumentList }
$process = Start-Process @startArgs
# Take the handle right away so the counters stay readable after the process exits.
$handle = $process.Handle

if ($IdleSeconds -gt 0) {
    $cpuBefore = $process.TotalProcessorTime
    $clock = [Diagnostics.Stopwatch]::StartNew()
    Start-Sleep -Seconds $IdleSeconds
    $process.Refresh()
    $cpuPercent = ($process.TotalProcessorTime - $cpuBefore).TotalSeconds / $clock.Elapsed.TotalSeconds * 100
    $counters = [MemInfo]::Read($handle)
    if ($process.HasExited) {
        Write-Warning ("{0} exited before the {1}s were up (exit code {2})" -f (Split-Path $Exe -Leaf), $IdleSeconds, $process.ExitCode)
    } else {
        $process.CloseMainWindow() | Out-Null
        if (-not $process.WaitForExit(3000)) { $process.Kill() }
    }
} else {
    $process.WaitForExit()
    $counters = [MemInfo]::Read($handle)
}

$mb = { param($v) [math]::Round($v.ToUInt64() / 1MB, 2) }
$peak = & $mb $counters.PeakWorkingSetSize
"{0}: peak working set {1} MB, peak private bytes {2} MB" -f (Split-Path $Exe -Leaf), $peak, (& $mb $counters.PeakPagefileUsage)
if ($IdleSeconds -gt 0) {
    "  after {0}s idle: working set {1} MB, private bytes {2} MB" -f $IdleSeconds, (& $mb $counters.WorkingSetSize), (& $mb $counters.PagefileUsage)
    "  average CPU over those {0}s: {1:N2}% of one core" -f $IdleSeconds, $cpuPercent
}

if ($BudgetMB -gt 0 -and $peak -gt $BudgetMB) {
    Write-Error ("over budget: {0} MB > {1} MB" -f $peak, $BudgetMB)
}
if ($CpuBudgetPercent -gt 0 -and $IdleSeconds -gt 0 -and $cpuPercent -gt $CpuBudgetPercent) {
    Write-Error ("over CPU budget: {0:N2}% > {1}% of one core" -f $cpuPercent, $CpuBudgetPercent)
}
