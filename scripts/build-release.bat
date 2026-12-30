@echo off
setlocal DisableDelayedExpansion
cd /d "%~dp0.." || exit /b 1

:: Respect explicit Cargo/CMake settings and standalone installations first.
if defined CMAKE goto build
if defined HOST_CMAKE goto build
if defined CMAKE_x86_64-pc-windows-msvc goto build
if defined CMAKE_x86_64_pc_windows_msvc goto build
where cmake.exe >nul 2>&1 && goto build

set "vswhere=%ProgramFiles(x86)%\Microsoft Visual Studio\Installer\vswhere.exe"
if exist "%vswhere%" (
    for /f "usebackq delims=" %%I in (`"%vswhere%" -products * -latest -requires Microsoft.VisualStudio.Component.VC.CMake.Project -find Common7\IDE\CommonExtensions\Microsoft\CMake\CMake\bin\cmake.exe`) do set "CMAKE=%%I"
)
if not defined CMAKE (
    echo [Remote-Ward] CMake is required for Opus. Install C++ CMake tools for Windows in Visual Studio Installer or add CMake to PATH.
    exit /b 1
)

:build
cargo build --locked --release %*
exit /b %ERRORLEVEL%
