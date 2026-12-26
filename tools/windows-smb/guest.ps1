param([string]$Invite,[string]$Role,[string]$Root,[string]$Exe,[string]$ExpectedSid,[switch]$Remounted,
    [ValidatePattern('^[0-9a-f]{32}$')][string]$CheckpointId)
$ErrorActionPreference='Stop'
$env:LAYERFS_CALLER='windows_guest_test'
$env:LAYERFS_ROOT=$Root
$who=[Security.Principal.WindowsIdentity]::GetCurrent()
$principal=[Security.Principal.WindowsPrincipal]::new($who)
if ($who.User.Value -ne $ExpectedSid -or $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw 'Unexpected account'
}
function Assert-Refused([scriptblock]$Action,[string]$Label) {
    $denied=$false
    try { & $Action } catch {
        $code=$_.Exception.GetBaseException().HResult -band 65535
        if ($code -notin 5,65) {throw}
        $denied=$true
    }
    if (!$denied) {throw "Access unexpectedly granted for $Label"}
}
function Invoke-Guest {
    $o=& $Exe @args 2>&1
    if ($LASTEXITCODE) {throw "$args failed $o"}
    return ($o | ConvertFrom-Json).result
}
if ($CheckpointId) {
    $file="$Root\LayerFS-native\checkpoint-$CheckpointId.lfc"
    Assert-Refused { [IO.File]::OpenRead($file).Dispose() } 'private WinFsp checkpoint'
    Assert-Refused { [IO.File]::Open($file,'Open','Write').Dispose() } 'checkpoint write'
    Write-Host "$Role refused private WinFsp checkpoint read and write"
}
$entry=Join-Path $Root 'LayerFS-native\mount-shared.endpoint'
Assert-Refused { $null=[IO.File]::ReadAllText($entry) } 'owner endpoint'
Assert-Refused { $null=[IO.File]::ReadAllText("$Root\LayerFS-native\store-team\smb-route") } 'Store record'
$denied=& $Exe workspace commit host:shared -m 'not authorized' 2>&1
if ($LASTEXITCODE -ne 125) {throw "Guest Commit was not refused $denied"}
$result=Invoke-Guest workspace join $Invite --path T:
try {
    if (!$result.Contains("role=$Role")) {throw 'Incorrect role'}
    if ([IO.File]::Exists('T:\created.txt') -ne $Remounted.IsPresent) {throw 'Unexpected guest fixture'}
    $expected=if ($remounted) {'after'} else {'before'}
    if ([IO.File]::ReadAllText('T:\original.txt') -cne $expected) {throw 'Cannot read original'}
    if ([IO.File]::ReadAllText('T:\relocated.txt') -cne 'inherited') {throw 'Inherited read missing'}
    Assert-Refused { [IO.File]::WriteAllText('T:\protected\nested\child.txt','no') } 'inherited write'
    Assert-Refused { [IO.File]::WriteAllText('T:\relocated.txt','no') } 'hard link write'
    Assert-Refused { [IO.File]::WriteAllText('T:\protected\blocked.txt','no') } 'restricted directory'
    if ($Role -eq 'reader') {
        if ([IO.File]::ReadAllText('T:\private.txt') -cne 'private') {throw 'File-specific reader grant missing'}
    } else {
        Assert-Refused { $null=[IO.File]::ReadAllText('T:\private.txt') } 'file-specific read'
        Assert-Refused {
            $acl=[Security.AccessControl.FileSecurity]::new()
            $acl.SetSecurityDescriptorSddlForm('D:P(A;;FA;;;WD)',[Security.AccessControl.AccessControlSections]::Access)
            [IO.FileSystemAclExtensions]::SetAccessControl([IO.FileInfo]::new('T:\original.txt'),$acl)
        } 'guest DACL change'
    }
    $visible=(Invoke-Guest workspace links --visible T: relocated.txt) -split '\r?\n'
    if ($visible[0] -notmatch '^visible=2 ' -or 'relocated.txt' -cnotin $visible -or 'protected/nested/child.txt' -cnotin $visible) {
        throw "Missing visible aliases $visible"
    }
    if ($Role -eq 'writer' -and $visible[0] -match 'skipped=0$') {throw 'Inaccessible file counted as readable'}
    $tag=$Invite.Split('.')[1]
    $probe="\\127.0.0.1\lfs-$tag-owner\original.txt"
    if ([IO.File]::Exists($probe)) {throw 'Other share accessible'}
    if ($Role -eq 'reader') {
        Assert-Refused { [IO.File]::WriteAllText('T:\alias.txt','unauthorized') } 'alias writes'
        Assert-Refused { [IO.File]::WriteAllText('T:\denied.txt','unauthorized') } 'new file'
        Assert-Refused { [IO.File]::Delete('T:\original.txt') } 'unlink'
    } elseif (!$remounted) {
        [IO.File]::WriteAllText('T:\alias.txt','after')
        [IO.File]::WriteAllText('T:\created.txt','created')
        if ([IO.File]::ReadAllText('T:\original.txt') -cne 'after') {throw 'Alias lost'}
    }
    Write-Host "PASS $Role non-admin, private endpoint and Store refused, Commit refused, data rights enforced"
} finally { $null=Invoke-Guest workspace leave $Invite --path T: }
