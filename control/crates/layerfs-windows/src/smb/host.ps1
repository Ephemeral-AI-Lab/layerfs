param([string]$Distro,[string]$User,[string]$Cli,[string]$Key,[string]$Token,[string]$Drive,
      [string]$AclMode,[string]$Fold,[string]$Reader,[string]$Writer)
$ErrorActionPreference='Stop'
$ProgressPreference='SilentlyContinue'
$WarningPreference='SilentlyContinue'
$wsl=[IO.Path]::Combine([Environment]::SystemDirectory,'wsl.exe')
$linux=@('-d',$Distro,'-u',$User,'--exec')
$server=$relay=$mapping=$null
$grants=@()
$ready=$false
function Send-Line([string]$Text) {
    [Console]::Out.WriteLine(($Text -replace '[\r\n]+',' '))
    [Console]::Out.Flush()
}
function Confirm-Idle {
    if ($server.HasExited) { throw 'SMB server stopped. Preserve the WSL workspace.' }
    $count=& $wsl @linux docker exec --user lfsowner $Token python3 -I /runtime/idle.py
    if ($LASTEXITCODE -or "$count" -notmatch '^[0-9]+$') { throw 'Cannot inspect SMB handles' }
    if ([long]$count -gt 0) { throw "filesystem busy handles=$count" }
}
try {
    . "$PSScriptRoot\mapping.ps1"
    Add-Type -Path "$PSScriptRoot\Relay.cs"
    $sid=[Security.Principal.WindowsIdentity]::GetCurrent().User.Value
    if ($Reader -ne '-' -and $Reader -eq $Writer) { throw 'A SID cannot hold both SMB roles' }
    $tag=$Token.Substring(4)
    $relay=[LocalRelay]::new($Distro,$User,$Token)
    $credentials=@()
    foreach ($role in 'owner','reader','writer') {
        $who=switch ($role) { owner {$sid} reader {$Reader} writer {$Writer} }
        if ($who -eq '-') { $credentials+='-'; continue }
        $password=[Convert]::ToHexString([Security.Cryptography.RandomNumberGenerator]::GetBytes(24))
        $credentials+=$password
        if ($role -ne 'owner') {
            $grants+=[LocalGrant]::new($Token,$who,"$($relay.Port) $role $password")
        }
    }
    $info=[Diagnostics.ProcessStartInfo]::new($wsl)
    $info.UseShellExecute=$false
    $info.CreateNoWindow=$true
    $info.RedirectStandardInput=$true
    $info.RedirectStandardOutput=$true
    $script=[IO.File]::ReadAllText("$PSScriptRoot\bridge.py")
    foreach ($word in ($linux+@('/usr/bin/python3','-c',$script,$Cli,$Key,'windows_smb_owner',$AclMode,'serve',$Token,$PSScriptRoot))) {
        $info.ArgumentList.Add($word)
    }
    $server=[Diagnostics.Process]::Start($info)
    $sensitive=if ($Fold -eq 'yes') {'no'} else {'yes'}
    foreach($field in (@($tag,$sensitive,$sid,$Reader,$Writer)+$credentials)) {
        $server.StandardInput.Write($field+[char]10)
    }
    $server.StandardInput.Flush()
    $boot=$server.StandardOutput.ReadLineAsync().WaitAsync([TimeSpan]::FromSeconds(16)).GetAwaiter().GetResult()
    if ($boot -cne 'waiting for connections') { throw 'Samba did not start' }
    $events=$server.StandardOutput.ReadToEndAsync()
    $mapping=Mount-Drive $Drive $tag 'owner' $relay.Port $credentials[0]
    $credentials=$password=$field=$null
    $ready=$true
    $invite=if ($grants.Count) { " invite=$sid.$tag" } else {""}
    Send-Line "OK encrypted=yes acl=$AclMode$invite"
    $serverExit=$server.WaitForExitAsync()
    while ($null -ne ($line=[LocalRelay]::ReadCommand($serverExit))) {
        if ($line -eq 'close') { break }
        try {
            if ($line -ne 'idle') { throw 'Unknown SMB owner request' }
            Confirm-Idle
            Send-Line 'OK idle'
        } catch { Send-Line "ERR $($_.Exception.Message)" }
    }
} catch {
    if (!$ready) { Send-Line "ERR $($_.Exception.GetBaseException().Message)" }
    else { $aborted=$true }
} finally {
    $fail=@()
    if ($aborted) { $fail+='server exited before close' }
    foreach ($grant in $grants) {
        try {$grant.Dispose()} catch {$fail+='grant'}
    }
    if ($mapping) {
        try {Remove-SmbMapping -InputObject $mapping -Force -Confirm:$false} catch {$fail+='mapping'}
    }
    if ($relay) {
        try {$relay.Dispose()} catch {$fail+='relay'}
    }
    if ($server) {
        try {
            $server.StandardInput.Close()
            if (!$server.WaitForExit(7000) -or $server.ExitCode -or !$events -or
                !$events.GetAwaiter().GetResult().Contains('server received EOF')) { $fail+='server' }
        } catch {$fail+='server'}
        $server.Dispose()
    }
    if ($ready) {
        if ($fail.Count) {Send-Line "ERR SMB close incomplete $fail"}
        else { Send-Line 'OK closed' }
    }
}
