@echo off
setlocal enabledelayedexpansion
chcp 65001 >nul
title Remote-Ward Production Packaging Script

cd /d "%~dp0\.."
set "ROOT_DIR=%CD%"
set "DIST_DIR=%ROOT_DIR%\dist\remote-ward-win64"
set "ZIP_PATH=%ROOT_DIR%\dist\remote-ward-win64.zip"

echo ===================================================
echo     Remote-Ward Production Release Packaging
echo ===================================================
echo [1/5] Building workspace in release mode...
call "scripts\build-release.bat" --workspace
if %ERRORLEVEL% neq 0 (
    echo [ERROR] Release build failed!
    pause
    exit /b 1
)

echo [2/5] Preparing distribution folder: %DIST_DIR%
if exist "%DIST_DIR%" rd /s /q "%DIST_DIR%"
mkdir "%DIST_DIR%"
if errorlevel 1 exit /b 1

echo [3/5] Copying binaries and runtime assets...
set "SRC_BIN_DIR=%ROOT_DIR%\target\x86_64-pc-windows-msvc\release"
if not exist "%SRC_BIN_DIR%\client-app.exe" (
    set "SRC_BIN_DIR=%ROOT_DIR%\target\release"
)

copy /y "%SRC_BIN_DIR%\client-app.exe" "%DIST_DIR%\" >nul
if errorlevel 1 exit /b 1
copy /y "%SRC_BIN_DIR%\host-server.exe" "%DIST_DIR%\" >nul
if errorlevel 1 exit /b 1
copy /y "%SRC_BIN_DIR%\remote-ward-service.exe" "%DIST_DIR%\" >nul || exit /b 1
mkdir "%DIST_DIR%\docs" || exit /b 1
copy /y "%ROOT_DIR%\docs\windows-service.md" "%DIST_DIR%\docs\" >nul || exit /b 1
copy /y "%ROOT_DIR%\launcher.bat" "%DIST_DIR%\" >nul
if errorlevel 1 exit /b 1
copy /y "%ROOT_DIR%\readme.md" "%DIST_DIR%\" >nul
if errorlevel 1 exit /b 1
if not exist "%DIST_DIR%\scripts" mkdir "%DIST_DIR%\scripts"
copy /y "%ROOT_DIR%\LICENSE-*" "%DIST_DIR%\" >nul || exit /b 1
copy /y "%ROOT_DIR%\scripts\driver-stage.ps1" "%DIST_DIR%\scripts\" >nul || exit /b 1
copy /y "%ROOT_DIR%\scripts\service.ps1" "%DIST_DIR%\scripts\" >nul || exit /b 1
copy /y "%ROOT_DIR%\scripts\setup_vbcable.ps1" "%DIST_DIR%\scripts\" >nul || exit /b 1
copy /y "%ROOT_DIR%\scripts\setup_sudovda.ps1" "%DIST_DIR%\scripts\" >nul
if errorlevel 1 exit /b 1

echo [4/5] Verifying packaged binaries...
:: Let Windows PowerShell resolve its own modules when called from PowerShell 7.
set "PSModulePath="
powershell -NoProfile -Command ^
    "$ErrorActionPreference = 'Stop'; " ^
    "$clientExe = Join-Path $env:DIST_DIR 'client-app.exe'; " ^
    "$hostExe = Join-Path $env:DIST_DIR 'host-server.exe'; " ^
    "$serviceExe = Join-Path $env:DIST_DIR 'remote-ward-service.exe'; " ^
    "$c = (Get-Item -LiteralPath $clientExe).Length / 1MB; " ^
    "$h = (Get-Item -LiteralPath $hostExe).Length / 1MB; " ^
    "$c_hash = (Get-FileHash -LiteralPath $clientExe -Algorithm SHA256).Hash; " ^
    "$h_hash = (Get-FileHash -LiteralPath $hostExe -Algorithm SHA256).Hash; " ^
    "$s_hash = (Get-FileHash -LiteralPath $serviceExe -Algorithm SHA256).Hash; " ^
    "Write-Host ('remote-ward-service.exe: [SHA256: {0}]' -f $s_hash); " ^
    "Write-Host ('client-app.exe:  {0:N2} MB  [SHA256: {1}]' -f $c, $c_hash); " ^
    "Write-Host ('host-server.exe: {0:N2} MB  [SHA256: {1}]' -f $h, $h_hash);"
if errorlevel 1 exit /b 1

echo [5/5] Creating release zip archive...
powershell -NoProfile -Command ^
    "$ErrorActionPreference = 'Stop'; " ^
    "Get-ChildItem -LiteralPath $env:DIST_DIR | Compress-Archive -DestinationPath $env:ZIP_PATH -Force; " ^
    "Write-Host 'Created: dist\remote-ward-win64.zip'"
if errorlevel 1 exit /b 1

echo ===================================================
echo Release packaging completed successfully!
echo Files located in: %ROOT_DIR%\dist\
echo ===================================================
