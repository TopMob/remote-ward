function Get-DriverFailureCode([string]$Message) {
    if ($Message -match 'SHA-256|signature|certificate') { return 12 }
    if ($Message -match 'download failed') { return 13 }
    if ($Message -match '7-Zip is required') { return 14 }
    if ($Message -match 'requires an elevated') { return 15 }
    return 16
}

function Save-DriverArchive([string]$Uri, [string]$Path) {
    try { Invoke-WebRequest -UseBasicParsing -Uri $Uri -OutFile $Path -TimeoutSec 120 }
    catch { throw 'Driver download failed' }
}

function Get-DriverStageSecurity {
    $security = [Security.AccessControl.DirectorySecurity]::new()
    $security.SetSecurityDescriptorSddlForm('O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;RC;;;OW)')
    return $security
}

function New-DriverStageDirectory([string]$Path, [Security.AccessControl.DirectorySecurity]$Security) {
    if (Test-Path -LiteralPath $Path) { throw 'Staging directory already exists' }
    if ($PSVersionTable.PSEdition -eq 'Desktop') {
        $dir = [IO.Directory]::CreateDirectory($Path, $Security)
    } else {
        $dir = [IO.FileSystemAclExtensions]::CreateDirectory($Security, $Path)
    }
    $actual = Get-Acl -LiteralPath $dir.FullName
    $sections = [Security.AccessControl.AccessControlSections]'Owner,Access'
    if ($actual.GetSecurityDescriptorSddlForm($sections) -cne $Security.GetSecurityDescriptorSddlForm($sections)) {
        throw 'Unexpected staging directory permissions'
    }
    return $dir
}

function Invoke-DriverStage([scriptblock]$Action) {
    $principal = [Security.Principal.WindowsPrincipal]::new([Security.Principal.WindowsIdentity]::GetCurrent())
    if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
        throw 'Driver installation requires an elevated PowerShell session.'
    }
    $parent = [Environment]::GetFolderPath('ProgramFiles')
    if (-not [IO.Path]::IsPathRooted($parent)) { throw 'Program Files is unavailable' }
    $path = Join-Path $parent ('RemoteWard-Setup-' + [guid]::NewGuid().ToString('N'))
    $dir = New-DriverStageDirectory -Path $path -Security (Get-DriverStageSecurity)
    $oldTemp = $env:TEMP
    $oldTmp = $env:TMP
    try {
        $env:TEMP = $dir.CreateSubdirectory('temp').FullName
        $env:TMP = $env:TEMP
        Push-Location -LiteralPath $path
        try { & $Action $path } finally { Pop-Location }
    } finally {
        $env:TEMP = $oldTemp
        $env:TMP = $oldTmp
        if ($dir.FullName -eq $path -and $dir.Parent.FullName -eq $parent -and
            $dir.Name -match '^RemoteWard-Setup-[0-9a-f]{32}$' -and
            -not ($dir.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
            Remove-Item -LiteralPath $dir.FullName -Recurse -Force
        }
    }
}

function Copy-PinnedDriverFiles([string]$Source, [string]$Destination, [hashtable]$Pins) {
    foreach ($name in $Pins.Keys) {
        $target = Join-Path $Destination $name
        $reader = [IO.File]::OpenRead((Join-Path $Source $name))
        try {
            $writer = [IO.File]::Open($target, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write)
            try { $reader.CopyTo($writer) } finally { $writer.Dispose() }
        } finally {
            $reader.Dispose()
        }
        if ((Get-FileHash -LiteralPath $target -Algorithm SHA256).Hash -ne $Pins[$name]) {
            throw "Unexpected SHA-256 for $name"
        }
    }
}
