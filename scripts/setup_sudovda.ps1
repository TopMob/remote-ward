param(
    [string]$DriverDir = "",
    [switch]$AutoInstall
)

$ErrorActionPreference = "Stop"

function Get-SudoVdaDevice {
    Get-PnpDevice -Class Display -ErrorAction SilentlyContinue |
        Where-Object {
            $_.InstanceId -like "*SUDOVDA*" -or $_.FriendlyName -like "*Sudo*Virtual*Display*"
        }
}

function Test-IsAdmin {
    $principal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
    return $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
}

function Find-SevenZip {
    $cmd = Get-Command 7z -ErrorAction SilentlyContinue
    if ($cmd) { return $cmd.Source }
    foreach ($candidate in @(
        "$env:ProgramFiles\7-Zip\7z.exe",
        "${env:ProgramFiles(x86)}\7-Zip\7z.exe"
    )) {
        if ($candidate -and (Test-Path -LiteralPath $candidate)) {
            return $candidate
        }
    }
    return $null
}

function Install-FromDriverDir([string]$Dir) {
    if (-not (Test-IsAdmin)) {
        throw "Для установки драйвера SudoVDA запустите PowerShell от имени администратора."
    }

    $installBat = Join-Path $Dir "install.bat"
    if (Test-Path -LiteralPath $installBat) {
        Write-Host "Запуск $installBat..." -ForegroundColor Cyan
        & cmd.exe /c "`"$installBat`""
        if ($LASTEXITCODE -ne 0) {
            throw "install.bat завершился с кодом $LASTEXITCODE"
        }
        return
    }

    $infPath = Join-Path $Dir "SudoVDA.inf"
    if (-not (Test-Path -LiteralPath $infPath)) {
        throw "В папке '$Dir' не найдены ни install.bat, ни SudoVDA.inf"
    }

    $cerPath = Join-Path $Dir "sudovda.cer"
    if (Test-Path -LiteralPath $cerPath) {
        & certutil.exe -addstore -f root $cerPath
        & certutil.exe -addstore -f TrustedPublisher $cerPath
    }

    $nefconc = Join-Path $Dir "nefconc.exe"
    if (Test-Path -LiteralPath $nefconc) {
        & $nefconc --remove-device-node --hardware-id "root\sudomaker\sudovda" --class-guid "4D36E968-E325-11CE-BFC1-08002BE10318" | Out-Null
        & $nefconc --create-device-node --class-name Display --class-guid "4D36E968-E325-11CE-BFC1-08002BE10318" --hardware-id "root\sudomaker\sudovda"
        & $nefconc --install-driver --inf-path $infPath
    } else {
        & pnputil.exe /add-driver $infPath /install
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
    foreach ($candidate in @(
        "$env:ProgramFiles\Apollo\drivers\sudovda",
        "${env:ProgramFiles(x86)}\Apollo\drivers\sudovda"
    )) {
        if ($candidate -and (Test-Path -LiteralPath $candidate)) {
            $DriverDir = $candidate
            break
        }
    }
}

if (-not [string]::IsNullOrWhiteSpace($DriverDir)) {
    if (-not (Test-Path -LiteralPath $DriverDir)) {
        throw "Папка драйвера не найдена: $DriverDir"
    }
    Install-FromDriverDir -Dir $DriverDir
} elseif ($AutoInstall) {
    if (-not (Test-IsAdmin)) {
        throw "Для автоустановки SudoVDA запустите PowerShell от имени администратора."
    }

    Write-Host "Скачивание релиза Apollo (SudoVDA)..." -ForegroundColor Cyan
    $release = Invoke-RestMethod -Uri "https://api.github.com/repos/ClassicOldSong/Apollo/releases/latest"
    $asset = $release.assets | Where-Object { $_.name -like "Apollo-*.exe" } | Select-Object -First 1
    if (-not $asset) {
        throw "Не найден установщик Apollo-*.exe в последнем релизе."
    }

    $tmpExe = Join-Path $env:TEMP $asset.name
    Invoke-WebRequest -Uri $asset.browser_download_url -OutFile $tmpExe

    $sevenZip = Find-SevenZip
    if ($sevenZip) {
        Write-Host "Извлечение только драйвера SudoVDA через 7-Zip..." -ForegroundColor Cyan
        $tmpExtract = Join-Path $env:TEMP "sudovda-extract"
        if (Test-Path -LiteralPath $tmpExtract) {
            Remove-Item -LiteralPath $tmpExtract -Recurse -Force
        }
        & $sevenZip x $tmpExe "drivers\sudovda\*" "-o$tmpExtract" -y | Out-Null
        $extractedDir = Join-Path $tmpExtract "drivers\sudovda"
        if (-not (Test-Path -LiteralPath $extractedDir)) {
            throw "Не удалось извлечь drivers\sudovda из $tmpExe"
        }
        Install-FromDriverDir -Dir $extractedDir
    } else {
        Write-Host "Тихая установка Apollo (включает драйвер SudoVDA)..." -ForegroundColor Cyan
        $proc = Start-Process -FilePath $tmpExe -ArgumentList "/S" -Wait -PassThru
        if ($proc.ExitCode -ne 0) {
            throw "Установщик $($asset.name) завершился с кодом $($proc.ExitCode)"
        }
        # Останавливаем фоновый сервис и процесс Apollo, чтобы не конфликтовали с Remote-Ward
        $svc = Get-Service -Name "ApolloService" -ErrorAction SilentlyContinue
        if ($svc) {
            if ($svc.Status -eq "Running") {
                Stop-Service -Name "ApolloService" -Force -ErrorAction SilentlyContinue
            }
            Set-Service -Name "ApolloService" -StartupType Disabled -ErrorAction SilentlyContinue
            Write-Host "Сервис ApolloService остановлен и переведён в Disabled (оставлен только драйвер SudoVDA)." -ForegroundColor Gray
        }
        Get-Process -Name "sunshine" -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
    }
} else {
    Write-Host ""
    Write-Host "Драйвер SudoVDA на этом ПК не найден." -ForegroundColor Yellow
    Write-Host "Чтобы установить SudoVDA автоматически, запустите от имени администратора:"
    Write-Host "  powershell -ExecutionPolicy Bypass -File scripts\setup_sudovda.ps1 -AutoInstall" -ForegroundColor White
    Write-Host ""
    Write-Host "Или с уже распакованной папкой драйвера:"
    Write-Host "  powershell -ExecutionPolicy Bypass -File scripts\setup_sudovda.ps1 -DriverDir <путь_к_папке>"
    exit 1
}

$verified = Get-SudoVdaDevice
if ($verified -and $verified.Status -eq "OK") {
    Write-Host "[OK] SudoVDA успешно установлен и активен." -ForegroundColor Green
    exit 0
}

Write-Host "[WARN] Установка выполнена, но устройство SudoVDA пока не в статусе OK. Проверьте Диспетчер устройств." -ForegroundColor Yellow
exit 1
