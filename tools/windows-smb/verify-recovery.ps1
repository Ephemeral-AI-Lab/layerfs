#Requires -Version 7.4
param([string]$CliDirectory='', [switch]$ServerCrash)
$ErrorActionPreference='Stop'
$env:Path="C:\Program Files (x86)\WinFsp\bin;$env:Path"
$env:LAYERFS_ROOT=[IO.Directory]::CreateTempSubdirectory('lfs-resume-').FullName
$env:LAYERFS_CALLER='smb_recovery'
$exe=(Resolve-Path "$PSScriptRoot\..\..\target\release\layerfs.exe").Path
$src=[IO.Directory]::CreateDirectory("$env:LAYERFS_ROOT\src").FullName
[IO.File]::WriteAllText("$src\seed",'abc')
Write-Host "Fixture $env:LAYERFS_ROOT"
function Invoke-Lfs {
    $o=& $exe @args 2>&1
    if ($LASTEXITCODE) { throw "Failed $args $o" }
    ($o|ConvertFrom-Json).result
}
$route=@()
if ($CliDirectory) { $route+=@('--cli-dir',$CliDirectory) }
Invoke-Lfs store create local --backend smb --file-acls @route
Invoke-Lfs project init local/app $src
$mount=@('workspace','mount','local/app','work','--host','--name','sample','--path','R:','--backend','smb','--ignore-case')
# Both the Store lookup and daemon bind can reject a name before
# admitting a Workspace. The valid mount below must reuse the name.
$native="$env:LAYERFS_ROOT\LayerFS-native"
foreach ($code in 'NoSuchProject','NoSuchBranch') {
    $bad=$mount.Clone()
    if ($code -ceq 'NoSuchProject') { $bad[2]='local/absent' } else { $bad[3]='absent' }
    $refused=& $exe @bad 2>&1
    if ($LASTEXITCODE -ne 125 -or "$refused" -cnotmatch $code -or "$refused" -match 'unconfirmed') {
        throw "Expected an explicit $code refusal, got $refused"
    }
    if ((Test-Path "$native\mount-sample.endpoint") -or (Get-ChildItem $native -Filter 'lease-*')) {
        throw "Leaked SMB registration after $code"
    }
}
Write-Host 'PASS named refusal cleanup for missing project and Branch'
$info=Invoke-Lfs @mount
Write-Host $info
$up=$true
$endpoint="$env:LAYERFS_ROOT\LayerFS-native\mount-sample.endpoint"
try {
    $live=& $exe workspace recover host:sample --pending 2>&1
    if (!$LASTEXITCODE -or "$live" -notmatch 'owner lease unavailable') {throw "Live owner check failed $live"}
    $old=[IO.File]::ReadAllLines($endpoint)
    $sid=[Security.Principal.WindowsIdentity]::GetCurrent().User.Value
    $acl=Get-Acl 'R:\seed'
    $acl.SetSecurityDescriptorSddlForm("D:P(A;;FA;;;$sid)",[Security.AccessControl.AccessControlSections]::Access)
    Set-Acl -LiteralPath 'R:\seed' -AclObject $acl
    $descriptor=(Get-Acl R:\seed).Sddl
    [IO.File]::WriteAllText('R:\seed','pending')
    Invoke-Lfs workspace hardlink host:sample seed Alias.txt
    if ((Invoke-Lfs workspace status host:sample) -notmatch 'dirty=1') {throw 'Pending change missing'}
    if ($info -notmatch 'pid=(\d+)') {throw 'Missing owner'}
    $owner=Get-Process -Id ([int]$Matches[1])
    if ($owner.Path -ine $exe -or $owner.CommandLine.Replace('"','') -cne 'layerfs __smb-host local/app work sample R: fold - -') {
        throw "Unexpected test process $($owner.CommandLine)"
    }
    $helper=@(Get-CimInstance Win32_Process -Filter "ParentProcessId=$($owner.Id)" | Where-Object Name -eq pwsh.exe)
    if ($helper.Count -ne 1) {throw 'Expected one test helper'}
    $session=Get-Process -Id $helper.ProcessId
    if ($ServerCrash) {
        if ($old[3] -cnotmatch '^lfs-[0-9a-f]{32}$') { throw 'Unexpected instance name' }
        $token=$old[3]
        $runtime=& wsl.exe -d Ubuntu -u layerfs-dev --exec docker inspect -f '{{.Name}} {{.Config.Hostname}}' $token
        if ($LASTEXITCODE -or $runtime -cne "/$token lfssmb") {throw 'Wrong test server'}
        & wsl.exe -d Ubuntu -u layerfs-dev --exec docker kill $token
        if ($LASTEXITCODE) {throw 'Could not stop test server'}
    } else {
        $owner.Kill()
    }
    $up=$false
    if (!$owner.WaitForExit(16000) -or !$session.WaitForExit(14000)) {throw 'Shutdown incomplete'}
    $restored=Invoke-Lfs workspace recover host:sample --pending --path S:
    $up=$true
    Write-Host $restored
    $new=[IO.File]::ReadAllLines($endpoint)
    if ($old[1] -ceq $new[1] -or $old[3] -cne $new[3] -or $restored -notmatch 'resumed=true') {throw 'Wrong owner or Workspace'}
    if ((Invoke-Lfs workspace status host:sample) -notmatch 'dirty=1') {throw 'Recovery lost pending status'}
    if ([IO.File]::ReadAllText('S:\ALIAS.txt') -cne 'pending' -or (Get-Acl 'S:\seed').Sddl -cne $descriptor) {throw 'Data or ACL lost'}
    Invoke-Lfs workspace commit host:sample -m 'After SMB owner crash'
    Invoke-Lfs workspace unmount host:sample
    $up=$false
    Invoke-Lfs @mount
    $up=$true
    if ([IO.File]::ReadAllText('R:\seed') -cne 'pending' -or (Get-Acl 'R:\Alias.txt').Sddl -cne $descriptor) {throw 'Remount mismatch'}
    if ((Invoke-Lfs workspace link-info host:sample seed) -notmatch 'links=2$') {throw 'Alias lost'}
    Invoke-Lfs workspace unmount host:sample
    $up=$false
    Write-Host 'PASS live-owner refusal, crash recovery, fresh key, retained edits, ACL, alias and Commit'
} finally {
    if ($up) { & $exe workspace unmount host:sample --force --discard }
}
