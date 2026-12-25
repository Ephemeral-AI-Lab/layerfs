#Requires -Version 7.4
# Run after build.ps1 -Cli with a free drive. This fixture never uses a real home.
param([ValidatePattern('^[A-Z]:$')][string]$Drive='R:',[switch]$NetworkVolume)
$ErrorActionPreference='Stop'
$PSNativeCommandUseErrorActionPreference=$false
$exe=(Resolve-Path "$PSScriptRoot\..\..\..\target\release\layerfs.exe").Path
$root=[IO.Directory]::CreateTempSubdirectory('layerfs-ready-error-').FullName
$env:LAYERFS_ROOT=$root
$env:LAYERFS_CALLER='verify-ready-error'
$homeDir="$root\LayerFS-native"
$endpoint="$homeDir\mount-failed.endpoint"
function Require([bool]$ok,[string]$why) {
    if (!$ok) { throw $why }
}
function Run-Layer {
    $output=& $exe @args
    if ($LASTEXITCODE) { throw "Failed $args" }
    ($output | ConvertFrom-Json).result
}
function Assert-Refused([string]$reason,[string[]]$words) {
    $output=& $exe @words 2>&1
    Require ($LASTEXITCODE -eq 125 -and "$output" -match $reason) "Missing refusal $reason"
}
Write-Host "Fixture $root"
Require (![IO.Directory]::Exists("$Drive\")) 'Drive in use'
$source=[IO.Directory]::CreateDirectory("$root\source").FullName
[IO.File]::WriteAllText("$source\base",'original')
$null=Run-Layer store create lab
$null=Run-Layer project init lab/tasks $source
$options=@('--ignore-case')
if ($NetworkVolume) { $options+='--network-volume' }
$active=$null
try {
    $answer=Run-Layer workspace mount lab/tasks work --host --name failed --path $Drive @options
    $active='host:failed'
    Require ($answer -match 'pid=(\d+)') 'Missing host PID'
    $owner=[Diagnostics.Process]::GetProcessById([int]$Matches[1])
    Require ($owner.MainModule.FileName -eq $exe) 'Wrong host executable'
    [IO.File]::WriteAllText("$Drive\base",'changed')
    [IO.File]::WriteAllText("$Drive\pending",'retained')
    $null=Run-Layer workspace hardlink $active pending alias
    $state=Run-Layer workspace status $active
    Require ($state -match 'dirty_inodes=[1-9]') 'Missing pending writes'
    $prior=[IO.File]::ReadAllLines($endpoint)
    $owner.Kill()
    Require ($owner.WaitForExit(8000)) 'First host did not exit'
    $active=$null

    # Break the launcher's readiness pipe. The replacement host has already
    # imported dirty rows and attached the drive when its readiness write fails.
    $start=[Diagnostics.ProcessStartInfo]::new($exe)
    $start.UseShellExecute=$false
    $start.CreateNoWindow=$true
    $start.RedirectStandardOutput=$true
    $start.RedirectStandardError=$true
    foreach ($word in @('__winfsp-host',$prior[2],'lab/tasks','work','failed',$Drive,$prior[3])) {
        $start.ArgumentList.Add($word)
    }
    $child=[Diagnostics.Process]::Start($start)
    $child.StandardOutput.Dispose()
    if (!$child.WaitForExit(15000)) {
        $child.Kill($true)
        throw 'Broken readiness pipe did not stop the host'
    }
    Require ($child.ExitCode -eq 125) "Expected a host error without a panic, got $($child.ExitCode)"
    Require (![IO.Directory]::Exists("$Drive\")) 'Drive still attached'
    Require ([IO.File]::Exists($endpoint)) 'Attached failure removed the registration'
    $current=[IO.File]::ReadAllLines($endpoint)
    Require ($current[3] -ne $prior[3] -and $current[2] -ceq $prior[2]) 'Wrong replacement registration'
    $old="$homeDir\overlay-$($current[3])"
    Require ([IO.File]::Exists("$old\1.sqlite")) 'Attached failure unlinked the Workspace'
    Require ((Get-Item -LiteralPath "$old\owner.lock").Length -eq 128) 'Host invalidated the recovery record'
    Assert-Refused 'already in use' @('workspace','mount','lab/tasks','work','--host','--name','failed','--path',$Drive)

    $null=Run-Layer workspace mount lab/tasks work --host --name control --path $Drive
    $active='host:control'
    Require ([IO.File]::ReadAllText("$Drive\base") -ceq 'original') 'Failure implicitly committed edits'
    Require (![IO.File]::Exists("$Drive\pending")) 'Pending file reached the Branch'
    $null=Run-Layer workspace unmount $active
    $active=$null

    $result=Run-Layer workspace recover host:failed --pending
    $active='host:failed'
    Require ($result.Contains('restored uncommitted overlay')) 'Pending recovery failed'
    Assert-Refused 'lease unavailable' @('workspace','recover',$active,'--pending')
    Assert-Refused 'uncommitted' @('workspace','unmount',$active)
    Require ([IO.File]::ReadAllText("$Drive\BASE") -ceq 'changed') 'Overwrite or case mode lost'
    Require ([IO.File]::ReadAllText("$Drive\alias") -ceq 'retained') 'Pending alias lost'
    [IO.File]::WriteAllText("$Drive\alias",'published')
    $null=Run-Layer workspace commit $active -m 'Publish explicitly recovered data'
    $live=[IO.File]::ReadAllLines($endpoint)[3]
    $null=Run-Layer workspace unmount $active
    $active=$null
    Require (![IO.File]::Exists($endpoint) -and ![IO.Directory]::Exists("$homeDir\overlay-$live")) 'Clean unmount leaked live state'
    Require ([IO.File]::Exists("$old\1.sqlite")) 'Abandoned data deleted'
    $null=Run-Layer workspace mount lab/tasks work --host --name failed --path $Drive
    $active='host:failed'
    Require ([IO.File]::ReadAllText("$Drive\pending") -ceq 'published') 'Link identity or Commit lost'
    [IO.File]::WriteAllText("$Drive\discard",'throwaway')
    $live=[IO.File]::ReadAllLines($endpoint)[3]
    $null=Run-Layer workspace unmount $active --discard
    $active=$null
    Require (![IO.File]::Exists($endpoint) -and ![IO.Directory]::Exists("$homeDir\overlay-$live")) 'Discard leaked live state'
    Write-Host "PASS attached error, pending recovery, Commit and discard (network=$NetworkVolume)"
} finally {
    if ($active) { & $exe workspace unmount $active --force --discard }
}
