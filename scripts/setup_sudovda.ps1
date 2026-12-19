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

    $pins = @{
        'nefconc.exe' = '9DBA1F1A9E2B21843C4A0CA6C6FFA9E747250DD6E42C8C14325CA069AD43EA8F'
        'sudovda.cat' = '2F9189DE5604BEC9D86F51640CC540639E394D9AD0F8E689129375E95F2D22F8'
        'sudovda.cer' = '6ACCDCD519F6179D967DB4EAA20ECF25A732BA30E87F4CFFEBC768B2C13C9007'
        'SudoVDA.dll' = '47EE263CB5DE9382C6630A2D7F3DAFEC4A49419F953BEEC869CA5DD0C460FF63'
        'SudoVDA.inf' = 'AD69AC682756F0CF339B081FAC7E6E8159FDF2CA01CA69DF8945C7246C286925'
    }
    foreach ($name in $pins.Keys) {
        if ((Get-FileHash -LiteralPath (Join-Path $Dir $name) -Algorithm SHA256).Hash -ne $pins[$name]) {
            throw "Unexpected SHA-256 for $name"
        }
    }
    $thumb = '3C918FC73525AD8B1521B6DB26B71F694277CC49'
    $cer = [Security.Cryptography.X509Certificates.X509Certificate2]::new((Join-Path $Dir 'sudovda.cer'))
    if ($cer.Thumbprint -ne $thumb) { throw 'Unexpected SudoVDA certificate' }
    foreach ($name in 'nefconc.exe','sudovda.cat','SudoVDA.dll') {
        $sig = Get-AuthenticodeSignature -LiteralPath (Join-Path $Dir $name)
        $expected = if ($name -eq 'nefconc.exe') { 'FF0CCF318FD8C14775023A0B52C28FFCCA59D7F7' } else { $thumb }
        if ($sig.Status -ne 'Valid' -or $sig.SignerCertificate.Thumbprint -ne $expected) {
            throw "Windows does not trust the pinned signature for $name. No root certificates were installed."
        }
    }
    $nefconc = Join-Path $Dir 'nefconc.exe'
    & $nefconc --create-device-node --class-name Display --class-guid '4D36E968-E325-11CE-BFC1-08002BE10318' --hardware-id 'root\sudomaker\sudovda'
    if ($LASTEXITCODE) { throw 'Device creation failed' }
    & $nefconc --install-driver --inf-path (Join-Path $Dir 'SudoVDA.inf')
    if ($LASTEXITCODE) { throw 'Installation failed' }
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

if ($AutoInstall -and [string]::IsNullOrWhiteSpace($DriverDir)) {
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
    $sevenZip = Find-SevenZip
    if (-not $sevenZip) { throw '7-Zip is required for extraction. Alternatively use -DriverDir.' }
    $tmpExtract = Join-Path $env:TEMP ([guid]::NewGuid().ToString())
    New-Item -ItemType Directory -Path $tmpExtract | Out-Null
    $tmpExe = Join-Path $tmpExtract 'Apollo-0.4.6.exe'
    Invoke-WebRequest -UseBasicParsing -Uri 'https://github.com/ClassicOldSong/Apollo/releases/download/v0.4.6/Apollo-0.4.6.exe' -OutFile $tmpExe
    if ((Get-FileHash -LiteralPath $tmpExe -Algorithm SHA256).Hash -ne '42B2AEFAACB3474511517A56B96EE9F0517F30AC38B5DD2FDA9FD5B478F5021A') {
        throw 'Apollo SHA-256 mismatch'
    }
    & $sevenZip x $tmpExe 'drivers\sudovda\*' "-o$tmpExtract" -y | Out-Null
    if ($LASTEXITCODE) { throw 'Driver extraction failed' }
    Install-FromDriverDir -Dir (Join-Path $tmpExtract 'drivers\sudovda')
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
