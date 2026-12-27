# Independent NTFS storage case. This does not repeat a v1 timing case.
[CmdletBinding()]
param([Parameter(Mandatory)][ValidateSet('PerfD','VerifyD')][string]$Action,
      [Parameter(Mandatory)][string]$Exe,[switch]$LegacyCliOwner)
$ErrorActionPreference='Stop'
$PSNativeCommandUseErrorActionPreference=$false
if ($env:LAYERFS_ROOT -cne 'S:\trial' -or $env:COMPUTERNAME -cne 'LFS1217LAB') {
    throw 'Requires the dedicated offline fixture'
}
$env:LAYERFS_CALLER='windows-1217'
$env:Path='C:\Program Files (x86)\WinFsp\bin;'+$env:Path
$homeDir="$env:LAYERFS_ROOT\LayerFS-native"
$note='C:\LFS1217\versions.txt'
$file='R:\d00\saved.bin'
if ([IO.DriveInfo]::GetDrives().Name -contains 'R:\') {throw 'drive in use'}
Add-Type -Path "$PSScriptRoot\NativeWorkload.cs"
$bytes=[NativeWorkload]::EditBytes()
function Invoke-Layer {
    $output=& $Exe @args 2>&1
    if ($LASTEXITCODE) { throw "$args failed $output" }
    ($output|ConvertFrom-Json).result
}
function Get-Receipt {
    $result=Invoke-Layer workspace checkpoint host:retained
    if ($result -cnotmatch '^checkpoint ([a-f0-9]{32})$') {throw 'checkpoint failed'}
    $Matches[1]
}
function Stop-View([string]$Name) {
    $result=Invoke-Layer workspace unmount $Name --discard
    if ($result -notmatch 'opens=0 lookups=0' -or [IO.DriveInfo]::GetDrives().Name -contains 'R:\') {
        throw 'unclean detach'
    }
}
function Get-Extents([string]$Id) {
    $path="$homeDir\checkpoint-$Id.lfc"
    $item=Get-Item -LiteralPath $path -Force
    if ($item.Attributes -band ([IO.FileAttributes]::SparseFile -bor
            [IO.FileAttributes]::ReparsePoint -bor [IO.FileAttributes]::Compressed)) {throw 'unexpected layout'}
    $lines=& fsutil.exe file queryextents $path
    if ($LASTEXITCODE) { throw 'queryextents failed' }
    $clusters=0L
    foreach ($line in $lines) {
        if (!$line.Trim()) { continue }
        if ($line -notmatch 'VCN:\s+(0x[0-9a-f]+)\s+Clusters:\s+(0x[0-9a-f]+)\s+LCN:\s+(0x[0-9a-f]+)') {
            throw "unknown extent $line"
        }
        if ([Convert]::ToInt64($Matches[1],16) -ne $clusters) { throw 'extent gap' }
        $clusters+=[Convert]::ToInt64($Matches[2],16)
    }
    if ($clusters*4096 -lt $item.Length -or $item.Length -lt $bytes.Length) {throw 'extent size'}
    "length=$($item.Length) clusters=$clusters allocated=$($clusters*4096)"
}
if ($Action -ceq 'PerfD') {
    if ([IO.File]::Exists($note)) {throw 'fixture reused'}
    $t=[Diagnostics.Stopwatch]::StartNew()
    $mount=Invoke-Layer workspace mount local/tree work --host --name retained --path R:
    try {
        if ($mount -notmatch 'pid=(\d+)$') {throw 'no owner'}
        $process=[Diagnostics.Process]::GetProcessById([int]$Matches[1])
        [NativeWorkload]::Edit('R:\',$bytes)
        $first=Get-Receipt
        $bytes[0]=255
        [IO.File]::WriteAllBytes($file,$bytes)
        $second=Get-Receipt
        $t.Stop()
        $expectedOwner=Join-Path (Split-Path -Parent $Exe) 'layerfs-daemon.exe'
        if ($LegacyCliOwner) { $expectedOwner=$Exe }
        if ($first -ceq $second -or $process.MainModule.FileName -ine $expectedOwner) { throw 'identity' }
        $ws=$process.WorkingSet64
        $peak=$process.PeakWorkingSet64
    } finally { Stop-View host:retained }
    if (!$process.WaitForExit(1500) -or $process.ExitCode) {throw 'host exit'}
    $process.Dispose()
    if (@(Get-ChildItem -LiteralPath $homeDir -Filter 'checkpoint-*.lfc' -Force).Count -ne 2) {
        throw 'export count'
    }
    [IO.File]::WriteAllLines($note,[string[]]@($first,$second))
    "RETAIN ns=$([long]($t.Elapsed.TotalMilliseconds*1000000)) ws=$ws peak=$peak"
    "FIRST $(Get-Extents $first)"
    "SECOND $(Get-Extents $second)"
} else {
    $receipts=[IO.File]::ReadAllLines($note)
    if ($receipts.Count -ne 2 -or $receipts[0] -ceq $receipts[1]) { throw 'invalid pair' }
    $null=Invoke-Layer workspace mount local/tree work --host --name original --path R:
    try {
        if ([IO.File]::Exists($file) -or [IO.File]::Exists('R:\d00\change.tmp') -or
            ![IO.File]::Exists('R:\d00\f000.bin')) {throw 'unexpected original Branch'}
    } finally { Stop-View host:original }
    foreach ($i in 0,1) {
        $name="host:state$i"
        $null=Invoke-Layer workspace recover $name --checkpoint $receipts[$i] --path R:
        try {
            if ($i -eq 1) { $bytes[0]=255 }
            if ([IO.File]::Exists('R:\d00\change.tmp') -or
                [Convert]::ToBase64String([IO.File]::ReadAllBytes($file)) -cne [Convert]::ToBase64String($bytes)) {
                throw "wrong version $i"
            }
        } finally { Stop-View $name }
    }
    'PROOF original=unchanged versions=2 bytes=1048765 clean=1'
}
