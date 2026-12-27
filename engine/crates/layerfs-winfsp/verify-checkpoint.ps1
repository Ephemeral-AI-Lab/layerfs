#Requires -Version 7.4
param([ValidatePattern('^[A-Z]:$')][string]$Drive='R:', [switch]$NetworkVolume, [switch]$Automatic, [switch]$Child)
$ErrorActionPreference='Stop'
$PSNativeCommandUseErrorActionPreference=$false
if (!$Child) {
    $start=[Diagnostics.ProcessStartInfo]::new((Get-Process -Id $PID).Path)
    $start.UseShellExecute=$false
    $start.CreateNoWindow=$true
    foreach ($arg in @('-NoProfile','-NonInteractive','-File',$PSCommandPath,'-Drive',$Drive,'-Child')) {
        $start.ArgumentList.Add($arg)
    }
    if ($NetworkVolume) { $start.ArgumentList.Add('-NetworkVolume') }
    if ($Automatic) { $start.ArgumentList.Add('-Automatic') }
    $process=[Diagnostics.Process]::Start($start)
    if (!$process.WaitForExit(110000)) { $process.Kill($true); throw 'checkpoint test hung' }
    if ($process.ExitCode) { throw 'checkpoint verification failed' }
    return
}

$exe=(Resolve-Path "$PSScriptRoot\..\..\..\target\release\layerfs.exe").Path
$daemon=(Resolve-Path -LiteralPath (Join-Path (Split-Path -Parent $exe) "layerfs-daemon.exe")).Path
$env:LAYERFS_CALLER='verify-checkpoint'
$env:LAYERFS_ROOT=[IO.Directory]::CreateTempSubdirectory('layerfs-checkpoint-').FullName
$source=[IO.Directory]::CreateDirectory("$env:LAYERFS_ROOT\source").FullName
$homeDir="$env:LAYERFS_ROOT\LayerFS-native"
$mode=@('--ignore-case')
if ($NetworkVolume) { $mode+='--network-volume' }
function Must($ok,[string]$reason) { if (!$ok) { throw $reason } }
function Call {
    $output=& $exe @args 2>&1
    if ($LASTEXITCODE) { throw "failed $args ($LASTEXITCODE) $output" }
    ($output | ConvertFrom-Json).result
}
function Refused([string]$why) {
    $output=& $exe @args 2>&1
    Must ($LASTEXITCODE -eq 125 -and "$output" -match $why) "expected rejection $why, got $output ($LASTEXITCODE)"
}
function Assert-Contents {
    $disk=[IO.DriveInfo]::new($Drive)
    Must (($disk.DriveType -eq 'Network') -eq [bool]$NetworkVolume) 'wrong presentation'
    Must ([IO.File]::ReadAllText("$Drive\RENAMED") -ceq 'initial') 'rename or case mode lost'
    Must (![IO.File]::Exists("$Drive\initial") -and ![IO.File]::Exists("$Drive\removed")) 'deletion lost'
    Must (![IO.File]::Exists("$Drive\after-save")) 'later mutation crossed frontier'
    Must ([IO.Directory]::GetFiles("$Drive\many").Length -eq 260) 'entry count'
    foreach ($n in 0..259) { Must ([IO.File]::ReadAllText("$Drive\many\$n") -ceq "$n") "row $n" }
    Must ((Get-FileHash "$Drive\alias").Hash -ceq $expected) 'payload or truncation changed'
    Must ((Get-FileHash "$Drive\pending").Hash -ceq $expected) 'hardlink target changed'
    Must ((Get-Acl "$Drive\alias").Sddl -ceq $sd) 'saved DACL lost'
    Must (([IO.File]::GetAttributes("$Drive\alias") -band 2) -eq 2) 'hidden flag lost'
}

