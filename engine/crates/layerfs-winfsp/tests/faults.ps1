param([ValidateSet('Prepare','Dirty','Inspect','Recover')][string]$Phase)
$ErrorActionPreference='Stop'
if ($env:COMPUTERNAME -cne 'LFS1217LAB' -or (Get-CimInstance Win32_DiskDrive -Filter 'Index=0').Model -notlike 'QEMU HARDDISK*') { throw 'Only for the isolated test image' }
$base="$env:LAYERFS_ROOT\LayerFS-native"
$bytes=New-Object byte[] 1048751
[Random]::new(71217).NextBytes($bytes)
function Digest([byte[]]$inputBytes) {
    $sha=[Security.Cryptography.SHA256]::Create()
    try { return [BitConverter]::ToString($sha.ComputeHash($inputBytes)).Replace('-','') }
    finally { $sha.Dispose() }
}
function Inspect {
    Events
    Get-ChildItem $base -Recurse -File -ErrorAction SilentlyContinue | Where-Object Name -match 'owner.lock|^1.sqlite|mount-.*endpoint' | ForEach-Object { Report "backing $($_.Name) length=$($_.Length)" }
    Get-ChildItem 'C:\Windows\Minidump' -File -ErrorAction SilentlyContinue | ForEach-Object { Report "dump $($_.Name) length=$($_.Length)" }
}
function Check {
    Require ([IO.File]::ReadAllText('R:\edited') -ceq 'dirty-after-base') 'old or missing bytes'
    Require ([IO.File]::ReadAllText('R:\moved') -ceq 'kept') 'rename failed'
    Require (![IO.File]::Exists('R:\original') -and ![IO.File]::Exists('R:\gone')) 'whiteout lost'
    Require ((Digest ([IO.File]::ReadAllBytes('R:\fresh\binary'))) -eq (Digest $bytes)) 'wrong new bytes'
    Require ((Digest ([IO.File]::ReadAllBytes('R:\alias'))) -eq (Digest $bytes)) 'wrong alias bytes'
    $acl=Get-Acl -LiteralPath 'R:\edited'
    $rules=$acl.GetAccessRules($true,$true,[Security.Principal.SecurityIdentifier])
    $who=[Security.Principal.WindowsIdentity]::GetCurrent().User
    $expected=[Security.AccessControl.FileSystemAccessRule]::new($who,'Read','Allow')
    Require ($acl.AreAccessRulesProtected -and $rules.Count -eq 1 -and $rules[0].IdentityReference -eq $who -and
        $rules[0].AccessControlType -eq 'Allow' -and $rules[0].FileSystemRights -eq $expected.FileSystemRights) 'pending ACL differs'
    $ids=foreach($path in 'R:\fresh\binary','R:\alias') {
        $line=fsutil.exe file queryfileid $path
        if ($LASTEXITCODE -or "$line" -notmatch '0x[0-9a-f]+') { throw "file identity $line" }
        $Matches[0]
    }
    Require ($ids.Count -eq 2 -and $ids[0] -eq $ids[1]) 'link identity differs'
    Report "MATCH size=$($bytes.Length) sha256=$(Digest $bytes) rename delete write hardlink acl"
}
switch ($Phase) {
    'Prepare' {
        [IO.File]::WriteAllText("$lab\src\edited",'initial')
        [IO.File]::WriteAllText("$lab\src\original",'kept')
        [IO.File]::WriteAllText("$lab\src\gone",'remove')
        $null=Layer store create lab
        $null=Layer project init lab/proj "$lab\src"
        $null=Layer workspace mount lab/proj work --host --path R: --name sample
        [IO.File]::WriteAllText('R:\base','committed-control')
        $null=Layer workspace commit host:sample -m 'Clean guest checkpoint'
        $null=Layer workspace unmount host:sample
    }
    'Dirty' {
        Require (![IO.Directory]::Exists('R:\')) 'drive in use'
        $null=Layer workspace mount lab/proj work --host --path R: --name sample
        [IO.File]::WriteAllText('R:\edited','dirty-after-base')
        [IO.File]::Move('R:\original','R:\moved')
        [IO.File]::Delete('R:\gone')
        $null=[IO.Directory]::CreateDirectory('R:\fresh')
        [IO.File]::WriteAllBytes('R:\fresh\binary',$bytes)
        $null=Layer workspace hardlink host:sample fresh/binary alias
        $acl=Get-Acl -LiteralPath 'R:\edited'
        $acl.SetAccessRuleProtection($true,$false)
        $acl.SetAccessRule([Security.AccessControl.FileSystemAccessRule]::new([Security.Principal.WindowsIdentity]::GetCurrent().User,'Read','Allow'))
        Set-Acl -LiteralPath 'R:\edited' -AclObject $acl
        Check
        $state=Layer workspace status host:sample
        Require ($state -match 'dirty_inodes=[1-9]') 'missing pending rows'
        Report 'ARMED closed files, overlay not committed'
    }
    'Inspect' {
        Inspect
        $null=Layer workspace mount lab/proj work --host --path T: --name committed
        try {
            Require ([IO.File]::ReadAllText('T:\base') -ceq 'committed-control') 'lost committed control'
            Require ([IO.File]::ReadAllText('T:\edited') -ceq 'initial') 'committed bytes changed'
            Require ([IO.File]::ReadAllText('T:\original') -ceq 'kept') 'committed name changed'
            Require ([IO.File]::ReadAllText('T:\gone') -ceq 'remove') 'committed deletion'
            Require (![IO.File]::Exists('T:\alias') -and ![IO.Directory]::Exists('T:\fresh')) 'unpublished changes visible'
            Report 'PASS unchanged committed Branch on separate mount'
        } finally { $null=Layer workspace unmount host:committed }
    }
    'Recover' {
        Inspect
        $null=Layer store doctor lab
        $answer=Layer workspace recover host:sample --pending
        Require ($answer -match 'restored uncommitted overlay') 'not a pending recovery'
        $state=Layer workspace status host:sample
        Require ($state -match 'dirty_inodes=[1-9]') 'recovered an empty workspace'
        Require ([IO.File]::ReadAllText('R:\base') -ceq 'committed-control') 'base lost'
        Check
        $null=Layer workspace commit host:sample -m 'Publish recovered edits'
        $null=Layer workspace unmount host:sample
        $null=Layer workspace mount lab/proj work --host --path R: --name again
        Check
        $null=Layer workspace unmount host:again
        Report 'PASS recovered, committed and checked on a fresh mount'
    }
}
