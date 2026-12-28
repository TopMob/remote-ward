$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$target = 'target\x86_64-pc-windows-msvc'
$session = [Diagnostics.Process]::GetCurrentProcess().SessionId
if (Get-Process -Name client-app -ErrorAction SilentlyContinue |
    Where-Object { $_.SessionId -eq $session }) {
    throw 'Exit Remote-Ward from the tray before testing.'
}

function Assert-PrepareLaunch([int]$expected) {
    powershell.exe -NoProfile -ExecutionPolicy Bypass -File "$sandbox\scripts\prepare-launch.ps1"
    if ($LASTEXITCODE -ne $expected) {
        throw "prepare-launch returned $LASTEXITCODE, expected $expected"
    }
}

Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class LauncherWindow {
    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    static extern IntPtr FindWindow(string className, string title);
    [DllImport("user32.dll")]
    static extern uint GetWindowThreadProcessId(IntPtr window, out int owner);
    [DllImport("user32.dll")]
    static extern bool IsWindowVisible(IntPtr window);

    public static bool Matches(string className, int pid, bool visible) {
        IntPtr window = FindWindow(className, null);
        int owner;
        return GetWindowThreadProcessId(window, out owner) != 0 && owner == pid
            && IsWindowVisible(window) == visible;
    }
}
'@

function Wait-LauncherWindow([Diagnostics.Process]$process, [string]$className, [bool]$visible) {
    for ($i = 0; $i -lt 100; $i++) {
        $process.Refresh()
        if ($process.HasExited) { throw "Client $($process.Id) exited unexpectedly" }
        if ([LauncherWindow]::Matches($className, $process.Id, $visible)) { return }
        Start-Sleep -Milliseconds 100
    }
    throw "Client $($process.Id) did not reach visible=$visible"
}

$temp = [IO.Path]::GetFullPath([IO.Path]::GetTempPath())
$sandbox = (New-Item -ItemType Directory -Path (Join-Path $temp ([Guid]::NewGuid().ToString()))).FullName
$previous = $env:APPDATA
$clients = @()
try {
    New-Item -ItemType Directory -Path "$sandbox\scripts", "$sandbox\$target\release" | Out-Null
    Copy-Item -LiteralPath "$PSScriptRoot\prepare-launch.ps1" -Destination "$sandbox\scripts"
    $release = "$sandbox\$target\release\client-app.exe"
    Copy-Item -LiteralPath "$root\$target\release\client-app.exe" -Destination $release
    $env:APPDATA = $sandbox
    Assert-PrepareLaunch 0

    $debug = Start-Process "$root\$target\debug\client-app.exe" -ArgumentList '--no-elevate' -WorkingDirectory $sandbox -WindowStyle Hidden -PassThru
    $clients += $debug
    Wait-LauncherWindow $debug 'RemoteWard.Launcher.Window.Debug.v1' $true
    Assert-PrepareLaunch 0

    $first = Start-Process $release -ArgumentList '--no-elevate' -WorkingDirectory $sandbox -WindowStyle Hidden -PassThru
    $clients += $first
    Wait-LauncherWindow $first 'RemoteWard.Launcher.Window.v1' $true
    if ($first.MainModule.FileVersionInfo.FileDescription -cne 'Remote Ward') {
        throw 'Missing Remote Ward process description'
    }
    Assert-PrepareLaunch 10
    if (!$first.CloseMainWindow()) { throw 'Cannot hide release in the tray' }
    Wait-LauncherWindow $first 'RemoteWard.Launcher.Window.v1' $false

    $second = Start-Process "$root\$target\release\client-app.exe" -ArgumentList '--no-elevate' -WorkingDirectory $sandbox -WindowStyle Hidden -PassThru
    $clients += $second
    if (!$second.WaitForExit(10000) -or $second.ExitCode -ne 0) { throw 'Duplicate release did not exit cleanly' }
    Wait-LauncherWindow $first 'RemoteWard.Launcher.Window.v1' $true
    Wait-LauncherWindow $debug 'RemoteWard.Launcher.Window.Debug.v1' $true
    Write-Host 'PASS: debug does not suppress release, second release activates first.'
} finally {
    $env:APPDATA = $previous
    foreach ($client in $clients) {
        if (!$client.HasExited) { $client.Kill(); $client.WaitForExit() }
    }
    if ((Split-Path -Parent $sandbox) -eq $temp.TrimEnd('\')) {
        Remove-Item -LiteralPath $sandbox -Recurse -Force
    }
}
