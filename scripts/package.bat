@echo off
setlocal DisableDelayedExpansion
chcp 65001 >nul
title Remote-Ward Production Packaging Script

cd /d "%~dp0.." || exit /b 1
set "ROOT_DIR=%CD%"
set "DIST_DIR=%ROOT_DIR%\dist\remote-ward-win64"
set "ZIP_PATH=%ROOT_DIR%\dist\remote-ward-win64.zip"

echo ===================================================
echo     Remote-Ward Production Release Packaging
echo ===================================================
echo [1/5] Building workspace in release mode...
call "scripts\build-release.bat" --workspace
if errorlevel 1 (
    echo [ERROR] Release build failed!
    pause
    exit /b 1
)

echo [2/5] Preparing distribution folder: %DIST_DIR%
if exist "%DIST_DIR%" (
    rd /s /q "%DIST_DIR%" || exit /b 1
)
mkdir "%DIST_DIR%" || exit /b 1

echo [3/5] Copying binaries and runtime assets...
set "SRC_BIN_DIR=%ROOT_DIR%\target\x86_64-pc-windows-msvc\release"
set "USE_TRIPLE_DIR=1"
if not exist "%SRC_BIN_DIR%\client-app.exe" set "USE_TRIPLE_DIR=0"
if not exist "%SRC_BIN_DIR%\host-server.exe" set "USE_TRIPLE_DIR=0"
if not exist "%SRC_BIN_DIR%\remote-ward-service.exe" set "USE_TRIPLE_DIR=0"
if "%USE_TRIPLE_DIR%"=="0" (
    set "SRC_BIN_DIR=%ROOT_DIR%\target\release"
)

copy /y "%SRC_BIN_DIR%\client-app.exe" "%DIST_DIR%\" >nul || exit /b 1
copy /y "%SRC_BIN_DIR%\host-server.exe" "%DIST_DIR%\" >nul || exit /b 1
copy /y "%SRC_BIN_DIR%\remote-ward-service.exe" "%DIST_DIR%\" >nul || exit /b 1
mkdir "%DIST_DIR%\docs" || exit /b 1
copy /y "%ROOT_DIR%\docs\windows-service.md" "%DIST_DIR%\docs\" >nul || exit /b 1
copy /y "%ROOT_DIR%\launcher.bat" "%DIST_DIR%\" >nul || exit /b 1
copy /y "%ROOT_DIR%\readme.md" "%DIST_DIR%\" >nul || exit /b 1
if not exist "%DIST_DIR%\scripts" mkdir "%DIST_DIR%\scripts" || exit /b 1
copy /y "%ROOT_DIR%\LICENSE-*" "%DIST_DIR%\" >nul || exit /b 1
copy /y "%ROOT_DIR%\scripts\driver-stage.ps1" "%DIST_DIR%\scripts\" >nul || exit /b 1
copy /y "%ROOT_DIR%\scripts\service.ps1" "%DIST_DIR%\scripts\" >nul || exit /b 1
copy /y "%ROOT_DIR%\scripts\setup_vbcable.ps1" "%DIST_DIR%\scripts\" >nul || exit /b 1
copy /y "%ROOT_DIR%\scripts\setup_sudovda.ps1" "%DIST_DIR%\scripts\" >nul || exit /b 1

:: Let Windows PowerShell resolve its own modules when called from PowerShell 7.
set "PSModulePath="
powershell -NoProfile -Command ^
    "$ErrorActionPreference = 'Stop'; " ^
    "$meta = (cargo metadata --locked --format-version 1 --filter-platform x86_64-pc-windows-msvc) | ConvertFrom-Json; " ^
    "$specs = @(@{ Name = 'opusic-sys'; Files = @('LICENSE', 'opus\COPYING') }, @{ Name = 'zstd-sys'; Files = @('LICENSE', 'zstd\LICENSE') }); " ^
    "$sections = [Collections.Generic.List[string]]::new(); " ^
    "$sections.Add('Remote-Ward Third-Party Notices'); " ^
    "foreach ($spec in $specs) { " ^
    "  $pkg = $meta.packages | Where-Object { $_.name -eq $spec.Name } | Select-Object -First 1; " ^
    "  if (-not $pkg) { throw ('Missing metadata for ' + $spec.Name) } " ^
    "  $dir = Split-Path -Parent $pkg.manifest_path; " ^
    "  foreach ($rel in $spec.Files) { " ^
    "    $p = Join-Path $dir $rel; " ^
    "    if (-not (Test-Path -LiteralPath $p -PathType Leaf)) { throw ('Missing notice file: ' + $p) } " ^
    "    $sections.Add(''); " ^
    "    $sections.Add('================================================================'); " ^
    "    $sections.Add($spec.Name + ' ' + $pkg.version + ' (' + $rel + ')'); " ^
    "    $sections.Add('================================================================'); " ^
    "    $sections.Add([IO.File]::ReadAllText($p).TrimEnd()); " ^
    "  } " ^
    "} " ^
    "$outPath = Join-Path $env:DIST_DIR 'THIRD_PARTY_NOTICES.txt'; " ^
    "[IO.File]::WriteAllText($outPath, ($sections -join [Environment]::NewLine) + [Environment]::NewLine, [Text.UTF8Encoding]::new($false));"
if errorlevel 1 exit /b 1

echo [4/5] Verifying packaged binaries...
powershell -NoProfile -Command ^
    "$ErrorActionPreference = 'Stop'; " ^
    "$bins = @('client-app.exe', 'host-server.exe', 'remote-ward-service.exe'); " ^
    "$sums = [Collections.Generic.List[string]]::new(); " ^
    "foreach ($name in $bins) { " ^
    "  $path = Join-Path $env:DIST_DIR $name; " ^
    "  $mb = (Get-Item -LiteralPath $path).Length / 1MB; " ^
    "  $hash = (Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash; " ^
    "  Write-Host ('{0}: {1:N2} MB  [SHA256: {2}]' -f $name, $mb, $hash); " ^
    "  $sums.Add(('{0}  {1}' -f $hash.ToLowerInvariant(), $name)); " ^
    "} " ^
    "$sumsPath = Join-Path $env:DIST_DIR 'SHA256SUMS.txt'; " ^
    "[IO.File]::WriteAllText($sumsPath, ($sums -join [Environment]::NewLine) + [Environment]::NewLine, [Text.UTF8Encoding]::new($false));"
if errorlevel 1 exit /b 1

echo [5/5] Creating release zip archive...
powershell -NoProfile -Command ^
    "$ErrorActionPreference = 'Stop'; " ^
    "Get-ChildItem -LiteralPath $env:DIST_DIR | Compress-Archive -DestinationPath $env:ZIP_PATH -Force; " ^
    "$zipName = Split-Path -Leaf $env:ZIP_PATH; " ^
    "$zipHash = (Get-FileHash -LiteralPath $env:ZIP_PATH -Algorithm SHA256).Hash.ToLowerInvariant(); " ^
    "$distRootSums = Join-Path (Split-Path -Parent $env:ZIP_PATH) 'SHA256SUMS.txt'; " ^
    "[IO.File]::WriteAllText($distRootSums, ('{0}  {1}{2}' -f $zipHash, $zipName, [Environment]::NewLine), [Text.UTF8Encoding]::new($false)); " ^
    "Write-Host ('Created: dist\{0}  [SHA256: {1}]' -f $zipName, $zipHash.ToUpperInvariant());"
if errorlevel 1 exit /b 1

echo ===================================================
echo Release packaging completed successfully!
echo Files located in: %ROOT_DIR%\dist\
echo ===================================================
