#Requires -Version 7.4
# Run after build.ps1 -Cli with a free drive. This fixture never uses a real home.
param([ValidatePattern('^[A-Z]:$')][string]$Drive='R:',[switch]$NetworkVolume)
$ErrorActionPreference='Stop'
$PSNativeCommandUseErrorActionPreference=$false
$exe=(Resolve-Path "$PSScriptRoot\..\..\..\target\release\layerfs.exe").Path
$daemon=(Resolve-Path -LiteralPath (Join-Path (Split-Path -Parent $exe) "layerfs-daemon.exe")).Path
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
# Refusing a Branch releases its fresh template and leaves the name free.
Assert-Refused 'NoSuchBranch' @('workspace','mount','lab/tasks','missing','--host','--name','failed','--path',$Drive)
Require (!(Test-Path -LiteralPath $endpoint) -and !(Get-ChildItem $homeDir -Filter 'overlay-*')) 'Bind leaked state'
if (!$NetworkVolume) {
    # The private directory fits MAX_PATH but the template name needs
    # 261 characters. Long-path-capable SQLite builds may also succeed.
    $savedRoot=$env:LAYERFS_ROOT
    $nameLength=158-$root.Length-1
    Require ($nameLength -gt 0) 'Use a shorter temporary directory for the long-path check'
    $env:LAYERFS_ROOT=[IO.Directory]::CreateDirectory((Join-Path $root ('a' * $nameLength))).FullName
    try {
        $null=Run-Layer store create probe
        $null=Run-Layer project init probe/app $source
        $observed=& $exe workspace mount probe/app work --host --name owner --path $Drive 2>&1
        if (!$LASTEXITCODE) {
            $null=Run-Layer workspace unmount host:owner
        } else {
            Require ($LASTEXITCODE -eq 125 -and "$observed" -match 'CannotOpen') "Unexpected owner failure $observed"
        }
        $native="$env:LAYERFS_ROOT\LayerFS-native"
        Require (!(Get-ChildItem $native -Filter 'overlay-*') -and !(Get-ChildItem $native -Filter '*.endpoint')) 'Owner startup leaked state'
        Write-Host 'PASS long-path owner cleanup'
    } finally {
        $env:LAYERFS_ROOT=$savedRoot
    }
}
$options=@('--ignore-case')
if ($NetworkVolume) { $options+='--network-volume' }
$active=$null
try {
    $answer=Run-Layer workspace mount lab/tasks work --host --name failed --path $Drive @options
    $active='host:failed'
    Require ($answer -match 'pid=(\d+)') 'Missing host PID'
    $owner=[Diagnostics.Process]::GetProcessById([int]$Matches[1])
    Require ($owner.MainModule.FileName -eq $daemon) 'Wrong host executable'
    [IO.File]::WriteAllText("$Drive\base",'changed')
    [IO.File]::WriteAllText("$Drive\pending",'retained')
    $null=Run-Layer workspace hardlink $active pending alias
    $state=Run-Layer workspace status $active
    Require ($state -match 'dirty_inodes=[1-9]') 'Missing pending writes'
    $prior=[IO.File]::ReadAllLines($endpoint)
    $owner.Kill()
    Require ($owner.WaitForExit(8000)) 'First host did not exit'
    $active=$null

    # A reader denying delete prevents publication, even though validation,
    # import and writing both private records can complete.
    $origin=[IO.File]::ReadAllBytes($endpoint)
    $original="$homeDir\overlay-$($prior[3])"
    $kept=(Get-FileHash "$original\1.sqlite").Hash
    $leaseHash=(Get-FileHash "$original\owner.lock").Hash
    $held=[IO.File]::Open($endpoint,'Open','Read','Read')
    try {
        Assert-Refused 'os error 32|os error 5' @('workspace','recover','host:failed','--pending')
    } finally {
        $held.Dispose()
    }
    Require ([Linq.Enumerable]::SequenceEqual[byte]($origin,[IO.File]::ReadAllBytes($endpoint))) 'Replacement failure changed the registration'
    Require ((Get-FileHash "$original\1.sqlite").Hash -ceq $kept -and
        (Get-FileHash "$original\owner.lock").Hash -ceq $leaseHash) 'Replacement failure changed pending state'
    Require ([IO.Directory]::GetDirectories($homeDir,'overlay-*').Count -eq 1 -and
        [IO.Directory]::GetFiles($original,'*.endpoint').Count -eq 0) 'Failed replacement left a staged overlay or archive'
    Require (![IO.Directory]::Exists("$Drive\")) 'Replacement failure attached a drive'

    if (!$NetworkVolume) {
        # Permit the point check, deny the actual directory creation by WinFsp.
        $blocked=[IO.Directory]::CreateDirectory("$root\blocked")
        $user=[Security.Principal.WindowsIdentity]::GetCurrent().User
        $acl=[IO.FileSystemAclExtensions]::GetAccessControl($blocked)
        $rule=[Security.AccessControl.FileSystemAccessRule]::new($user,'CreateDirectories','Deny')
        $acl.AddAccessRule($rule)
        [IO.FileSystemAclExtensions]::SetAccessControl($blocked,$acl)
        try {
            Assert-Refused 'WinFsp start: NTSTATUS' @('workspace','recover','host:failed','--pending','--path',"$blocked\refuse")
        } finally {
            $acl.RemoveAccessRuleSpecific($rule)
            [IO.FileSystemAclExtensions]::SetAccessControl($blocked,$acl)
        }
        Require (![IO.Directory]::Exists("$blocked\refuse")) 'Failed mount left the directory attached'
        Require ([IO.File]::Exists($endpoint)) 'Mount failure lost the pending registration'
        $archive=[IO.Directory]::GetFiles($original,'abandoned-*.endpoint')
        Require ($archive.Count -eq 1 -and [Linq.Enumerable]::SequenceEqual[byte]($origin,[IO.File]::ReadAllBytes($archive[0]))) 'Original endpoint was not archived intact'
        $prior=[IO.File]::ReadAllLines($endpoint)
        Require ($prior[6] -ceq "$blocked\refuse" -and (Get-Item "$homeDir\overlay-$($prior[3])\owner.lock").Length -eq 128) 'Failed attachment left no usable replacement'
    }

    # Break the launcher's readiness pipe. The replacement host has already
    # imported dirty rows and attached the drive when its readiness write fails.
    # Encode just this test's private SQLite setup. Close stdout first
    # so readiness fails deterministically, even with a fast machine.
    $auth=[IO.File]::ReadAllBytes("$homeDir\store-lab\authority")
    Require ($auth.Length -eq 64) 'Unexpected SQLite authority'
    $locator=[Text.Encoding]::UTF8.GetBytes("$homeDir\store-lab\store.sqlite")
    $wire=[IO.MemoryStream]::new()
    $wire.Write([Text.Encoding]::ASCII.GetBytes('LFSWIN01'))
    $wire.WriteByte(0)
    $wire.WriteByte($locator.Length -shr 8)
    $wire.WriteByte($locator.Length -band 255)
    $wire.Write($locator)
    $wire.Write([byte[]]@(0,0,32))
    $wire.Write($auth)
    $start=[Diagnostics.ProcessStartInfo]::new($daemon)
    $start.RedirectStandardInput=$true
    $start.StandardInputEncoding=[Text.UTF8Encoding]::new($false)
    $start.UseShellExecute=$false
    $start.CreateNoWindow=$true
    $start.RedirectStandardOutput=$true
    $start.RedirectStandardError=$true
    foreach ($word in @('--winfsp-v1',$homeDir,$prior[2],'lab/tasks','work','failed',$Drive,'--pending',$prior[3])) {
        $start.ArgumentList.Add($word)
    }
    $child=[Diagnostics.Process]::Start($start)
    $hello=$child.StandardOutput.ReadLineAsync()
    if (!$hello.Wait(6000)) { $child.Kill($true); throw 'No daemon greeting within 6 seconds' }
    Require ($hello.Result -cmatch '^LFS-WINFSP/1 ') 'No native daemon greeting'
    $child.StandardOutput.Dispose()
    $child.StandardInput.BaseStream.Write($wire.ToArray())
    $child.StandardInput.Close()
    $wire.Dispose()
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
