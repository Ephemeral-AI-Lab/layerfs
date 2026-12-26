#Requires -Version 7.4
# Run elevated so the NTFS control can set an audit descriptor. No system
# policy or account is changed. Both controls live under this private fixture.
param(
    [Parameter(Mandatory)][string]$Exe,
    [ValidatePattern('^[D-Z]:$')][string]$Drive='R:',
    [switch]$NetworkVolume
)
$ErrorActionPreference='Stop'
if ([IO.DriveInfo]::GetDrives().Name -contains "$Drive\") {throw 'drive already in use'}
$Exe=(Resolve-Path -LiteralPath $Exe).Path
$fixture=[IO.Directory]::CreateTempSubdirectory('layerfs-sacl-').FullName
$env:LAYERFS_ROOT=[IO.Directory]::CreateDirectory("$fixture\home").FullName
$env:LAYERFS_CALLER='verify_windows_audit'
$src=[IO.Directory]::CreateDirectory("$fixture\input").FullName
[IO.File]::WriteAllText("$src\initial",'seed')
$sid=[Security.Principal.WindowsIdentity]::GetCurrent().User.Value
$access=[Security.AccessControl.AccessControlSections]::Access
$both=$access -bor [Security.AccessControl.AccessControlSections]::Audit
$dacl="D:P(A;;FA;;;$sid)(A;;FR;;;SY)"
function Invoke-Layer {
    $reply=& $Exe @args 2>&1
    if ($LASTEXITCODE) {throw "$args failed $LASTEXITCODE $reply"}
    ($reply | ConvertFrom-Json).result
}
function Set-Descriptor([string]$Path, [string]$Suffix) {
    $sd=[Security.AccessControl.FileSecurity]::new()
    $sections=if ($Suffix) { $both } else { $access }
    $sd.SetSecurityDescriptorSddlForm($dacl+$Suffix,$sections)
    [IO.FileSystemAclExtensions]::SetAccessControl([IO.FileInfo]::new($Path),$sd)
}
function New-PrivateFile([string]$Path,[string]$Suffix) {
    $sd=[Security.AccessControl.FileSecurity]::new()
    $sections=if ($Suffix) { $both } else { $access }
    $sd.SetSecurityDescriptorSddlForm($dacl+$Suffix,$sections)
    $handle=[IO.FileSystemAclExtensions]::Create([IO.FileInfo]::new($Path),'CreateNew','FullControl','None',4096,'None',$sd)
    $handle.Dispose()
}
function Read-Dacl([string]$Path) {
    (Get-Acl -LiteralPath $Path).GetSecurityDescriptorSddlForm($access)
}
# Windows canonicalizes SID aliases, ACE order and auto-inherit flags.
# Check both explicit grants by identity and exact mask.
function Assert-NewDacl([string]$Path) {
    $security=Get-Acl -LiteralPath $Path
    $rules=$security.GetAccessRules($true,$true,[Security.Principal.SecurityIdentifier])
    $expected=@{ $sid=0x1f01ff; 'S-1-5-18'=0x120089 }
    if (!$security.AreAccessRulesProtected -or $rules.Count -ne 2) {throw 'expected a protected DACL with two grants'}
    foreach ($ace in $rules) {
        $id=$ace.IdentityReference.Value
        if (!$expected.ContainsKey($id) -or $ace.IsInherited -or $ace.AccessControlType -ne 'Allow' -or
            $ace.InheritanceFlags -ne 'None' -or $ace.PropagationFlags -ne 'None' -or
            [int]$ace.FileSystemRights -ne $expected[$id]) {throw 'unexpected DACL grant'}
        $expected.Remove($id)
    }
    if ($expected.Count) {throw 'missing DACL grant'}
}
$cases=@('S:','S:AI','S:P',"S:(AU;SA;FR;;;$sid)",'S:NO_ACCESS_CONTROL')
# An unprivileged Windows refusal must not count as an adapter refusal.
for ($i=0; $i -lt $cases.Count; $i++) {
    $file="$fixture\control-$i"
    [IO.File]::WriteAllText($file,'control')
    Set-Descriptor $file $cases[$i]
    Assert-NewDacl $file
}
$null=Invoke-Layer store create acl
$null=Invoke-Layer project init acl/probe $src
$extra=@()
if ($NetworkVolume) { $extra+='--network-volume' }
$mount=@('workspace','mount','acl/probe','work','--host','--path',$Drive,'--name','probe') + $extra
$null=Invoke-Layer @mount
$live=$true
try {
    $ok="$Drive\allowed"
    [IO.File]::WriteAllText($ok,'unchanged')
    Set-Descriptor $ok ''
    Assert-NewDacl $ok
    $updated=Read-Dacl $ok
    # The SDK-derived creator descriptor can omit an explicitly supplied
    # NULL SACL. It must not turn an unsupported create into a DACL-only file.
    $created="$Drive\creator"
    New-PrivateFile $created ''
    Assert-NewDacl $created
    $rejected="$Drive\mixed-creator"
    $refused=$false
    try { New-PrivateFile $rejected 'S:NO_ACCESS_CONTROL' }
    catch {
        if ($_.Exception.GetBaseException() -isnot [UnauthorizedAccessException]) {throw}
        $refused=$true
    }
    if (!$refused -or [IO.File]::Exists($rejected)) {throw 'mixed creator descriptor accepted'}
    $before=@()
    for ($i=0; $i -lt $cases.Count; $i++) {
        $path="$Drive\file-$i"
        [IO.File]::WriteAllText($path,'unchanged')
        $before+=Read-Dacl $path
        if ($before[$i] -ceq $updated) {throw 'DACL change must be observable'}
        $refused=$false
        try { Set-Descriptor $path $cases[$i] }
        catch {
            $cause=$_.Exception.GetBaseException()
            if ($cause -isnot [UnauthorizedAccessException] -and $cause -isnot [Security.SecurityException]) {throw}
            $refused=$true
        }
        if (!$refused -or (Read-Dacl $path) -cne $before[$i]) {throw "mixed audit request $i succeeded or changed the DACL"}
    }
    $null=Invoke-Layer workspace commit host:probe -m 'Publish DACL-only changes'
    $null=Invoke-Layer workspace unmount host:probe
    $live=$false
    $null=Invoke-Layer @mount
    $live=$true
    Assert-NewDacl $ok
    if ((Read-Dacl $ok) -cne $updated) {throw 'DACL-only update lost'}
    Assert-NewDacl $created
    if ([IO.File]::Exists($rejected)) {throw 'mixed creator leaked after remount'}
    for ($i=0; $i -lt $cases.Count; $i++) {
        $path="$Drive\file-$i"
        if ((Read-Dacl $path) -cne $before[$i] -or [IO.File]::ReadAllText($path) -cne 'unchanged') {
            throw "mixed audit request $i leaked after remount"
        }
    }
    $null=Invoke-Layer workspace unmount host:probe
    $live=$false
    "PASS WinFsp audit refusals, unchanged DACLs and DACL-only publication network=$NetworkVolume"
} finally {
    if ($live) { $null=Invoke-Layer workspace unmount host:probe --discard }
}
