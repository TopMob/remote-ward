param(
    [string]$DriverDir = ""
)

$ErrorActionPreference = "Stop"

function Get-SudoVdaDevice {
    Get-PnpDevice -Class Display -ErrorAction SilentlyContinue |
        Where-Object {
            $_.InstanceId -like "*SUDOVDA*" -or $_.FriendlyName -like "*Sudo*Virtual*Display*"
        }
}

Write-Host "=== Проверка драйвера виртуального монитора SudoVDA ===" -ForegroundColor Cyan

$existing = Get-SudoVdaDevice
if ($existing) {
    $existing | Select-Object FriendlyName, InstanceId, Status | Format-Table -AutoSize
    if ($existing.Status -eq "OK") {
        Write-Host "[OK] SudoVDA установлен и готов к работе." -ForegroundColor Green
        exit 0
    }
    Write-Host "[WARN] Устройство SudoVDA найдено, но статус: $($existing.Status)" -ForegroundColor Yellow
}

if ([string]::IsNullOrWhiteSpace($DriverDir)) {
    Write-Host ""
    Write-Host "Драйвер SudoVDA на этом ПК не найден." -ForegroundColor Yellow
    Write-Host "Для работы кнопки 'Выключить мониторы' установите SudoVDA на сервере:"
    Write-Host "  1. Скачайте релиз Apollo (включает подписанный SudoVDA) или соберите SudoMaker/SudoVDA:"
    Write-Host "     https://github.com/ClassicOldSong/Apollo/releases"
    Write-Host "     https://github.com/SudoMaker/SudoVDA"
    Write-Host "  2. Если у вас есть распакованная папка драйвера (install.bat / SudoVDA.inf),"
    Write-Host "     запустите от имени администратора:"
    Write-Host "     powershell -ExecutionPolicy Bypass -File scripts\setup_sudovda.ps1 -DriverDir <путь_к_папке>"
    exit 1
}

if (-not (Test-Path -LiteralPath $DriverDir)) {
    throw "Папка драйвера не найдена: $DriverDir"
}

$principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw "Для установки драйвера SudoVDA запустите PowerShell от имени администратора."
}

$installBat = Join-Path $DriverDir "install.bat"
if (Test-Path -LiteralPath $installBat) {
    Write-Host "Запуск $installBat..." -ForegroundColor Cyan
    & cmd.exe /c "`"$installBat`""
    if ($LASTEXITCODE -ne 0) {
        throw "install.bat завершился с кодом $LASTEXITCODE"
    }
} else {
    $infPath = Join-Path $DriverDir "SudoVDA.inf"
    if (-not (Test-Path -LiteralPath $infPath)) {
        throw "В папке '$DriverDir' не найдены ни install.bat, ни SudoVDA.inf"
    }
    $cerPath = Join-Path $DriverDir "sudovda.cer"
    if (Test-Path -LiteralPath $cerPath) {
        & certutil.exe -addstore -f root $cerPath
        & certutil.exe -addstore -f TrustedPublisher $cerPath
    }
    $nefconc = Join-Path $DriverDir "nefconc.exe"
    if (Test-Path -LiteralPath $nefconc) {
        & $nefconc --remove-device-node --hardware-id "root\sudomaker\sudovda" --class-guid "4D36E968-E325-11CE-BFC1-08002BE10318" | Out-Null
        & $nefconc --create-device-node --class-name Display --class-guid "4D36E968-E325-11CE-BFC1-08002BE10318" --hardware-id "root\sudomaker\sudovda"
        & $nefconc --install-driver --inf-path $infPath
    } else {
        & pnputil.exe /add-driver $infPath /install
    }
}

$verified = Get-SudoVdaDevice
if ($verified -and $verified.Status -eq "OK") {
    Write-Host "[OK] SudoVDA успешно установлен и активен." -ForegroundColor Green
    exit 0
}

Write-Host "[WARN] Установка выполнена, но устройство SudoVDA пока не в статусе OK. Проверьте Диспетчер устройств." -ForegroundColor Yellow
exit 1
