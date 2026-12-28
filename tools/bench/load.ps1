param(
    [Parameter(Mandatory)][int[]]$ProcessIds,
    [Parameter(Mandatory)][string]$OutputPath,
    [ValidateRange(2, 3600)][int]$Seconds = 44,
    [ValidateRange(0, 3600)][int]$Delay = 10
)
$ErrorActionPreference = 'Stop'
$targets = Get-Process -Id $ProcessIds
$gpuClass = 'Win32_PerfFormattedData_GPUPerformanceCounters_GPUEngine'
$filter = ($ProcessIds | ForEach-Object { "Name LIKE 'pid[_]$($_)[_]%'" }) -join ' OR '
$gpuAvailable = $true
function Measure-BenchGpu {
    $engines = Get-CimInstance -ClassName $gpuClass -Filter $filter
    $loads = $engines | Group-Object { $_.Name -replace '^pid_\d+_', '' } | ForEach-Object {
        ($_.Group | Measure-Object -Property UtilizationPercentage -Sum).Sum
    }
    ($loads | Measure-Object -Maximum).Maximum
}
function Read-BenchCpu {
    foreach ($process in $targets) {
        $process.Refresh()
        if ($process.HasExited) { throw 'Target process exited' }
        $process.TotalProcessorTime.TotalSeconds
    }
}
$stream = [IO.File]::Open($ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($OutputPath),
    [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::Read)
$writer = [IO.StreamWriter]::new($stream)
try {
    Start-Sleep -Seconds $Delay
    $previous = (Read-BenchCpu | Measure-Object -Sum).Sum
    $clock = [Diagnostics.Stopwatch]::StartNew()
    $last = 0
    while ($clock.Elapsed.TotalSeconds -lt $Seconds) {
        Start-Sleep -Milliseconds 1000
        $gpu = $null
        if ($gpuAvailable) {
            try { $gpu = Measure-BenchGpu }
            catch { $gpuAvailable = $false; Write-Warning 'GPU counters unavailable' }
        }
        $current = (Read-BenchCpu | Measure-Object -Sum).Sum
        $time = $clock.Elapsed.TotalSeconds
        $sample = [ordered]@{
            end_ms = [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds()
            cpu_pct = [Math]::Round(100 * ($current - $previous) / ($time - $last) / [Environment]::ProcessorCount, 2)
            gpu_peak_engine_pct = $gpu
            working_set_mib = [Math]::Round(($targets | Measure-Object -Property WorkingSet64 -Sum).Sum / 1MB, 2)
        }
        $writer.WriteLine(($sample | ConvertTo-Json -Compress))
        $writer.Flush()
        $previous = $current
        $last = $time
    }
} finally {
    $writer.Dispose()
}
