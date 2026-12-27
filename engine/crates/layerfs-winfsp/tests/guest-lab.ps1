# Run in the disposable guest only. No host accounts or crash triggers.
param(
    [Parameter(Mandatory)][ValidateSet('Prepare','Accounts','Dirty','Protect','Inspect','Recover','Restore','Interrupt','RestorePrior','Automatic','Rotate','RestoreAuto')][string]$Phase,
    [string]$Prior,
    [Security.SecureString]$ReaderPassword,
    [Security.SecureString]$WriterPassword,
    [ValidatePattern('^[a-zA-Z0-9-]+$')][string]$Fixture='private',
    [scriptblock]$Log = { param($line) Write-Host $line }
)
$ErrorActionPreference='Stop'
if ($env:COMPUTERNAME -cne 'LFS1217LAB' -or (Get-CimInstance Win32_DiskDrive -Filter 'Index=0').Model -notlike 'QEMU HARDDISK*') {
    throw 'Requires the isolated QEMU guest'
}
$lab='C:\LFS1217'
$media=$PSScriptRoot
$exe="$lab\tool\layerfs.exe"
$daemon="$lab\tool\layerfs-daemon.exe"
$env:LAYERFS_ROOT="$lab\$Fixture"
$env:LAYERFS_CALLER='isolation-lab'
function Report([string]$s) { & $Log $s }
function Require([bool]$ok,[string]$label) { if (!$ok) { throw $label } }
# Set only the edited access rules. Set-Acl can request an audit update.
function Set-GuestAccess([IO.FileSystemInfo]$Item,[Security.AccessControl.FileSystemSecurity]$Rules) {
    if ($PSVersionTable.PSEdition -eq 'Desktop') { $Item.SetAccessControl($Rules) }
    else { [IO.FileSystemAclExtensions]::SetAccessControl($Item,$Rules) }
}
function Layer {
    $out=& $exe @args 2>&1
    if ($LASTEXITCODE) { throw "CLI $LASTEXITCODE $out" }
    $line=($out | ConvertFrom-Json).result
    Report "LFS $line"
    return $line
}
function Events {
    Get-WinEvent -FilterHashtable @{LogName='System';Id=41,6008,1001} -MaxEvents 6 -ErrorAction SilentlyContinue | ForEach-Object {
        Report ("Event "+$_.Id+" "+$_.ProviderName+" "+$_.TimeCreated.ToUniversalTime().ToString('s')+" data="+$_.Properties[0].Value)
    }
}
if ($Phase -eq 'Accounts') {
    Require ($null -ne $ReaderPassword) 'reader credential required'
    Require ($null -ne $WriterPassword) 'writer credential required'
    & "$media\accounts.ps1"
} else {
    if ($Phase -eq 'Prepare') {
        foreach ($name in $Fixture,'src') { $null=[IO.Directory]::CreateDirectory("$lab\$name") }
    }
    & "$media\faults.ps1" -Phase $Phase -Prior $Prior
}
