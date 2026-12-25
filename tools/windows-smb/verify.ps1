#Requires -Version 7.4
param([string]$Distro='Ubuntu',[string]$User='layerfs-dev',
      [string]$Image='lfs-smb-p1:trial',[string]$CliDirectory='',[switch]$Child)
$ErrorActionPreference='Stop'
if (!$Child) {
    $info=[Diagnostics.ProcessStartInfo]::new((Get-Process -Id $PID).Path)
    $info.UseShellExecute=$false
    foreach ($word in @('-NoProfile','-NonInteractive','-File',$PSCommandPath,'-Distro',$Distro,'-User',$User,'-Image',$Image,'-Child')) {
        $info.ArgumentList.Add($word)
    }
    if ($CliDirectory) {
        $info.ArgumentList.Add('-CliDirectory')
        $info.ArgumentList.Add($CliDirectory)
    }
    $test=[Diagnostics.Process]::Start($info)
    if (!$test.WaitForExit(110000)) {
        $test.Kill($true)
        throw 'SMB integration test hung'
    }
    if ($test.ExitCode -eq 2) {exit 2}
    if ($test.ExitCode) { throw 'SMB integration test failed' }
    return
}
$linux=@('-d',$Distro,'-u',$User,'--exec')
$scriptPath=wsl.exe @linux wslpath -a "$PSScriptRoot\fixture.sh"
if ($LASTEXITCODE -or !$scriptPath) { throw 'Cannot locate WSL fixture' }
$name='lfs-smb-'+[guid]::NewGuid().ToString('N').Substring(0,16)
function Invoke-Fixture([string]$Action) {
    wsl.exe @linux timeout 20s bash $scriptPath $Action $name $Image $CliDirectory
    if ($LASTEXITCODE) {throw "Fixture $Action failed ($LASTEXITCODE)"}
}
$differences=[Collections.Generic.List[string]]::new()
function Test-NativeLink([string]$Drive) {
    $original="$Drive\original.txt"
    $alias="$Drive\alias.txt"
    [IO.File]::WriteAllText($original,'single')
    $code=[ProbeFile]::Link($alias,$original)
    Write-Host "CreateHardLinkW $Drive Win32=$code"
    if ($code) {throw "Native link failed $code"}
    $duplicate=[ProbeFile]::Link($alias,$original)
    if ($duplicate -notin 80,183) {throw "Wrong collision result $duplicate"}
    $held=[IO.File]::Open($original,'Open','Read','Read')
    try {
        $status=0
        try {
            $other=[IO.File]::Open($alias,'Open','Write','ReadWrite,Delete')
            $other.Dispose()
        } catch { $status=$_.Exception.GetBaseException().HResult -band 65535 }
        if ($status -ne 32) { $differences.Add("$Drive share denial Win32=$status") }
        Write-Host "Conflict Win32=$duplicate share check Win32=$status"
    } finally { $held.Dispose() }
    $first=[IO.File]::Open($original,'Open','ReadWrite','ReadWrite,Delete')
    try {
        $first.Lock(0,1)
        $secondHandle=[IO.File]::Open($alias,'Open','ReadWrite','ReadWrite,Delete')
        try {
            $status=0
            try { $secondHandle.Lock(0,1) }
            catch { $status=$_.Exception.GetBaseException().HResult -band 65535 }
            if ($status -ne 33) { $differences.Add("$Drive byte lock Win32=$status") }
            Write-Host "Overlapping lock Win32=$status"
        } finally { $secondHandle.Dispose() }
    } finally { $first.Dispose() }
    $names=$null
    $enumerate=[ProbeFile]::Names($original,[ref]$names)
    Write-Host "FindFirstFileNameW result=$enumerate names=$names"
    if ($enumerate -or $names.Count -ne 2) { $differences.Add("$Drive enumeration Win32=$enumerate names=$($names.Count)") }
    [IO.File]::WriteAllText($alias,'linked')
    if ([IO.File]::ReadAllText($original) -cne 'linked') {throw 'Alias divergence'}
    $renamed="$Drive\moved.txt"
    [IO.File]::Move($alias,$renamed)
    if ([IO.File]::Exists($alias) -or [IO.File]::ReadAllText($renamed) -cne 'linked') {throw 'Bad rename'}
    [IO.File]::Move($renamed,$alias)
    $acl=(Get-Acl -LiteralPath $original).Sddl
    if (!$acl -or (Get-Acl -LiteralPath $alias).Sddl -cne $acl) {throw 'Different ACLs'}
    $fixed="$Drive\locked.txt"
    $second="$Drive\second.txt"
    [IO.File]::WriteAllText($fixed,'protected')
    if ([ProbeFile]::Link($second,$fixed)) {throw 'Second link failed'}
    [IO.File]::SetAttributes($fixed,'ReadOnly')
    $denied=0
    try {
        $other=[IO.File]::Open($second,'Open','Write','ReadWrite,Delete')
        $other.Dispose()
    } catch { $denied=$_.Exception.GetBaseException().HResult -band 65535 }
    if ($denied -ne 5) { $differences.Add("$Drive read-only open Win32=$denied") }
    Write-Host "Descriptor equal, read-only alias open Win32=$denied"
    $a=[ProbeFile]::Query($original)
    $b=[ProbeFile]::Query($alias)
    Write-Host "IDs $($a.Id) $($b.Id) link counts $($a.Links) $($b.Links)"
    if ($a.Id -eq 0 -or $a.Id -ne $b.Id -or $a.Volume -ne $b.Volume) {throw 'Mismatched file identity'}
    $x=[ProbeFile]::StandardLinks($original)
    $y=[ProbeFile]::StandardLinks($alias)
    Write-Host "FileStandardInfo links $x $y"
    if ($a.Links -ne 2 -or $b.Links -ne 2) { $differences.Add("$Drive by-handle counts $($a.Links),$($b.Links)") }
    if ($x -ne 2 -or $y -ne 2) { $differences.Add("$Drive standard counts $x,$y") }
}
if (!(Get-Command New-SmbMapping).Parameters.ContainsKey('TcpPort')) {throw 'SMB alternate ports required'}
if (@(Get-SmbConnection | Where-Object ServerName -eq '127.0.0.1').Count -or
    @(Get-SmbMapping | Where-Object RemotePath -like '\\127.0.0.1\*').Count) {
    throw 'Refusing to share a pre-existing loopback SMB connection'
}
if ([IO.DriveInfo]::GetDrives().Name -match '^[RS]:\\') {throw 'R: and S: must be unused'}
Add-Type -Path "$PSScriptRoot\ProbePipe.cs"
Add-Type -Path "$PSScriptRoot\ProbeFile.cs"
$mounted=$false
$server=$null
$pipe=$null
$mappings=@()
function Close-Probe {
    # Take ownership once, even if one of the teardown calls fails.
    $current=$script:mappings
    $script:mappings=@()
    $relay=$script:pipe
    $script:pipe=$null
    $owner=$script:server
    $script:server=$null
    $problems=[Collections.Generic.List[string]]::new()
    foreach ($mapping in $current) {
        try { Remove-SmbMapping -InputObject $mapping -Force -Confirm:$false }
        catch { $problems.Add($_.Exception.Message) }
    }
    if ($relay) {
        try { $relay.Dispose() } catch { $problems.Add($_.Exception.Message) }
    }
    if ($owner) {
        try {
            $owner.StandardInput.Close()
            if (!$owner.WaitForExit(6000)) {throw 'Samba did not exit'}
            if ($script:log) {
                $messages=$script:log.GetAwaiter().GetResult()
                if (!$messages.Contains('server received EOF')) {throw "Samba shutdown unconfirmed ($($owner.ExitCode))"}
                if ($messages.Contains('PANIC')) {throw 'Samba panic'}
                $levels=[regex]::Matches($messages,'level=(\d+)')
                $queries=@($levels | ForEach-Object { $_.Groups[1].Value } | Sort-Object -Unique)
                if ($queries) { Write-Host "Observed Samba query levels $queries" }
            }
            if ($owner.ExitCode) { throw "Samba exited $($owner.ExitCode)" }
        } catch { $problems.Add($_.Exception.Message) }
        finally { $owner.Dispose(); $script:log=$null }
    }
    if ($problems.Count) {throw ($problems -join ', ')}
}
function Start-Probe([string[]]$Shares) {
    $secret=[Convert]::ToHexString([Security.Cryptography.RandomNumberGenerator]::GetBytes(24))
    $credential=[PSCredential]::new('LFSPROBE\fixture',(ConvertTo-SecureString $secret -AsPlainText -Force))
    $info=[Diagnostics.ProcessStartInfo]::new('wsl.exe')
    $info.UseShellExecute=$false
    $info.CreateNoWindow=$true
    $info.RedirectStandardInput=$true
    $info.RedirectStandardOutput=$true
    foreach($word in ($linux+@('bash',$scriptPath,'serve',$name,$Image,$CliDirectory))) { $info.ArgumentList.Add($word) }
    $script:server=[Diagnostics.Process]::Start($info)
    $script:log=$null
    $server.StandardInput.Write($secret+"`n")
    $server.StandardInput.Flush()
    $secret=$null
    $ready=$false
    $timer=[Diagnostics.Stopwatch]::StartNew()
    while($timer.ElapsedMilliseconds -lt 12000) {
        $line=$server.StandardOutput.ReadLineAsync().WaitAsync([TimeSpan]::FromSeconds(12)).GetAwaiter().GetResult()
        if ($null -eq $line) {break}
        if ($line -match 'error|denied|PANIC') {Write-Warning $line}
        if ($line -match 'waiting for connections') { $ready=$true; break }
    }
    if (!$ready) {throw 'SMB server did not become ready'}
    $script:log=$server.StandardOutput.ReadToEndAsync()
    $script:pipe=[ProbePipe]::new($Distro,$User,$name)
    Write-Host "SMB3 loopback port $($pipe.Port)"
    foreach ($share in $Shares) {
        $drive=if ($share -eq 'control') {'R:'} else {'S:'}
        $script:mappings+=New-SmbMapping -LocalPath $drive -RemotePath "\\127.0.0.1\$share" -TcpPort $pipe.Port -Persistent $false -Credential $credential -RequirePrivacy $true -RequireIntegrity $true
        $connection=Get-SmbConnection | Where-Object { $_.ServerName -eq '127.0.0.1' -and $_.ShareName -eq $share }
        Write-Host "$share dialect=$($connection.Dialect) encrypted=$($connection.Encrypted)"
        if (@($connection).Count -ne 1 -or !$connection.Encrypted -or $connection.Dialect -notlike '3.*') {throw 'SMB encryption missing'}
    }
}
. "$PSScriptRoot\msbuild.ps1"
try {
    $ntfs=[IO.Directory]::CreateTempSubdirectory('layerfs-ntfs-').FullName
    try {
        Test-NativeLink $ntfs
        if ($differences.Count) {throw "NTFS control failed $differences"}
    } finally {
        foreach ($file in 'original.txt','alias.txt','locked.txt','second.txt') {
            $path=Join-Path $ntfs $file
            if ([IO.File]::Exists($path)) {
                [IO.File]::SetAttributes($path,'Normal')
                [IO.File]::Delete($path)
            }
        }
        [IO.Directory]::Delete($ntfs)
    }
    Invoke-Fixture init
    Invoke-Fixture mount
    $mounted=$true
    Start-Probe @('control','workspace')
    Test-NativeLink R:
    Test-NativeLink S:
    if ([ProbeFile]::Link('S:\kept.txt','S:\seed.txt')) {throw 'Link to committed file failed'}
    [IO.File]::Delete('S:\seed.txt')
    if ([IO.File]::ReadAllText('S:\kept.txt') -cne 'base') { throw 'Unlink lost committed data' }
    $products=Invoke-TestBuild S:
    Close-Probe
    Invoke-Fixture check
    Invoke-Fixture commit
    Invoke-Fixture unmount
    $mounted=$false
    Invoke-Fixture mount
    $mounted=$true
    Invoke-Fixture check
    Start-Probe @('workspace')
    $one=[ProbeFile]::Query('S:\original.txt')
    $two=[ProbeFile]::Query('S:\alias.txt')
    if (!$one.Id -or $one.Id -ne $two.Id -or $one.Volume -ne $two.Volume -or
        [IO.File]::ReadAllText('S:\alias.txt') -cne 'linked') {throw 'Lost hard link on reconnect'}
    if (!([IO.File]::GetAttributes('S:\second.txt') -band [IO.FileAttributes]::ReadOnly)) {
        throw 'Lost read-only flag on reconnect'
    }
    if (Compare-Object $products (Get-Products S: second)) {throw 'Products changed on remount'}
    Close-Probe
    Invoke-Fixture unmount
    $mounted=$false
    Invoke-Fixture verify
    Write-Host 'PASS native links, shared writes, MSBuild, commit, reconnect and product hashes'
    if ($differences.Count) {
        foreach ($difference in $differences) {Write-Warning "FAIL $difference"}
        exit 2
    }
    Write-Host 'PASS all selected Windows metadata checks'
} finally {
    try { Close-Probe } finally {
        if ($mounted) { Invoke-Fixture discard }
    }
}
