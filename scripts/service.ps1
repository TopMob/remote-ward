[CmdletBinding(SupportsShouldProcess)]
param(
    [Parameter(Mandatory, Position=0)]
    [ValidateSet('Install', 'Remove', 'ShowToken')]
    [string]$Action,
    [string]$Account,
    [string]$BinaryDirectory = (Split-Path -Parent $PSScriptRoot)
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
if (-not [Environment]::Is64BitProcess) { throw 'Use 64-bit PowerShell.' }
$parent = [Environment]::GetFolderPath('ProgramFiles')
if (-not [IO.Path]::IsPathRooted($parent)) { throw 'Program Files is unavailable.' }
$root = Join-Path $parent 'Remote-Ward Service'
$name = 'RemoteWard'
$sc = Join-Path ([Environment]::SystemDirectory) 'sc.exe'
$registry = "HKLM:\SYSTEM\CurrentControlSet\Services\$name"
$binaries = @('remote-ward-service.exe', 'host-server.exe')
$image = '"' + (Join-Path $root $binaries[0]) + '"'
$access = Join-Path $root 'access.bin'
$files = $binaries + @('access.bin', 'owner.sid', 'status', 'service.log')
Add-Type -AssemblyName System.Security

function Get-RemoteWardSecurity([string]$Sid) {
    $acl = [Security.AccessControl.DirectorySecurity]::new()
    $acl.SetSecurityDescriptorSddlForm("O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FRFX;;;$Sid)")
    return $acl
}

function New-RemoteWardAccess([string]$Path) {
    $bytes = [byte[]]::new(8)
    $rng = [Security.Cryptography.RandomNumberGenerator]::Create()
    try {
        do { $rng.GetBytes($bytes) } while ([BitConverter]::ToUInt64($bytes, 0) -eq 0)
        $encrypted = [Security.Cryptography.ProtectedData]::Protect($bytes, $null, 'LocalMachine')
        [IO.File]::WriteAllBytes($Path, $encrypted)
    } finally {
        [Array]::Clear($bytes, 0, $bytes.Length)
        $rng.Dispose()
    }
}

function Assert-RemoteWardDirectory {
    $item = Get-Item -LiteralPath $root -Force
    if (-not $item.PSIsContainer -or $item.FullName -ne $root -or
        $item.Parent.FullName -ne $parent -or ($item.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
        throw 'Unexpected installation directory.'
    }
}

function Remove-RemoteWardFiles {
    Assert-RemoteWardDirectory
    foreach ($file in $files) {
        $path = Join-Path $root $file
        if (Test-Path -LiteralPath $path) {
            $item = Get-Item -LiteralPath $path -Force
            if ($item.PSIsContainer -or ($item.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
                throw 'Unexpected item in service directory.'
            }
            Remove-Item -LiteralPath $path -Force
        }
    }
    [IO.Directory]::Delete($root, $false)
}

function Unregister-RemoteWard {
    if ((Get-ItemPropertyValue -LiteralPath $registry -Name ImagePath) -ne $image) {
        throw 'RemoteWard belongs to another installation.'
    }
    $service = Get-Service -Name $name
    try {
        if ($service.Status -ne 'Stopped') {
            $service.Stop()
            $service.WaitForStatus('Stopped', [TimeSpan]::FromSeconds(25))
        }
    } finally { $service.Dispose() }
    & $sc delete $name
    if ($LASTEXITCODE -ne 0) { throw 'SCM refused to delete RemoteWard.' }
}

if ($Action -eq 'ShowToken') {
    if (-not $PSCmdlet.ShouldProcess($name, 'Display the service token locally')) { return }
    Assert-RemoteWardDirectory
    Add-Type -AssemblyName System.Windows.Forms
    $bytes = [Security.Cryptography.ProtectedData]::Unprotect([IO.File]::ReadAllBytes($access), $null, 'LocalMachine')
    try {
        if ($bytes.Length -ne 8) { throw 'Invalid service credential.' }
        [void][Windows.Forms.MessageBox]::Show([BitConverter]::ToUInt64($bytes, 0).ToString('x16'), 'Remote-Ward Service')
    } finally { [Array]::Clear($bytes, 0, $bytes.Length) }
    return
}

if ($Action -eq 'Install') {
    if (-not $Account) { throw 'Specify -Account COMPUTER\User or DOMAIN\User.' }
    $sid = [Security.Principal.NTAccount]::new($Account).Translate([Security.Principal.SecurityIdentifier]).Value
    if ($sid -notmatch '^S-1-(5-21|12-1)-[0-9-]+$' -or
        -not (Get-CimInstance -ClassName Win32_UserAccount -Filter "SID='$sid' AND SIDType=1")) {
        throw 'Specify a user account that Windows can verify.'
    }
    $security = Get-RemoteWardSecurity $sid
    if ((Test-Path -LiteralPath $root) -or (Test-Path -LiteralPath $registry)) {
        throw 'An installation already exists. Remove it explicitly before installing.'
    }
    $sources = @{}
    foreach ($file in $binaries) {
        $source = Get-Item -LiteralPath (Join-Path $BinaryDirectory $file)
        if ($source.VersionInfo.OriginalFilename -ne $file -or $source.VersionInfo.ProductName -ne 'Remote Ward') {
            throw "Unexpected binary $file"
        }
        $sources[$file] = $source.FullName
    }
    if (-not $PSCmdlet.ShouldProcess($root, "Install and start RemoteWard for $Account")) { return }
} elseif (-not $PSCmdlet.ShouldProcess($root, 'Stop and remove RemoteWard, its token and log')) { return }

$principal = [Security.Principal.WindowsPrincipal]::new([Security.Principal.WindowsIdentity]::GetCurrent())
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw 'Open an elevated PowerShell session.'
}
if ($Action -eq 'Remove') {
    Assert-RemoteWardDirectory
    Unregister-RemoteWard
    Remove-RemoteWardFiles
    return
}

. (Join-Path $PSScriptRoot 'driver-stage.ps1')
$dir = New-DriverStageDirectory -Path $root -Security $security
$registered = $false
try {
    foreach ($file in $binaries) {
        [IO.File]::Copy($sources[$file], (Join-Path $dir.FullName $file))
    }
    [IO.File]::WriteAllText((Join-Path $root 'owner.sid'), $sid, [Text.Encoding]::ASCII)
    New-RemoteWardAccess $access
    $service = New-Service -Name $name -DisplayName 'Remote-Ward Service' -BinaryPathName $image -StartupType Disabled
    $registered = $true
    $service.Dispose()
    & $sc privs $name 'SeTcbPrivilege/SeChangeNotifyPrivilege/SeAssignPrimaryTokenPrivilege/SeIncreaseQuotaPrivilege'
    if ($LASTEXITCODE -ne 0) { throw 'SCM could not restrict service privileges.' }
    Set-Service -Name $name -StartupType Automatic
    Start-Service -Name $name
} catch {
    if ($registered) { Unregister-RemoteWard }
    Remove-RemoteWardFiles
    throw
}
