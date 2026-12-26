# Recover an opt-in network volume, then read the same committed metadata
# on the default disk device. The files are real Win32 objects throughout.
$inputDir=[IO.Directory]::CreateDirectory("$root\attr-input").FullName
$null=Invoke-LayerCommand project init local/attrs $inputDir
$dir="$Drive\Folder"
$path="$dir\one.txt"
$alias="$Drive\two.txt"
Add-Type -Path "$PSScriptRoot\Overwrite.cs"
function Confirm-Overwrite([string]$Base) {
    $file="$Base\overwrite.txt"
    foreach ($case in @(
        # Replace, previous, requested, result. 0x2000 is NotContentIndexed.
        @($false,128,2,34), @($false,0x2000,4,0x2024),
        @($true,0x2000,2,34), @($true,0x2000,4,36),
        @($false,128,3,35), @($true,128,3,35),
        @($false,128,0x2000,32), @($true,0x2000,0x2000,32)
    )) {
        $replace,$previous,$requested,$expected=$case
        [IO.File]::WriteAllText($file,'before')
        try {
            [IO.File]::SetAttributes($file,$previous)
            if ($replace) { [LayerOverwriteProbe]::Supersede($file,$requested) }
            else { [LayerOverwriteProbe]::Overwrite($file,$requested) }
            $actual=[int][IO.File]::GetAttributes($file)
            Assert-Native ($actual -eq $expected) "overwrite $case on $Base returned $actual"
            Assert-Native (([IO.FileInfo]::new($file)).Length -eq 0) 'overwrite did not truncate'
        } finally {
            [IO.File]::SetAttributes($file,'Normal')
            [IO.File]::Delete($file)
        }
    }
    [IO.File]::WriteAllText($file,'retained')
    try {
        [IO.File]::SetAttributes($file,'ReadOnly')
        $denied=$false
        try { [LayerOverwriteProbe]::Overwrite($file,2) }
        catch [System.ComponentModel.Win32Exception] { $denied=$_.Exception.NativeErrorCode -eq 5 }
        Assert-Native $denied 'overwrite of a read-only file did not fail with access denied'
        Assert-Native ([IO.File]::ReadAllText($file) -ceq 'retained') 'refused overwrite truncated data'
        Assert-Native ([int][IO.File]::GetAttributes($file) -eq 1) 'refused overwrite changed flags'
    } finally {
        [IO.File]::SetAttributes($file,'Normal')
        [IO.File]::Delete($file)
    }
}
function Confirm-OverwrittenAlias {
    foreach ($item in "$Drive\overwrite-original", "$Drive\overwrite-alias") {
        Assert-Native ([int][IO.File]::GetAttributes($item) -eq 0x2022) "overwrite flags on $item"
        Assert-Native (([IO.FileInfo]::new($item)).Length -eq 0) "overwrite size on $item"
        Assert-Native ((Get-Acl -LiteralPath $item).Sddl -ceq $originalAcl) "overwrite ACL on $item"
    }
}
function Confirm-Defaults([string]$Base) {
    $parent=[IO.Directory]::CreateDirectory("$Base\noindex").FullName
    [IO.File]::SetAttributes($parent,'NotContentIndexed')
    $child=[IO.Directory]::CreateDirectory("$parent\sub").FullName
    $created="$child\sample.txt"
    [IO.File]::WriteAllText($created,'first')
    Assert-Native ([int][IO.File]::GetAttributes($child) -eq 0x2010) 'directory indexing inheritance'
    Assert-Native ([int][IO.File]::GetAttributes($created) -eq 0x2020) 'file indexing inheritance or initial archive'
    [IO.File]::SetAttributes($created,'Normal')
    [IO.File]::AppendAllText($created,'second')
    Assert-Native ([int][IO.File]::GetAttributes($created) -eq 32) 'archive on append'
    [IO.File]::SetAttributes($created,'Normal')
    [IO.File]::WriteAllText($created,'third')
    Assert-Native ([int][IO.File]::GetAttributes($created) -eq 32) 'archive on overwrite'
    [IO.File]::SetAttributes($created,'Normal')
    [IO.File]::SetLastWriteTimeUtc($created,[DateTime]::UtcNow.AddHours(-1))
    Assert-Native ([int][IO.File]::GetAttributes($created) -eq 128) 'unexpected archive on timestamp only'
}
function Confirm-Attributes([int]$FileBits) {
    Assert-Native ([int][IO.File]::GetAttributes($dir) -eq 0x16) 'directory flags changed'
    foreach ($item in $alias,$path) {
        Assert-Native ([int][IO.File]::GetAttributes($item) -eq $FileBits) "wrong attributes on $item"
        Assert-Native ((Get-Acl -LiteralPath $item).Sddl -ceq $sd) "ACL lost on $item"
    }
    $rows=[IO.DirectoryInfo]::new($dir).GetFiles()
    Assert-Native ($rows.Count -eq 1 -and [int]$rows[0].Attributes -eq $FileBits) 'enumerated flags'
    Assert-Native ([IO.File]::ReadAllText("$Drive\FOLDER\ONE.TXT") -ceq 'sample') 'case or content lost'
}
$active=$null
try {
    Confirm-Refusal 'network volume requires a drive letter' @('workspace','mount','local/attrs','work','--host','--path',"$root\unsupported",'--name','net','--network-volume')
    $owner=Invoke-LayerCommand workspace mount local/attrs work --host --path $Drive --name net --network-volume --ignore-case
    $active='host:net'
    Assert-Native ([IO.DriveInfo]::new($Drive).DriveType -eq 'Network') 'wrong device type'
    & "$PSScriptRoot\hardlinks.ps1" -Native $root -Mounted "$Drive\"
    Confirm-Defaults $root
    Confirm-Defaults $Drive
    Confirm-Overwrite $root
    Confirm-Overwrite $Drive
    [IO.File]::WriteAllText("$Drive\overwrite-original",'initial')
    $null=Invoke-LayerCommand workspace hardlink $active overwrite-original overwrite-alias
    [IO.File]::SetAttributes("$Drive\overwrite-original",'NotContentIndexed')
    $originalAcl=(Get-Acl -LiteralPath "$Drive\overwrite-original").Sddl
    [LayerOverwriteProbe]::Overwrite("$Drive\overwrite-alias",2)
    $null=[IO.Directory]::CreateDirectory($dir)
    [IO.File]::WriteAllText($path,'sample')
    $null=Invoke-LayerCommand workspace hardlink $active Folder/one.txt two.txt
    [IO.File]::SetAttributes($dir,'Hidden,System')
    [IO.File]::SetAttributes($alias,'Hidden,System,Archive,NotContentIndexed')
    [IO.File]::SetLastWriteTimeUtc($alias,[DateTime]::UtcNow.AddMinutes(-5))
    $acl=Get-Acl -LiteralPath $path
    $acl.SetAccessRuleProtection($true,$true)
    [IO.FileSystemAclExtensions]::SetAccessControl([IO.FileInfo]::new($path),$acl)
    $sd=(Get-Acl -LiteralPath $path).Sddl
    Confirm-OverwrittenAlias
    Confirm-Attributes 0x2026
    Stop-TestHost $owner
    $active=$null
    $null=Invoke-LayerCommand workspace recover host:net --pending
    $active='host:net'
    Assert-Native ([IO.DriveInfo]::new($Drive).DriveType -eq 'Network') 'volume mode lost on recovery'
    Confirm-OverwrittenAlias
    Confirm-Attributes 0x2026
    $null=Invoke-LayerCommand workspace commit $active -m 'Publish recovered file attributes'
    $null=Invoke-LayerCommand workspace unmount $active
    $active=$null
    $null=Invoke-LayerCommand workspace mount local/attrs work --host --path $Drive --name disk --ignore-case
    $active='host:disk'
    Assert-Native ([IO.DriveInfo]::new($Drive).DriveType -eq 'Fixed') 'default volume changed'
    Confirm-OverwrittenAlias
    Confirm-Attributes 0x2026
    [IO.File]::SetAttributes($path,'ReadOnly,Hidden')
    Confirm-Attributes 3
    [IO.File]::SetAttributes($path,'Normal')
    Confirm-Attributes 128
    $null=Invoke-LayerCommand workspace commit $active -m 'Clear inherited file attributes'
    $null=Invoke-LayerCommand workspace unmount $active
    $active=$null
    $null=Invoke-LayerCommand workspace mount local/attrs work --host --path $Drive --name fresh --ignore-case
    $active='host:fresh'
    Confirm-Attributes 128
    Confirm-Clean $active
    $null=Invoke-LayerCommand workspace unmount $active
    $active=$null
    Write-Host 'PASS network mode, process recovery, file and directory flags, ACLs, aliases and disk remount'
} finally {
    if ($active) { & $exe workspace unmount $active --force --discard }
}
