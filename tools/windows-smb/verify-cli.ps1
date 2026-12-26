#Requires -Version 7.4
param([string]$CliDirectory='', [switch]$FileAcls, [switch]$Child)
$ErrorActionPreference='Stop'
if (!$Child) {
    $start=[Diagnostics.ProcessStartInfo]::new((Get-Process -Id $PID).Path)
    $start.UseShellExecute=$false
    foreach ($arg in @('-NoProfile','-NonInteractive','-File',$PSCommandPath,'-Child','-CliDirectory',$CliDirectory)) {
        $start.ArgumentList.Add($arg)
    }
    if ($FileAcls) { $start.ArgumentList.Add('-FileAcls') }
    $process=[Diagnostics.Process]::Start($start)
    if (!$process.WaitForExit(110000)) {
        $process.Kill($true)
        throw 'SMB CLI test hung'
    }
    if ($process.ExitCode) { throw 'SMB CLI verification failed' }
    return
}
. "$PSScriptRoot\msbuild.ps1"
Add-Type -Path "$PSScriptRoot\ProbeFile.cs"
$env:Path="C:\Program Files (x86)\WinFsp\bin;$env:Path"
$env:LAYERFS_ROOT=[IO.Directory]::CreateTempSubdirectory('layerfs-smb-cli-').FullName
$env:LAYERFS_CALLER='verify_smb_cli'
$exe=(Resolve-Path "$PSScriptRoot\..\..\target\release\layerfs.exe").Path
$src=[IO.Directory]::CreateDirectory("$env:LAYERFS_ROOT\src").FullName
[IO.File]::WriteAllText("$src\seed",'abc')
Write-Host "Fixture $env:LAYERFS_ROOT"
function Invoke-Lfs {
    $o=& $exe @args 2>&1
    if ($LASTEXITCODE) { throw "$args failed $o" }
    return ($o|ConvertFrom-Json).result
}
function Assert-Refused([string]$Reason) {
    $o=& $exe @args 2>&1
    if (!$LASTEXITCODE -or "$o" -notmatch $Reason) {throw "Expected $Reason from $args, got $o"}
}
function Test-Links([string]$Name,[string[]]$Expected) {
    $stat=Invoke-Lfs workspace link-info host:sample $Name
    if ($stat -notmatch "^inode=\d+ links=$($Expected.Count)$") {throw "Wrong count $stat"}
    $lines=(Invoke-Lfs workspace links host:sample $Name) -split '\r?\n'
    $paths=$lines | Select-Object -Skip 1 | ForEach-Object {$_ | ConvertFrom-Json}
    if ($lines[0] -cne $stat -or (Compare-Object $Expected @($paths) -CaseSensitive)) {throw "Wrong aliases $lines"}
    Write-Host "$stat $paths"
}
$help=& $exe --help
if ($LASTEXITCODE -or $help -cnotcontains '  workspace symlink host:NAME RELATIVE_TARGET NEW  (WinFsp only)' -or
    !($help -cmatch '^  workspace checkpoint host:NAME  \(WinFsp only,')) {
    throw 'Windows help must identify WinFsp-only commands'
}
$route=@()
if ($FileAcls) { $route+='--file-acls' }
if ($CliDirectory) { $route+=@('--cli-dir',$CliDirectory) }
Invoke-Lfs store create smb --backend smb @route
if ((Invoke-Lfs store list) -cne 'smb') {throw 'SMB Store not listed'}
Invoke-Lfs store doctor smb
# A missing distribution can produce UTF-16LE launcher output on stdout.
# Preserve the failed attempt for inspection without publishing the route.
$absent='missing-layerfs-'+[Guid]::NewGuid().ToString('N')
$reply=& $exe store create unavailable --backend smb --distro $absent 2>&1
if ($LASTEXITCODE -ne 125 -or "$reply" -notmatch 'Wsl/Service/WSL_E_DISTRO_NOT_FOUND' -or
    "$reply" -match 'invalid utf-8|\\u0000') { throw "Lost WSL diagnostic $reply" }
