<#
.SYNOPSIS
    Проверяет и (при -AutoInstall) устанавливает VB-Audio Virtual Cable на хост-ПК,
    чтобы микрофон клиента (ноутбука) передавался в виртуальный аудиовход (CABLE Output).
#>
param(
    [switch]$AutoInstall
)

$ErrorActionPreference = "Stop"

function Get-VbCableDevice {
    Get-PnpDevice -Class AudioEndpoint -ErrorAction SilentlyContinue | Where-Object {
        $_.FriendlyName -like "*CABLE Input*" -or $_.FriendlyName -like "*VB-Audio*"
    } | Select-Object -First 1
}

Write-Host "=== Проверка виртуального аудиокабеля (VB-Audio Virtual Cable) ===" -ForegroundColor Cyan

$existing = Get-VbCableDevice
if ($existing) {
    if ($existing.Status -eq "OK") {
        Write-Host "[OK] VB-Audio Virtual Cable найден и активен: $($existing.FriendlyName)" -ForegroundColor Green
        exit 0
    }
    Write-Host "[WARN] Устройство найдено ($($existing.FriendlyName)), но статус: $($existing.Status)" -ForegroundColor Yellow
}

if (-not $AutoInstall) {
    Write-Host "Виртуальный аудиокабель (CABLE Input / CABLE Output) не найден." -ForegroundColor Yellow
    Write-Host "Чтобы установить VB-Audio Virtual Cable автоматически, запустите от имени администратора:"
    Write-Host "  powershell -ExecutionPolicy Bypass -File scripts\setup_vbcable.ps1 -AutoInstall" -ForegroundColor White
    exit 1
}

$isAdmin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole(
    [Security.Principal.WindowsBuiltInRole]::Administrator
)
if (-not $isAdmin) {
    throw "Для установки VB-Audio Virtual Cable запустите PowerShell от имени администратора."
}

$url = "https://download.vb-audio.com/Download_CABLE/VBCABLE_Driver_Pack45.zip"
$tmpZip = Join-Path $env:TEMP "VBCABLE_Driver_Pack.zip"
$tmpDir = Join-Path $env:TEMP "vbcable-extract"

Write-Host "Скачивание VB-Audio Virtual Cable..." -ForegroundColor Cyan
Invoke-WebRequest -Uri $url -OutFile $tmpZip -UseBasicParsing

if (Test-Path $tmpDir) {
    Remove-Item $tmpDir -Recurse -Force
}
Expand-Archive -Path $tmpZip -DestinationPath $tmpDir -Force

$setupExe = Join-Path $tmpDir "VBCABLE_Setup_x64.exe"
if (-not (Test-Path $setupExe)) {
    throw "В архиве не найден VBCABLE_Setup_x64.exe"
}

Write-Host "Установка драйвера VB-Audio Virtual Cable..." -ForegroundColor Cyan
Start-Process -FilePath $setupExe -ArgumentList "-i", "-h" -Wait -NoNewWindow
Start-Sleep -Seconds 2

$verified = Get-VbCableDevice
if ($verified -and $verified.Status -eq "OK") {
    Write-Host "[OK] VB-Audio Virtual Cable успешно установлен. В Windows появится микрофон 'CABLE Output'." -ForegroundColor Green
} else {
    Write-Host "[WARN] Установка выполнена. Если устройство ещё не появилось, перезагрузите ПК." -ForegroundColor Yellow
}
