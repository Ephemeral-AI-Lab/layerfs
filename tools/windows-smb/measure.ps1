#Requires -Version 7.4
# One already-provisioned, private SMB fixture. See measurement.md for
# the two independent process limits and cold-input admission.
param(
    [Parameter(Mandatory)][ValidateSet('Perf','Verify')][string]$Phase,
    [Parameter(Mandatory)][ValidateSet('share','nt')][string]$AclMode,
    [Parameter(Mandatory)][string]$Exe,
    [Parameter(Mandatory)][string]$Observer,
    [switch]$Build,
    [switch]$Rewrite
)
$ErrorActionPreference='Stop'
$PSNativeCommandUseErrorActionPreference=$false
if ($Build -and $Rewrite) {throw 'choose one SMB workload'}
$env:LAYERFS_CALLER='windows-smb-measure'
if (!$env:LAYERFS_ROOT -or [IO.DriveInfo]::GetDrives().Name -contains 'R:\') { throw 'check home and R:' }
$route=Get-Content -LiteralPath "$env:LAYERFS_ROOT\LayerFS-native\store-smb\smb-route"
$kind=if ($AclMode -eq 'nt') { 'smb-acl1' } else { 'smb1' }
if ($route.Count -ne 5 -or $route[0] -cne $kind -or
    $route[1] -cne 'Ubuntu' -or $route[2] -cne 'layerfs-dev' -or
    $route[4] -cnotmatch '^[0-9a-f]{32}$') { throw 'wrong fixture route' }
Add-Type -Path "$PSScriptRoot\ProbeFile.cs"
Add-Type -Path "$PSScriptRoot\..\..\engine\crates\layerfs-winfsp\tests\AppendWorkload.cs"
$tail=[AppendWorkload]::AppendBytes()
$patch=[AppendWorkload]::OverwriteBytes()
$path='R:\d07\f123.bin'
$aliasPath='R:\d07\second.bin'
if ($Rewrite) {
    $oldName=$aliasPath
    $aliasPath='R:\d07\published.bin'
    $body=[byte[]]::new(4MB+137)
    [Random]::new(1217).NextBytes($body)
    $end=3MB+59
    $start=1MB+4093
}
if ($Build) {
    $source="$PSScriptRoot\..\..\engine\crates\layerfs-winfsp\tests\msbuild"
    $path='R:\Workspace.cpp'
    $aliasPath='R:\src\Workspace.cpp'
    $finder=Join-Path ([Environment]::GetFolderPath('ProgramFilesX86')) 'Microsoft Visual Studio\Installer\vswhere.exe'
    $vs=& $finder -products '*' -latest -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
    $msbuild=Join-Path $vs 'MSBuild\Current\Bin\MSBuild.exe'
    if (!(Test-Path -LiteralPath $msbuild)) {throw 'MSBuild unavailable'}
}
function Invoke-Compiler {
    & $msbuild 'R:\Workspace.vcxproj' /t:Build /p:Configuration=Release /p:Platform=x64 '/p:WorkspaceSource=src\Workspace.cpp' /nr:false /v:quiet /nologo | Out-Host
    if ($LASTEXITCODE) { throw "MSBuild $LASTEXITCODE" }
}
function Invoke-Edits {
    if ($Rewrite) {
        $code=[ProbeFile]::Link($oldName,$path)
        if ($code) {throw "native link failed $code"}
        [IO.File]::WriteAllBytes($oldName,$body)
        $stream=[IO.File]::Open($path,'Open','Write','ReadWrite')
        try {
            $stream.Position=$start
            $stream.Write($patch,0,$patch.Length)
            $stream.SetLength($end)
        } finally { $stream.Dispose() }
        [IO.File]::Move($oldName,$aliasPath)
        return
    }
    if (!$Build) {
        [AppendWorkload]::Write('R:\',$tail,$patch)
    } else {
        [IO.File]::Copy("$source\Workspace.cpp",$path)
        [IO.File]::Copy("$source\Workspace.vcxproj",'R:\Workspace.vcxproj')
        $null=[IO.Directory]::CreateDirectory('R:\src')
    }
    $code=[ProbeFile]::Link($aliasPath,$path)
    if ($code) { throw "native link failed $code" }
    if (!$Build) { return }
    Invoke-Compiler
    foreach ($ext in 'obj','lib') {
        $folder=if ($ext -eq 'obj') {'obj'} else {'out'}
        [IO.File]::Copy("R:\$folder\Workspace.$ext","R:\first.$ext")
    }
    $text=[IO.File]::ReadAllText($path).Replace('MSBuild-first','MSBuild-second')
    [IO.File]::WriteAllText($path,$text)
    Invoke-Compiler
}
function Assert-Identity([string]$Relative) {
    $a=[ProbeFile]::Query($path)
    $b=[ProbeFile]::Query($aliasPath)
    if (!$a.Id -or $a.Id -ne $b.Id -or $a.Volume -ne $b.Volume -or
        (Get-FileHash -LiteralPath $path).Hash -cne (Get-FileHash -LiteralPath $aliasPath).Hash) {
        throw 'different file identity or bytes'
    }
    $info=Invoke-Checked workspace link-info host:trial $Relative
    if ($info -cnotmatch '^inode=\d+ links=2$') { throw "wrong count $info" }
    "LINKS identity=equal linuxLinks=2 nativeLinks=$($a.Links)"
}
function Assert-BuildProof {
    Assert-Identity 'Workspace.cpp'
    if ([IO.File]::ReadAllText($aliasPath) -cne
        [IO.File]::ReadAllText("$source\Workspace.cpp").Replace('MSBuild-first','MSBuild-second')) {
        throw 'source differs'
    }
    foreach ($ext in 'obj','lib') {
        $folder=if ($ext -eq 'obj') {'obj'} else {'out'}
        $first=[IO.File]::ReadAllBytes("R:\first.$ext")
        $second=[IO.File]::ReadAllBytes("R:\$folder\Workspace.$ext")
        if (![Text.Encoding]::ASCII.GetString($first).Contains('LayerFS-MSBuild-first') -or
            ![Text.Encoding]::ASCII.GetString($second).Contains('LayerFS-MSBuild-second') -or
            [Linq.Enumerable]::SequenceEqual[byte]($first,$second)) { throw "stale $ext" }
        "PRODUCT $ext $((Get-FileHash -LiteralPath "R:\first.$ext").Hash) $((Get-FileHash -LiteralPath "R:\$folder\Workspace.$ext").Hash)"
    }
    "PROOF mode=$AclMode stages=full,incremental"
}
function Invoke-Checked {
    $result=& $Exe @args 2>&1
    if ($LASTEXITCODE) { throw "$args failed $LASTEXITCODE $result" }
    ($result | ConvertFrom-Json).result
}
function Nano([long]$ticks) { [long]($ticks * 1e9 / [Diagnostics.Stopwatch]::Frequency) }
function Assert-Proof {
    if ([IO.Directory]::GetDirectories('R:\').Count -ne 64) { throw 'directory count' }
    $names=[Collections.Generic.HashSet[string]]::new([string[]][IO.Directory]::GetFiles('R:\d07'))
    foreach ($i in 0..255) {
        if (!$names.Remove(('R:\d07\f{0:D3}.bin' -f $i))) { throw "missing $i" }
    }
    if (!$names.Remove($aliasPath) -or $names.Count) { throw 'alias or file count' }
    foreach ($i in 0..63) {
        $expected=[Text.Encoding]::ASCII.GetBytes((('{0:D2}/000/' -f $i)*586).Substring(0,4096))
        $actual=[IO.File]::ReadAllBytes(('R:\d{0:D2}\f000.bin' -f $i))
        if (![Linq.Enumerable]::SequenceEqual[byte]($actual,$expected)) { throw "probe $i" }
    }
    if ($Rewrite) {
        if ([IO.File]::Exists($oldName)) {throw 'stale alias'}
        $expected=[byte[]]::new($end)
        [Array]::Copy($body,$expected,$end)
        [Array]::Copy($patch,0,$expected,$start,$patch.Length)
        if (![Linq.Enumerable]::SequenceEqual[byte]([IO.File]::ReadAllBytes($path),$expected)) {
            throw 'aliased writes or truncation lost'
        }
        Assert-Identity 'd07/f123.bin'
        "PROOF mode=$AclMode files=257 probes=64 rewritten=$($body.Length) truncated=$end"
        return
    }
    [AppendWorkload]::Verify('R:\',$true)
    Assert-Identity 'd07/f123.bin'
    "PROOF mode=$AclMode files=257 probes=64 length=790535"
}
$t0=[Diagnostics.Stopwatch]::GetTimestamp()
$mount=Invoke-Checked workspace mount smb/trial work --host --backend smb --name trial --path R: --ignore-case
$t1=[Diagnostics.Stopwatch]::GetTimestamp()
$process=$null
try {
    if ($mount -cnotmatch "backend=smb pid=(\d+) encrypted=yes acl=$AclMode resumed=false") {
        throw "unexpected owner $mount"
    }
    $ownerId=[int]$Matches[1]
    if ($Phase -eq 'Perf') {
        Invoke-Edits
        $t2=[Diagnostics.Stopwatch]::GetTimestamp()
        $commit=Invoke-Checked workspace commit host:trial -m 'Publish paired SMB edits'
        $t3=[Diagnostics.Stopwatch]::GetTimestamp()
        if ($commit -cnotmatch '^committed ([a-f0-9]+)$') { throw "missing Commit $commit" }
        "PUBLISH $($Matches[1])"
    } elseif ($Build) { Assert-BuildProof }
    else { Assert-Proof }
    $process=[Diagnostics.Process]::GetProcessById($ownerId)
    if ($process.MainModule.FileName -ine $Exe) {throw 'wrong binary'}
    $null=$process.Handle
    if ($Phase -eq 'Perf') {
        $process.Refresh()
        "SAMPLE mode=$AclMode total=$(Nano ($t3-$t0)) mount=$(Nano ($t1-$t0)) edit=$(Nano ($t2-$t1)) publish=$(Nano ($t3-$t2)) ws=$($process.WorkingSet64) peak=$($process.PeakWorkingSet64)"
        & wsl.exe -d Ubuntu -u layerfs-dev --exec python3 -I -B $Observer active $route[4]
        if ($LASTEXITCODE) {throw 'Linux observation failed'}
    }
} finally {
    $detach=Invoke-Checked workspace unmount host:trial
    if ($detach -cne 'unmounted host:trial backend=smb') { throw "not detached $detach" }
}
if (!$process.WaitForExit(1800) -or $process.ExitCode -or
    [IO.DriveInfo]::GetDrives().Name -contains 'R:\') { throw 'unclean owner exit' }
$process.Dispose()
"DETACHED $Phase"