$failed="$env:LAYERFS_ROOT\LayerFS-native\store-unavailable"
if (!(Test-Path -LiteralPath "$failed\smb-pending") -or (Test-Path -LiteralPath "$failed\smb-route")) {
    throw 'Unconfirmed WSL Store creation must stay pending'
}
Invoke-Lfs project init smb/first $src
Invoke-Lfs branch fork smb/first build work
$mount=@('workspace','mount','smb/first','build','--host','--name','sample','--path','R:','--ignore-case')
Assert-Refused 'requires --backend smb' @mount
Assert-Refused 'WinFsp option' @mount --backend smb --network-volume
Assert-Refused 'explicit Windows account SID' @mount --backend smb --writer S-1-1-0
Assert-Refused 'conflicting SMB roles' @mount --backend smb --writer S-1-5-21-1-2-3-4 --reader S-1-5-21-1-2-3-4
Invoke-Lfs @mount --backend smb
$up=$true
try {
    if ([IO.File]::ReadAllText('R:\SEED') -cne 'abc') {throw 'Case folded import failed'}
    $reader=[IO.File]::OpenRead('R:\seed')
    try {
        Assert-Refused 'filesystem busy' workspace unmount host:sample
        if ($reader.ReadByte() -ne 97 -or (Invoke-Lfs workspace status host:sample) -notmatch 'connected=true .*dirty=0 ') {
            throw 'Busy refusal must retain the clean drive and open file'
        }
    } finally { $reader.Dispose() }
    Assert-Refused 'owner lease unavailable' workspace recover host:sample --pending
    Assert-Refused 'relative Workspace path' workspace links host:sample ..\outside
    Assert-Refused 'workspace symlink is WinFsp only' workspace symlink host:sample seed refused-link
    Assert-Refused 'workspace checkpoint is WinFsp only' workspace checkpoint host:sample
    if ([IO.Directory]::EnumerateFileSystemEntries('R:\','refused-link').GetEnumerator().MoveNext()) {throw 'Refused link published'}
    Assert-Refused 'relative Workspace path' workspace chmod host:sample u+x C:\Windows\System32\cmd.exe
    [IO.File]::WriteAllText("R:\new.txt","ok")
    Invoke-Lfs workspace hardlink host:sample new.txt alias
    Test-Links alias @('new.txt','alias')
    $open=[IO.File]::OpenRead('R:\alias')
    try {
        Assert-Refused 'filesystem busy' workspace commit host:sample -m 'busy'
        # Normal unmount must query dirty state before the final handle check.
        Assert-Refused 'uncommitted changes' workspace unmount host:sample
        Assert-Refused 'filesystem busy' workspace unmount host:sample --discard
        if ($open.ReadByte() -ne 111) {throw 'Busy discard disconnected the alias'}
    } finally { $open.Dispose() }
    [IO.File]::Move('R:\alias','R:\renamed')
    Test-Links new.txt @('new.txt','renamed')
    [IO.File]::Delete('R:\new.txt')
    Test-Links renamed @('renamed')
    if ([IO.File]::ReadAllText('R:\renamed') -cne 'ok') {throw 'Unlink lost data'}
    Assert-Refused 'uncommitted changes' workspace unmount host:sample
    $built=Invoke-TestBuild R:
    $expected=@('Workspace.cpp','src/Workspace.cpp')
    Test-Links Workspace.cpp $expected
    $visible=(Invoke-Lfs workspace links --visible R: Workspace.cpp) -split '\r?\n'
    if ($visible[0] -notmatch '^visible=2 skipped=0$' -or (Compare-Object $expected $visible[1..2] -CaseSensitive)) {throw "Wrong visible names $visible"}
    Write-Host "SMB visible aliases $visible"
    $original=[ProbeFile]::Query('R:\Workspace.cpp')
    $alias=[ProbeFile]::Query('R:\src\Workspace.cpp')
    if (!$original.Id -or $original.Id -ne $alias.Id -or $original.Volume -ne $alias.Volume) {throw 'Alias file IDs differ'}
    $names=$null
    $code=[ProbeFile]::Names('R:\Workspace.cpp',[ref]$names)
    $count=[ProbeFile]::StandardLinks('R:\Workspace.cpp')
    Write-Host "SMB native information $([ProbeFile]::NativeInfo('R:\Workspace.cpp'))"
    $control=Join-Path $env:LAYERFS_ROOT 'control.txt'
    [IO.File]::WriteAllText($control,'control')
    if ([ProbeFile]::Link("$control.alias",$control)) {throw 'NTFS control link failed'}
    Write-Host "NTFS native information $([ProbeFile]::NativeInfo($control))"
    Write-Host "Win32 reported links=$($original.Links) standard=$count FindFirstFileNameW=$code"
    if ((Invoke-Lfs workspace status host:sample) -notmatch 'dirty=1') {throw 'Expected dirty status'}
    Invoke-Lfs workspace commit host:sample -m 'Native alias compiler input'
    Invoke-Lfs workspace unmount host:sample
    $up=$false
    Invoke-Lfs @mount --backend smb
    $up=$true
    Test-Links src/Workspace.cpp $expected
    if (Compare-Object $built (Get-Products R: second)) {throw 'Remounted products differ'}
    Invoke-Lfs workspace unmount host:sample
    $up=$false
    Write-Host 'PASS SMB CLI, hard links and MSBuild through a native alias'
} finally {
    if ($up) { & $exe workspace unmount host:sample --force --discard }
}
