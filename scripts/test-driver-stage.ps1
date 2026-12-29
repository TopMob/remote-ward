$ErrorActionPreference = 'Stop'
. "$PSScriptRoot\driver-stage.ps1"

foreach ($case in @(
    @('Windows does not trust the pinned signature', 12),
    @('Unexpected SudoVDA certificate', 12),
    @('VB-CABLE SHA-256 mismatch', 12),
    @('Driver download failed', 13),
    @('7-Zip is required', 14),
    @('Installation failed', 16)
)) {
    if ((Get-DriverFailureCode $case[0]) -ne $case[1]) { throw 'Wrong driver error classification' }
}

foreach ($name in 'setup_sudovda.ps1', 'setup_vbcable.ps1') {
    $parseErrors = $null
    $null = [Management.Automation.Language.Parser]::ParseFile(
        (Join-Path $PSScriptRoot $name), [ref]$null, [ref]$parseErrors)
    if ($parseErrors.Count) { throw $parseErrors[0] }
}

$security = Get-DriverStageSecurity
$sid = [Security.Principal.SecurityIdentifier]
if (-not $security.AreAccessRulesProtected -or $security.GetOwner($sid).Value -ne 'S-1-5-32-544') {
    throw 'Stage must have protected permissions and be owned by Administrators'
}
$rules = $security.GetAccessRules($true, $true, $sid)
if ($rules.Count -ne 3) { throw 'Unexpected stage rule count' }
$expected = @{
    'S-1-5-18' = 'FullControl'
    'S-1-5-32-544' = 'FullControl'
    'S-1-3-4' = 'ReadPermissions'
}
foreach ($rule in $rules) {
    $id = $rule.IdentityReference.Value
    if ($rule.AccessControlType -ne 'Allow' -or $rule.FileSystemRights.ToString() -ne $expected[$id] -or
        $rule.InheritanceFlags -ne [Security.AccessControl.InheritanceFlags]'ObjectInherit,ContainerInherit') {
        throw 'Unexpected stage access rule'
    }
    $expected.Remove($id)
}

$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
$principal = [Security.Principal.WindowsPrincipal]::new($identity)
if ($principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    $oldTemp = $env:TEMP
    $oldLocation = $PWD.Path
    $stagePath = Invoke-DriverStage {
        param($stage)
        if ($PWD.Path -ne $stage -or $env:TEMP -ne (Join-Path $stage 'temp')) {
            throw 'Invalid working directory'
        }
        $stage
    }
    if ((Test-Path -LiteralPath $stagePath) -or $oldLocation -ne $PWD.Path -or $oldTemp -ne $env:TEMP) {
        throw 'Failed stage cleanup'
    }
} else {
    try {
        Invoke-DriverStage { throw 'Stage opened without elevation' }
        throw 'Missing elevation failure'
    } catch {
        if ($_.Exception.Message -notmatch 'requires an elevated') { throw }
    }
}

$temp = [IO.Path]::GetFullPath([IO.Path]::GetTempPath())
$leaf = 'RemoteWard-test-' + [guid]::NewGuid().ToString('N')
$root = (New-Item -ItemType Directory -Path (Join-Path $temp $leaf)).FullName
try {
    $security.SetOwner($identity.User)
    $security.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new(
        $identity.User, 'FullControl', 'ObjectInherit,ContainerInherit', 'None', 'Allow'))
    $stage = New-DriverStageDirectory (Join-Path $root 'stage') $security
    $source = Join-Path $root 'sample.bin'
    [IO.File]::WriteAllText($source, 'expected')
    [IO.File]::WriteAllText((Join-Path $root 'unlisted.dll'), 'not a library')
    $pins = @{ 'sample.bin' = (Get-FileHash -LiteralPath $source -Algorithm SHA256).Hash }
    Copy-PinnedDriverFiles $root $stage.FullName $pins
    [IO.File]::WriteAllText($source, 'changed')
    if (@(Get-ChildItem -LiteralPath $stage.FullName).Count -ne 1 -or
        [IO.File]::ReadAllText((Join-Path $stage.FullName 'sample.bin')) -ne 'expected') {
        throw 'Stage did not isolate the pinned file'
    }
    try {
        Copy-PinnedDriverFiles $root $stage.CreateSubdirectory('bad').FullName $pins
        throw 'Accepted mismatched content'
    } catch {
        if ($_.Exception.Message -notmatch 'Unexpected SHA-256') { throw }
    }
} finally {
    if ((Split-Path -Parent $root) -eq $temp.TrimEnd('\') -and (Split-Path -Leaf $root) -eq $leaf) {
        Remove-Item -LiteralPath $root -Recurse -Force
    }
}
Write-Host "PASS: driver staging in PowerShell $($PSVersionTable.PSVersion)"
