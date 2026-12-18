@echo off
setlocal enabledelayedexpansion
chcp 65001 >nul
title Remote-Ward Client

cd /d "%~dp0"

echo ===================================================
echo           Remote-Ward Launcher
echo ===================================================

set "BIN_PATH="

if exist "client-app.exe" (
    set "BIN_PATH=client-app.exe"
) else (
    if exist "Cargo.toml" (
        where cargo >nul 2>&1
        if !ERRORLEVEL! equ 0 (
            powershell -NoProfile -File "scripts\prepare-launch.ps1"
            if !ERRORLEVEL! equ 10 (
                echo [Remote-Ward] Opening running client...
            ) else (
                echo [Remote-Ward] Checking/building release binary...
                cargo build --release -p client-app
                if !ERRORLEVEL! neq 0 (
                    echo [Remote-Ward] ERROR: Build failed.
                    pause
                    exit /b 1
                )
            )
        )
    )
    if exist "target\x86_64-pc-windows-msvc\release\client-app.exe" (
        set "BIN_PATH=target\x86_64-pc-windows-msvc\release\client-app.exe"
    ) else if exist "target\release\client-app.exe" (
        set "BIN_PATH=target\release\client-app.exe"
    )
)

if not defined BIN_PATH (
    echo [Remote-Ward] ERROR: Neither prebuilt binary nor Rust/Cargo toolchain was found!
    echo Please install Rust from https://rustup.rs/ or download prebuilt release binaries.
    pause
    exit /b 1
)

echo [Remote-Ward] Starting Remote-Ward Client as Administrator (%BIN_PATH%)...
if "%~1"=="" (
    powershell -NoProfile -Command "try { Start-Process -FilePath '%~dp0%BIN_PATH%' -WorkingDirectory '%~dp0' -Verb RunAs -ErrorAction Stop; exit 0 } catch { exit 1 }"
) else (
    powershell -NoProfile -Command "try { Start-Process -FilePath '%~dp0%BIN_PATH%' -ArgumentList '%*' -WorkingDirectory '%~dp0' -Verb RunAs -ErrorAction Stop; exit 0 } catch { exit 1 }"
)
set "APP_EXIT_CODE=%ERRORLEVEL%"

if %APP_EXIT_CODE% neq 0 (
    echo [Remote-Ward] Launch failed with error code: %APP_EXIT_CODE%
    pause
)
exit /b %APP_EXIT_CODE%
