# The initial committed-only recovery check in compat.ps1 is independent.
Add-Type -Path "$PSScriptRoot\RestrictedAccess.cs"
$team="$Drive\team"
$file="$team\child\work.cpp"
$readers=[Security.Principal.SecurityIdentifier]::new('S-1-5-32-545')
$service=[Security.Principal.SecurityIdentifier]::new('S-1-5-19')
$who=[Security.Principal.WindowsIdentity]::GetCurrent().User
function Confirm-Access {
    $acl=Get-Acl -LiteralPath $file
    $rules=$acl.GetAccessRules($true,$true,[Security.Principal.SecurityIdentifier])
    Assert-Native ($rules.Where({$_.IdentityReference -eq $readers -and $_.IsInherited -and $_.AccessControlType -eq 'Allow'}).Count -eq 1) 'missing inherited group allow'
    Assert-Native ($rules.Where({$_.IdentityReference -eq $service -and $_.IsInherited -and $_.AccessControlType -eq 'Deny'}).Count -eq 1) 'missing inherited user deny'
    Assert-Native ([LayerRestrictedAccess]::Open($file,$readers,$false) -eq 0) 'restricted reader refused'
    Assert-Native ([LayerRestrictedAccess]::Open($file,$readers,$true) -eq 5) 'restricted write allowed'
}
$active=$null
try {
    $owner=Invoke-LayerCommand workspace mount local/links work --host --path $Drive --name salvage
    $active='host:salvage'
    Confirm-Refusal 'lease unavailable' @('workspace','recover',$active,'--pending')
    $null=[IO.Directory]::CreateDirectory($team)
    $acl=Get-Acl -LiteralPath $team
    $acl.SetAccessRuleProtection($true,$false)
    foreach($rule in @(@($who,'FullControl','Allow'),@($readers,'ReadAndExecute','Allow'),@($service,'Write','Deny'))) {
        $acl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new($rule[0],$rule[1],'ContainerInherit,ObjectInherit','None',$rule[2]))
    }
    [IO.FileSystemAclExtensions]::SetAccessControl([IO.DirectoryInfo]::new($team),$acl)
    $null=[IO.Directory]::CreateDirectory("$team\child")
    [IO.File]::WriteAllText($file,'initial')
    Confirm-Access
    $null=Invoke-LayerCommand workspace commit $active -m 'Team ACLs'
    [IO.File]::WriteAllText($file,'changed before crash')
    [IO.File]::WriteAllText("$Drive\second",'pending alias')
    [IO.File]::Delete("$Drive\third")
    [IO.File]::Move("$Drive\mapped","$Drive\moved")
    $blob=[byte[]]::new(561234)
    [Random]::new(1217).NextBytes($blob)
    [IO.File]::WriteAllBytes("$team\new.bin",$blob)
    $expected=(Get-FileHash "$team\new.bin").Hash
    $null=Invoke-LayerCommand workspace hardlink $active team/new.bin same.bin
    $sd=(Get-Acl "$Drive\same.bin").Sddl
    Stop-TestHost $owner
    $active=$null
    $result=Invoke-LayerCommand workspace recover host:salvage --pending
    $active='host:salvage'
    Assert-Native ($result.Contains('restored uncommitted overlay')) 'no salvage'
    Confirm-Refusal 'uncommitted' @('workspace','unmount',$active)
    Confirm-Access
    Assert-Native ((Get-Acl "$team\new.bin").Sddl -ceq $sd) 'pending ACL lost'
    Assert-Native ([IO.File]::ReadAllText($file) -ceq 'changed before crash') 'dirty data lost'
    Assert-Native ([IO.File]::ReadAllText("$Drive\original") -ceq 'pending alias') 'dirty alias lost'
    Assert-Native (![IO.File]::Exists("$Drive\third") -and ![IO.File]::Exists("$Drive\mapped")) 'removed name restored'
    Assert-Native ([IO.File]::ReadAllText("$Drive\moved") -ceq 'aXc') 'rename lost'
    Assert-Native ((Get-FileHash "$Drive\same.bin").Hash -ceq $expected) 'pending binary mismatch'
    $null=Invoke-LayerCommand workspace commit $active -m 'Commit recovered overlay'
    $null=Invoke-LayerCommand workspace unmount $active
    $active=$null
    $null=Invoke-LayerCommand workspace mount local/links work --host --path $Drive --name check
    $active='host:check'
    Confirm-Access
    Assert-Native ((Get-Acl "$Drive\same.bin").Sddl -ceq $sd) 'hard link ACL changed'
    Assert-Native ((Get-FileHash "$team\new.bin").Hash -ceq $expected) 'remount binary mismatch'
    # A DACL change propagates to existing inheriting children.
    # Protected children retain their private rule.
    $private="$team\child\private"
    [IO.File]::WriteAllText($private,'no inheritance')
    $protected=Get-Acl -LiteralPath $private
    $protected.SetAccessRuleProtection($true,$false)
    $protected.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new($who,'FullControl','Allow'))
    [IO.FileSystemAclExtensions]::SetAccessControl((Get-Item -LiteralPath $private),$protected)
    $privateSd=(Get-Acl $private).Sddl
    $acl=Get-Acl -LiteralPath $team
    $acl.RemoveAccessRuleAll([Security.AccessControl.FileSystemAccessRule]::new($readers,'ReadAndExecute','ContainerInherit,ObjectInherit','None','Allow'))
    [IO.FileSystemAclExtensions]::SetAccessControl([IO.DirectoryInfo]::new($team),$acl)
    Assert-Native ([LayerRestrictedAccess]::Open($file,$readers,$false) -eq 5) 'inherited access survived revocation'
    Assert-Native ((Get-Acl $private).Sddl -ceq $privateSd) 'protected rule was replaced'
    $deny=[Security.AccessControl.FileSystemAccessRule]::new($who,'CreateFiles','None','None','Deny')
    $acl.AddAccessRule($deny)
    [IO.FileSystemAclExtensions]::SetAccessControl([IO.DirectoryInfo]::new($team),$acl)
    Confirm-Refusal 'link refused' @('workspace','hardlink',$active,'original','team/denied')
    $null=Invoke-LayerCommand workspace commit $active -m 'Revoke inherited access'
    $null=Invoke-LayerCommand workspace unmount $active
    $active=$null
    Write-Host 'PASS multi-principal inheritance, restricted token, pending edits and remounted ACLs'
    # A concurrent writer advanced the base. Both registrations and the
    # abandoned data must survive the rejected recovery request.
    $prior=Invoke-LayerCommand workspace mount local/links work --host --path $Drive --name prior --ignore-case
    $active='host:prior'
    [IO.File]::WriteAllText("$Drive\TEAM\child\Work.CPP",'old base edit')
    Stop-TestHost $prior
    $active=$null
    $null=Invoke-LayerCommand workspace mount local/links work --host --path $Drive --name next
    $active='host:next'
    [IO.File]::WriteAllText("$Drive\different",'new base')
    $null=Invoke-LayerCommand workspace commit $active -m 'Advance base'
    $null=Invoke-LayerCommand workspace unmount $active
    $active=$null
    Confirm-Refusal 'Branch base changed' @('workspace','recover','host:prior','--pending')
    $null=Invoke-LayerCommand workspace recover host:prior
    $active='host:prior'
    Assert-Native ([LayerRestrictedAccess]::Open($file,$readers,$false) -eq 5) 'revoked DACL was not committed'
    Assert-Native ((Get-Acl $private).Sddl -ceq $privateSd) 'protected DACL was not committed'
    Assert-Native ([IO.File]::ReadAllText("$Drive\DIFFERENT") -ceq 'new base') 'wrong head or case setting'
    Assert-Native ([IO.File]::ReadAllText($file) -ceq 'changed before crash') 'old edit leaked into new base'
    $null=Invoke-LayerCommand workspace unmount $active
    $active=$null

    # Old, correctly checksummed lease with identical file identity, base
    # and dirty counts. Equal-length overwrites must still advance revision.
    $stale=Invoke-LayerCommand workspace mount local/links work --host --path $Drive --name stale
    $active='host:stale'
    [IO.File]::WriteAllText("$Drive\stale",'first')
    $before=Invoke-LayerCommand workspace status $active
    $entry="$root\LayerFS-native\mount-stale.endpoint"
    $record=[IO.File]::ReadAllText($entry)
    $id=([IO.File]::ReadAllLines($entry))[3]
    Assert-Native ($id -cmatch '^[0-9a-f]{64}$') 'invalid stale record'
    $abandoned="$root\LayerFS-native\overlay-$id"
    $marker="$abandoned\owner.lock"
    $stream=[IO.File]::Open($marker,'Open','Read','ReadWrite')
    try {
        $saved=[byte[]]::new(128)
        $stream.ReadExactly($saved,0,$saved.Length)
    } finally { $stream.Dispose() }
    [IO.File]::WriteAllText("$Drive\stale",'later')
    $after=Invoke-LayerCommand workspace status $active
    $pattern='dirty_inodes=\d+ dirty_entries=\d+'
    Assert-Native ($before -match $pattern -and [regex]::Match($before,$pattern).Value -eq [regex]::Match($after,$pattern).Value) 'counts differ'
    Stop-TestHost $stale
    $active=$null
    $current=[IO.File]::ReadAllBytes($marker)
    Assert-Native ([BitConverter]::ToUInt64($current,72) -gt [BitConverter]::ToUInt64($saved,72)) 'revision unchanged'
    [IO.File]::WriteAllBytes($marker,$saved)
    $hash=(Get-FileHash "$abandoned\1.sqlite").Hash
    Confirm-Refusal 'overlay revision mismatch' @('workspace','recover','host:stale','--pending')
    Assert-Native ([IO.File]::ReadAllText($entry) -ceq $record -and (Get-FileHash "$abandoned\1.sqlite").Hash -ceq $hash) 'abandoned evidence changed'
    Assert-Native (![IO.Directory]::Exists("$Drive\")) 'stale Workspace was mounted'
    Write-Host 'PASS rejected a stale valid lease on an equal-size overwrite'

    # Model termination inside a write with an empty marker in a new fixture.
    $torn=Invoke-LayerCommand workspace mount local/links work --host --path $Drive --name torn
    $active='host:torn'
    [IO.File]::WriteAllText("$Drive\torn",'not safe to import')
    Stop-TestHost $torn
    $active=$null
    $registration="$root\LayerFS-native\mount-torn.endpoint"
    $nonce=([IO.File]::ReadAllLines($registration))[3]
    Assert-Native ($nonce -cmatch '^[0-9a-f]{64}$') 'invalid test record'
    $lease="$root\LayerFS-native\overlay-$nonce\owner.lock"
    [IO.File]::WriteAllBytes($lease,[byte[]]::new(0))
    Confirm-Refusal 'interrupted recovery boundary' @('workspace','recover','host:torn','--pending')
    Assert-Native ([IO.File]::Exists($registration) -and [IO.File]::Exists("$root\LayerFS-native\overlay-$nonce\1.sqlite")) 'lost recovery material'
    $null=Invoke-LayerCommand workspace recover host:torn
    $active='host:torn'
    Assert-Native (![IO.File]::Exists("$Drive\torn")) 'interrupted state became visible'
    $null=Invoke-LayerCommand workspace unmount $active
    $active=$null
    Write-Host 'PASS refused wrong base and interrupted recovery without consuming registration'

} finally {
    if ($active) { & $exe workspace unmount $active --force --discard }
}