Must (![IO.Directory]::Exists("$Drive\")) "occupied $Drive"
Write-Host "Fixture $env:LAYERFS_ROOT"
$active=$null
try {
    [IO.File]::WriteAllText("$source\initial",'initial')
    [IO.File]::WriteAllText("$source\removed",'base')
    $null=Call store create local
    $null=Call project init local/demo $source
    if ($Automatic) {
        function Wait-Checkpoint([string]$Previous, [switch]$Failed) {
            $until=[Diagnostics.Stopwatch]::StartNew()
            while ($until.Elapsed.TotalSeconds -lt 12) {
                Start-Sleep -Milliseconds 120
                $state=Call workspace status $active
                if ($state -match ' auto_state=failed ') {
                    Must $Failed "timer failed $state"
                    return $state
                }
                if (!$Failed -and $state -cmatch " auto_checkpoint=($slot-[a-f0-9]{32}) auto_revision=(\d+)" -and
                    $Matches[1] -cne $Previous) {
                    $id=$Matches[1]
                    $revision=$Matches[2]
                    if ($state -match " revision=$revision ") { return $id }
                }
            }
            throw "checkpoint deadline $state"
        }
        foreach ($bad in @('0','1.5','-1','4294967296')) {
            $out=& $exe workspace mount local/demo work --host --name invalid --path $Drive --auto-checkpoint $bad 2>&1
            Must ($LASTEXITCODE -eq 2 -and "$out" -match 'auto-checkpoint') "invalid interval $bad accepted"
        }
        $out=& $exe workspace mount local/demo work --host --backend smb --path $Drive --auto-checkpoint 1 2>&1
        Must ($LASTEXITCODE -eq 2 -and "$out" -match 'requires WinFsp') 'unexpected SMB timer'
        $mounted=Call workspace mount local/demo work --host --path $Drive --name origin --auto-checkpoint 1 @mode
        $active='host:origin'
        Must ($mounted -cmatch 'pid=(\d+) auto_slot=(auto-[0-9a-f]{32}) auto_seconds=1 auto_state=enabled') $mounted
        $owner=[Diagnostics.Process]::GetProcessById([int]$Matches[1])
        $slot=$Matches[2]
        $null=$owner.Handle
        Must ($owner.MainModule.FileName -ieq $daemon) 'unexpected filesystem owner'
        $artifact="$homeDir\checkpoint-$slot.lfc"
        Start-Sleep -Milliseconds 1220
        Must (!(Test-Path -LiteralPath $artifact)) 'clean mount exported'
        $held=[IO.File]::Create("$Drive\pending")
        try {
            $held.WriteByte(70)
            Start-Sleep -Milliseconds 1420
            Must (!(Test-Path -LiteralPath $artifact)) 'open writer exported'
            Refused 'busy' workspace checkpoint $active
        } finally { $held.Dispose() }
        $first=Wait-Checkpoint ''
        $saved=(Get-FileHash $artifact).Hash
        Start-Sleep -Milliseconds 1300
        Must ((Call workspace status $active) -cmatch "auto_checkpoint=$first ") 'unchanged revision rotated'
        Must ((Get-FileHash $artifact).Hash -ceq $saved) 'unchanged artifact rewritten'
        $manual=Call workspace checkpoint $active
        Must ($manual -cmatch '^checkpoint ([0-9a-f]{32})$') $manual
        $manualId=$Matches[1]
        $separate="$homeDir\checkpoint-$manualId.lfc"
        $manualHash=(Get-FileHash $separate).Hash
        [IO.File]::Move("$Drive\initial","$Drive\renamed")
        $null=Call workspace hardlink $active pending alias
        [IO.File]::WriteAllText("$Drive\alias","second")
        [IO.File]::Delete("$Drive\removed")
        $second=Wait-Checkpoint $first
        $saved=(Get-FileHash $artifact).Hash
        Must (@(Get-ChildItem $homeDir -Filter 'checkpoint-auto-*.lfc').Count -eq 1) 'unbounded rotation'
        $lock=[IO.File]::Open($artifact,'Open','Read','Read')
        try {
            [IO.File]::WriteAllText("$Drive\pending","newer")
            $failed=Wait-Checkpoint $second -Failed
            Must ($failed -cmatch "auto_checkpoint=$second .*auto_state=failed auto_error=.+") $failed
        } finally { $lock.Dispose() }
        Start-Sleep -Milliseconds 1310
        Must ((Call workspace status $active) -ceq $failed) 'failure was replayed'
        Must ((Get-FileHash $artifact).Hash -ceq $saved) 'last successful receipt lost'
        Must ((Get-FileHash $separate).Hash -ceq $manualHash) 'manual receipt changed'
        $owner.Kill()
        Must ($owner.WaitForExit(5000)) 'owner did not exit'
        $owner.Dispose()
        $active=$null
        $timer=[Diagnostics.Stopwatch]::StartNew()
        while ([IO.Directory]::Exists("$Drive\") -and $timer.Elapsed.TotalSeconds -lt 5) {Start-Sleep -Milliseconds 100}
        Must (![IO.Directory]::Exists("$Drive\")) 'drive did not detach'
        Refused 'id mismatch' workspace recover host:stale --checkpoint $first --path $Drive
        Refused 'lowercase' workspace recover host:bad --checkpoint "$slot-x" --path $Drive
        $null=Call workspace recover host:manual --checkpoint $manualId --path $Drive
        $active='host:manual'
        Must ([IO.File]::ReadAllText("$Drive\pending") -ceq 'F') 'manual version lost'
        $null=Call workspace unmount $active --discard
        $active=$null
        foreach ($wanted in @($second,$slot)) {
            $name=if ($wanted -ceq $slot) {'latest'}else{'exact'}
            $null=Call workspace recover "host:$name" --checkpoint $wanted --path $Drive
            $active="host:$name"
            Must ((Call workspace status $active) -notmatch 'auto_') 'restore armed a timer'
            Must ([IO.File]::ReadAllText("$Drive\ALIAS") -ceq 'second') 'wrong auto version'
            Must ([IO.File]::ReadAllText("$Drive\renamed") -ceq 'initial') 'lost rename'
            Must (![IO.File]::Exists("$Drive\removed")) 'lost deletion'
            [IO.File]::AppendAllText("$Drive\alias",'-edited')
            Must ([IO.File]::ReadAllText("$Drive\pending") -ceq 'second-edited') 'link broken'
            if ($wanted -ceq $second) {
                $null=Call workspace unmount $active --discard
                $active=$null
            }
        }
        $null=Call workspace commit $active -m 'Publish restored automatic checkpoint'
        $null=Call workspace unmount $active
        $active=$null
        Refused 'base changed' workspace recover host:obsolete --checkpoint $slot --path $Drive
        $null=Call workspace mount local/demo work --host --path $Drive --name regular @mode
        $active='host:regular'
        Must ([IO.File]::ReadAllText("$Drive\pending") -ceq 'second-edited') 'publication missing'
        Must ((Call workspace status $active) -notmatch 'auto_') 'default mount armed a timer'
        $null=Call workspace unmount $active
        $active=$null
        Write-Host "PASS automatic checkpoint, busy, rotation, failed replace, process crash, manual and automatic restore, publish and remount network=$NetworkVolume"
        return
    }
    $null=Call workspace mount local/demo work --host --path $Drive --name origin @mode
    $active='host:origin'
    [IO.File]::Move("$Drive\initial","$Drive\renamed")
    [IO.File]::Delete("$Drive\removed")
    $null=[IO.Directory]::CreateDirectory("$Drive\many")
    foreach ($n in 0..259) { [IO.File]::WriteAllText("$Drive\many\$n","$n") }
    $blob=[byte[]]::new(1500033)
    [Random]::new(1217).NextBytes($blob)
    $held=[IO.File]::Create("$Drive\pending")
    try {
        $held.Write($blob,0,$blob.Length)
        $held.SetLength(1100029)
        $held.SetLength(1333001)
        Refused 'busy' workspace checkpoint $active
    } finally { $held.Dispose() }
    Must (!(Get-ChildItem $homeDir -Filter '*.lfc')) 'busy exported a file'
    $null=Call workspace hardlink $active pending alias
    $acl=Get-Acl "$Drive\pending"
    $acl.SetAccessRuleProtection($true,$false)
    $acl.SetAccessRule([Security.AccessControl.FileSystemAccessRule]::new([Security.Principal.WindowsIdentity]::GetCurrent().User,'FullControl','Allow'))
    [IO.FileSystemAclExtensions]::SetAccessControl([IO.FileInfo]::new("$Drive\pending"),$acl)
    $sd=(Get-Acl "$Drive\pending").Sddl
    [IO.File]::SetAttributes("$Drive\pending",'Hidden')
    $expected=(Get-FileHash "$Drive\pending").Hash
    $before=Call workspace status $active
    $receipt=Call workspace checkpoint $active
    if ($receipt -cnotmatch '^checkpoint ([a-f0-9]{32})$') { throw "missing receipt $receipt" }
    $token=$Matches[1]
    $artifact="$homeDir\checkpoint-$token.lfc"
    Must ((Call workspace status $active) -ceq $before) 'checkpoint moved revision'
    Refused 'fresh explicit' workspace recover $active --checkpoint $token --path $Drive
    Refused 'lowercase' workspace recover host:fresh --checkpoint '../unsafe' --path $Drive
    $null=Call workspace status $active
    [IO.File]::WriteAllText("$Drive\after-save",'newer')
    $null=Call workspace unmount $active --discard
    $active=$null

    $null=Call workspace mount local/demo work --host --path $Drive --name control
    $active='host:control'
    Must ([IO.File]::ReadAllText("$Drive\removed") -ceq 'base' -and ![IO.File]::Exists("$Drive\pending")) 'implicit Commit'
    $null=Call workspace unmount $active
    $active=$null

    $bad=& $exe workspace recover host:fresh --checkpoint $token --pending --path $Drive 2>&1
    Must ($LASTEXITCODE -eq 2 -and "$bad" -match 'workspace recover') 'ambiguous recovery allowed'
    $bad=& $exe workspace recover host:fresh --checkpoint $token 2>&1
    Must ($LASTEXITCODE -eq 2 -and "$bad" -match 'requires --path') 'missing path allowed'
    $extra="$homeDir\extra-hardlink"
    $null=New-Item -ItemType HardLink -Path $extra -Target $artifact
    try {
        Refused 'invalid overlay file' workspace recover host:fresh --checkpoint $token --path $Drive
    } finally { [IO.File]::Delete($extra) }
    $null=Call store create second
    $authority="$homeDir\store-local\authority"
    $original=[IO.File]::ReadAllBytes($authority)
    try {
        [IO.File]::Copy("$homeDir\store-second\authority",$authority,$true)
        Refused 'authentication failed' workspace recover host:fresh --checkpoint $token --path $Drive
    } finally { [IO.File]::WriteAllBytes($authority,$original) }
    $copy=if ($token -ceq ('f'*32)) { 'a'*32 } else { 'f'*32 }
    [IO.File]::Copy($artifact,"$homeDir\checkpoint-$copy.lfc")
    Refused 'id mismatch' workspace recover host:fresh --checkpoint $copy --path $Drive
    $raw=[IO.File]::ReadAllBytes($artifact)
    Must ([Text.Encoding]::ASCII.GetString($raw,0,8) -ceq 'LFSWCP01') 'unknown checkpoint version'
    $unknown=[byte[]]$raw.Clone()
    $unknown[7]=[byte][char]'2'
    [IO.File]::WriteAllBytes($artifact,$unknown)
    Refused 'invalid Windows checkpoint' workspace recover host:fresh --checkpoint $token --path $Drive
    $raw[70000]=$raw[70000] -bxor 32
    [IO.File]::WriteAllBytes($artifact,$raw)
    Refused 'authentication failed' workspace recover host:fresh --checkpoint $token --path $Drive
    $raw[70000]=$raw[70000] -bxor 32
    [IO.File]::WriteAllBytes($artifact,$raw[0..2047])
    Refused 'authentication failed' workspace recover host:fresh --checkpoint $token --path $Drive
    Must (![IO.Directory]::Exists("$Drive\") -and !(Get-ChildItem $homeDir -Filter '*.endpoint')) 'rejected mount registered'
    [IO.File]::WriteAllBytes($artifact,$raw)
    $null=Call workspace recover host:fresh --checkpoint $token --path $Drive
    $active='host:fresh'
    Assert-Contents
    Refused 'uncommitted' workspace unmount $active
    [IO.File]::AppendAllText("$Drive\alias",'!')
    Must (([IO.FileInfo]"$Drive\pending").Length -eq 1333002) 'aliases do not share identity'
    $null=Call workspace commit $active -m 'Explicitly publish restored changes'
    $null=Call workspace unmount $active
    $active=$null
    Refused 'base changed' workspace recover host:obsolete --checkpoint $token --path $Drive
    Must (![IO.Directory]::Exists("$Drive\") -and !(Get-ChildItem $homeDir -Filter '*.endpoint')) 'stale mount registered'
    Must (!(Get-ChildItem $homeDir -Filter 'overlay-*')) 'abandoned import'
    $null=Call workspace mount local/demo work --host --path $Drive --name again @mode
    $active='host:again'
    Must (([IO.FileInfo]"$Drive\pending").Length -eq 1333002) 'new content missing after remount'
    Must ((Get-Acl "$Drive\alias").Sddl -ceq $sd) 'published DACL lost'
    $null=Call workspace unmount $active
    $active=$null
    Write-Host "PASS WinFsp checkpoint, bounded rows, rejection, restore and publish network=$NetworkVolume"
} finally {
    if ($active) { & $exe workspace unmount $active --force --discard }
}
