# Recover an opt-in network volume, then read the same committed metadata
# on the default disk device. The files are real Win32 objects throughout.
$inputDir=[IO.Directory]::CreateDirectory("$root\attr-input").FullName
$null=Invoke-LayerCommand project init local/attrs $inputDir
$dir="$Drive\Folder"
$path="$dir\one.txt"
$alias="$Drive\two.txt"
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
    Confirm-Attributes 0x2026
    Stop-TestHost $owner
    $active=$null
    $null=Invoke-LayerCommand workspace recover host:net --pending
    $active='host:net'
    Assert-Native ([IO.DriveInfo]::new($Drive).DriveType -eq 'Network') 'volume mode lost on recovery'
    Confirm-Attributes 0x2026
    $null=Invoke-LayerCommand workspace commit $active -m 'Publish recovered file attributes'
    $null=Invoke-LayerCommand workspace unmount $active
    $active=$null
    $null=Invoke-LayerCommand workspace mount local/attrs work --host --path $Drive --name disk --ignore-case
    $active='host:disk'
    Assert-Native ([IO.DriveInfo]::new($Drive).DriveType -eq 'Fixed') 'default volume changed'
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
