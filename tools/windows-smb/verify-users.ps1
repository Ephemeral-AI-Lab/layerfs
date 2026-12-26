#Requires -Version 7.4
#Requires -RunAsAdministrator
param([switch]$TemporaryAccounts,[string]$CliDirectory='', [switch]$CheckWinFspCheckpoint)
$ErrorActionPreference='Stop'
if (!$TemporaryAccounts) {throw 'Explicit -TemporaryAccounts required to create and remove two local standard accounts'}
$exe=(Resolve-Path "$PSScriptRoot\..\..\target\release\layerfs.exe").Path
$env:Path="C:\Program Files (x86)\WinFsp\bin;$env:Path"
$env:LAYERFS_CALLER='verify_smb_access'
$root=[IO.Directory]::CreateTempSubdirectory('layerfs-account-test-').FullName
$env:LAYERFS_ROOT=$root
$src=[IO.Directory]::CreateDirectory("$root\src").FullName
[IO.File]::WriteAllText("$src\original.txt",'before')
$accounts=@()
$mounted=$false
function Invoke-Owner {
    $o=& $exe @args 2>&1
    if ($LASTEXITCODE) {throw "$args failed $o"}
    return ($o|ConvertFrom-Json).result
}
function Invoke-Login($Account,[string]$Role,[switch]$Remounted) {
    $info=[Diagnostics.ProcessStartInfo]::new('C:\Program Files\PowerShell\7\pwsh.exe')
    $info.UseShellExecute=$false
    $info.UserName=$Account.User.Name
    $info.Domain=$env:COMPUTERNAME
    $info.Password=$Account.Password
    $info.WorkingDirectory=$PSScriptRoot
    $info.CreateNoWindow=$true
    $info.LoadUserProfile=$false
    $info.RedirectStandardError=$true
    $info.RedirectStandardOutput=$true
    foreach ($word in @('-NoProfile','-NonInteractive','-File',"$PSScriptRoot\guest.ps1",'-Invite',$invite,'-Role',$Role,
                         '-Root',$root,'-Exe',$exe,'-ExpectedSid',$Account.User.SID.Value)) {
        $info.ArgumentList.Add($word)
    }
    if ($Remounted) { $info.ArgumentList.Add('-Remounted') }
    if ($CheckWinFspCheckpoint) {
        $info.ArgumentList.Add('-CheckpointId')
        $info.ArgumentList.Add($checkpointId)
    }
    $p=[Diagnostics.Process]::Start($info)
    $stdout=$p.StandardOutput.ReadToEndAsync()
    $stderr=$p.StandardError.ReadToEndAsync()
    if (!$p.WaitForExit(25000)) { $p.Kill($true); throw 'Guest hung' }
    Write-Host $stdout.Result
    if ($p.ExitCode) {throw "$Role failed $($stderr.Result)"}
}
try {
    Write-Host "Fixture $root"
    if ($CheckWinFspCheckpoint) {
        # Independent native Store in the same owner's home. Give both SMB
        # logons the exact filename so obscurity cannot explain a denial.
        $null=Invoke-Owner store create local
        $null=Invoke-Owner project init local/export $src
        $null=Invoke-Owner workspace mount local/export work --host --path R: --name native
        try {
            [IO.File]::WriteAllText('R:\pending','private')
            $receipt=Invoke-Owner workspace checkpoint host:native
            if ($receipt -cnotmatch '^checkpoint ([a-f0-9]{32})$') {throw 'Missing checkpoint ID'}
            $checkpointId=$Matches[1]
            $artifact="$root\LayerFS-native\checkpoint-$checkpointId.lfc"
            if ((Get-Item -LiteralPath $artifact).Length -lt 128) {throw 'Missing retained file'}
        } finally {
            $null=Invoke-Owner workspace unmount host:native --discard
        }
    }
    $route=@()
    if ($CliDirectory) { $route+=@('--cli-dir',$CliDirectory) }
    $null=Invoke-Owner store create team --backend smb --file-acls @route
    $null=Invoke-Owner project init team/project $src
    foreach ($role in 'reader','writer') {
        $name='LfsQA'+[guid]::NewGuid().ToString('N').Substring(0,10)
        $password=ConvertTo-SecureString ('a1!'+[Convert]::ToHexString([Security.Cryptography.RandomNumberGenerator]::GetBytes(20))) -AsPlainText -Force
        $user=New-LocalUser -Name $name -Password $password -AccountExpires ([DateTime]::Now.AddHours(1)) -Description 'Temporary LayerFS SMB verification'
        $accounts+=@([pscustomobject]@{User=$user;Password=$password})
        Add-LocalGroupMember -SID 'S-1-5-32-545' -Member $user
    }
    $reader=$accounts[0].User.SID.Value
    $writer=$accounts[1].User.SID.Value
    $owner=[Security.Principal.WindowsIdentity]::GetCurrent().User.Value
    $command=@('workspace','mount','team/project','work','--backend','smb','--ignore-case','--host','--name','shared','--path','R:','--reader',$reader,'--writer',$writer)
    $msg=Invoke-Owner @command
    $mounted=$true
    if ($msg -notmatch 'invite=(\S+)') {throw 'Missing invitation'}
    $invite=$Matches[1]
    $null=Invoke-Owner workspace hardlink host:shared original.txt alias.txt
    $null=[IO.Directory]::CreateDirectory('R:\protected')
    $folder=Get-Acl R:\protected
    $folder.SetSecurityDescriptorSddlForm("D:PAI(A;OICI;FA;;;$owner)(A;OICI;FRFX;;;$reader)(A;OICI;FRFX;;;$writer)",[Security.AccessControl.AccessControlSections]::Access)
    Set-Acl R:\protected $folder
    $null=[IO.Directory]::CreateDirectory('R:\protected\nested')
    [IO.File]::WriteAllText('R:\protected\nested\child.txt','inherited')
    $child=Get-Acl R:\protected\nested\child.txt
    $rules=@($child.GetAccessRules($false,$true,[Security.Principal.SecurityIdentifier]))
    foreach ($id in $reader,$writer) {
        if ($id -notin $rules.IdentityReference.Value) {throw "Missing inherited ACE for $id $($child.Sddl)"}
    }
    $null=Invoke-Owner workspace hardlink host:shared protected/nested/child.txt relocated.txt
    [IO.File]::WriteAllText('R:\private.txt','private')
    $file=Get-Acl R:\private.txt
    $file.SetSecurityDescriptorSddlForm("D:P(A;;FA;;;$owner)(A;;FR;;;$reader)",[Security.AccessControl.AccessControlSections]::Access)
    Set-Acl R:\private.txt $file
    $original=(Get-Acl R:\private.txt).Sddl
    Invoke-Login $accounts[0] reader
    if ([IO.File]::ReadAllText("R:\original.txt") -cne 'before' -or [IO.File]::Exists("R:\denied.txt")) {throw 'Unauthorized edit'}
    Invoke-Login $accounts[1] writer
    if ([IO.File]::ReadAllText('R:\original.txt') -cne 'after' -or [IO.File]::ReadAllText('R:\created.txt') -cne 'created') {throw 'Writer update lost'}
    if ((Get-Acl R:\private.txt).Sddl -cne $original -or [IO.File]::ReadAllText("R:\relocated.txt") -cne 'inherited') {throw 'Guest modified a protected file'}
    Invoke-Owner workspace commit host:shared -m 'Writer changes through guest SMB session'
    Invoke-Owner workspace unmount host:shared
    $mounted=$false
    $msg=Invoke-Owner @command
    $mounted=$true
    if ($msg -notmatch 'invite=(\S+)') {throw 'Missing remount invitation'}
    $invite=$Matches[1]
    if ((Get-Acl R:\private.txt).Sddl -cne $original -or (Get-Acl R:\relocated.txt).Sddl -cne $child.Sddl) {throw 'Remount ACL mismatch'}
    Invoke-Login $accounts[0] reader -Remounted
    Invoke-Login $accounts[1] writer -Remounted
    Invoke-Owner workspace unmount host:shared
    $mounted=$false
    Write-Host 'PASS explicit and inherited file ACLs, aliases and remounted guest permissions'
} finally {
    try {
        if ($mounted) { & $exe workspace unmount host:shared --force --discard }
    } finally {
        $fail=@()
        foreach ($account in $accounts) {
            $sid=$account.User.SID
            try {
                Remove-LocalUser -SID $sid
                if (Get-LocalUser -SID $sid -ErrorAction SilentlyContinue) { throw 'Account remains' }
                Write-Host "Removed $($account.User.Name)"
            } catch { $fail+=$_.Exception.Message }
            $account.Password.Dispose()
        }
        [IO.File]::Delete("$src\original.txt")
        [IO.Directory]::Delete($src,$false)
        if ($fail.Count) {throw "$fail"}
    }
}
