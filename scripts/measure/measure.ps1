# Measures Hafif's real RAM, CPU and GPU use on Windows.
#
#   powershell -ExecutionPolicy Bypass -File scripts\measure\measure.ps1 [-Modes main,group] [-Window 20] [-Warmup 8] [-Bin path]
#
# Modes: demo modes (main, group, settings, voice-live, ...; see src\demo.rs)
# or "real" for your own account (use -Warmup 40 so connecting and syncing
# are over). Build first: cargo build --release
#
# Per mode it prints:
#   CPU   processor time used in the window / wall time (one core = 100 %);
#         "CPU (TM)" is the same divided by the number of logical
#         processors, as Task Manager shows it.
#   GPU   sum of the process's GPU engine utilisation, busiest engine type
#         (what Task Manager's GPU column shows), averaged over the window.
#   RAM   private working set (Task Manager's "Memory" column) now /
#         average / peak in the window, and private bytes.
# Uses WMI performance classes, which have the same names on every Windows
# language and need no administrator rights.

param(
    [string[]]$Modes = @("main", "group", "settings", "voice-live"),
    [int]$Window = 20,
    [int]$Warmup = 8,
    [string]$Bin = (Join-Path $PSScriptRoot "..\..\target\release\hafif.exe")
)

$ErrorActionPreference = "Stop"
if (-not (Test-Path $Bin)) {
    Write-Error "Hafif bulunamadı: $Bin (önce: cargo build --release)"
}
$cores = [Environment]::ProcessorCount

function PrivateWorkingSet([int]$id) {
    $p = Get-CimInstance Win32_PerfFormattedData_PerfProc_Process -Filter "IDProcess=$id" -ErrorAction SilentlyContinue
    if ($p) { return [double]$p.WorkingSetPrivate }
    return 0
}

function GpuPercent([int]$id) {
    # Engine instances are named like "pid_1234_luid_..._engtype_3D".
    $engines = Get-CimInstance Win32_PerfFormattedData_GPUPerformanceCounters_GPUEngine -ErrorAction SilentlyContinue |
        Where-Object { $_.Name -like "pid_$($id)_*" }
    if (-not $engines) { return 0 }
    $byType = $engines | Group-Object { ($_.Name -split "engtype_")[-1] } |
        ForEach-Object { ($_.Group | Measure-Object UtilizationPercentage -Sum).Sum }
    return ($byType | Measure-Object -Maximum).Maximum
}

"{0,-12} {1,8} {2,9} {3,7} {4,10} {5,10} {6,10} {7,12}" -f "mod", "CPU", "CPU (TM)", "GPU", "RAM MB", "ortalama", "tepe", "private MB"
foreach ($mode in ($Modes -split ',')) {
    if ($mode -eq "real" -and (Get-Process -Name hafif -ErrorAction SilentlyContinue)) {
        Write-Warning "Hafif zaten açık. Gerçek hesap ölçümü atlandı."
        continue
    }
    $previousDemo = $env:HAFIF_DEMO
    try {
        if ($mode -eq "real") {
            Remove-Item Env:HAFIF_DEMO -ErrorAction SilentlyContinue
        } else {
            $env:HAFIF_DEMO = $mode
        }
        $proc = Start-Process -FilePath $Bin -PassThru
    } finally {
        $env:HAFIF_DEMO = $previousDemo
    }
    Start-Sleep -Seconds $Warmup
    if ($proc.HasExited) {
        Write-Warning "$($mode): Hafif kapandı"
        continue
    }

    $proc.Refresh()
    $cpu0 = $proc.TotalProcessorTime.TotalSeconds
    $t0 = Get-Date
    $ram = @()
    $gpu = @()
    for ($i = 0; $i -lt $Window; $i++) {
        Start-Sleep -Seconds 1
        $ram += PrivateWorkingSet $proc.Id
        $gpu += GpuPercent $proc.Id
    }
    $proc.Refresh()
    $wall = ((Get-Date) - $t0).TotalSeconds
    $cpu = ($proc.TotalProcessorTime.TotalSeconds - $cpu0) / $wall * 100
    $mb = 1MB
    "{0,-12} {1,7:N1}% {2,8:N1}% {3,6:N1}% {4,10:N1} {5,10:N1} {6,10:N1} {7,12:N1}" -f `
        $mode, $cpu, ($cpu / $cores), ($gpu | Measure-Object -Average).Average,
        ($ram[-1] / $mb), (($ram | Measure-Object -Average).Average / $mb),
        (($ram | Measure-Object -Maximum).Maximum / $mb), ($proc.PrivateMemorySize64 / $mb)
    if (-not $proc.HasExited) {
        [void]$proc.CloseMainWindow()
        if (-not $proc.WaitForExit(5000)) {
            Write-Warning "$($mode): Hafif kapanmadı, ölçüm durduruldu."
            break
        }
    }
}
