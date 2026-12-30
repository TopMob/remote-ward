# Repository builds only. The client already activates its running instance.
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$target = Join-Path $root 'target'
$triple = 'x86_64-pc-windows-msvc'
$releaseExe = Join-Path $target "$triple\release\client-app.exe"
if (Test-Path -LiteralPath $releaseExe -PathType Leaf) {
    $sessionId = [Diagnostics.Process]::GetCurrentProcess().SessionId
    if (Get-Process -Name client-app -ErrorAction SilentlyContinue |
        Where-Object { $_.SessionId -eq $sessionId -and $_.Path -eq $releaseExe }) {
        exit 10
    }
}

# Bound each profile separately. Never remove final EXEs, settings or a shared Cargo cache.
if (![IO.Directory]::Exists($target)) { return }
if ([IO.File]::GetAttributes($target) -band [IO.FileAttributes]::ReparsePoint) { return }
$cacheTag = Join-Path $target 'CACHEDIR.TAG'
if (!(Test-Path -LiteralPath $cacheTag -PathType Leaf)) { return }
if ([IO.File]::GetAttributes($cacheTag) -band [IO.FileAttributes]::ReparsePoint) { return }
if ((Get-Content -LiteralPath $cacheTag -TotalCount 1) -ne
    'Signature: 8a477f597d28d172789f06886806bc55') { return }

function Get-CacheBytes([IO.DirectoryInfo]$directory) {
    [long]$bytes = 0
    foreach ($entry in $directory.EnumerateFileSystemInfos()) {
        if ($entry.Attributes -band [IO.FileAttributes]::ReparsePoint) {
            throw "Skipping cache maintenance because of a link at $($entry.FullName)"
        }
        if ($entry -is [IO.DirectoryInfo]) {
            $bytes += Get-CacheBytes $entry
        } else {
            $bytes += $entry.Length
        }
    }
    return $bytes
}

foreach ($profile in 'debug', 'release') {
    $folders = @()
    [long]$bytes = 0
    foreach ($parent in $target, "$target\$triple") {
        foreach ($path in $target, $parent, "$parent\$profile") {
            if ([IO.Directory]::Exists($path) -and
                ([IO.File]::GetAttributes($path) -band [IO.FileAttributes]::ReparsePoint)) { return }
        }
        foreach ($name in 'build', 'deps', 'incremental', '.fingerprint') {
            $path = "$parent\$profile\$name"
            if (![IO.Directory]::Exists($path)) { continue }
            $directory = [IO.DirectoryInfo]::new($path)
            if ($directory.Attributes -band [IO.FileAttributes]::ReparsePoint) { return }
            $bytes += Get-CacheBytes $directory
            $folders += $directory.FullName
        }
    }
    if ($bytes -le 3GB) { continue }
    if (Get-Process -Name cargo,rustc -ErrorAction SilentlyContinue) { return }
    Write-Host "[Remote-Ward] Clearing $profile build cache (over 3 GiB)..."
    foreach ($folder in $folders) {
        Remove-Item -LiteralPath $folder -Recurse -Force
    }
}
