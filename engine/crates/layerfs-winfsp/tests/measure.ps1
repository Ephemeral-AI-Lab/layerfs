# Single-case Windows driver. See measurement*.md for inputs, order and budgets.
param(
    [ValidatePattern('^(Perf|Verify)[MRCEPQXYTU]$')][string]$Action,
    [Parameter(Mandatory)][string]$Exe,
    [ValidatePattern('^spike1217_[a-z0-9_]+$')][string]$Schema,
    [ValidatePattern('^[A-Z]$')][string]$Letter='R',
    [switch]$LegacyCliOwner,
    [switch]$Extents
)
$ErrorActionPreference='Stop'
$PSNativeCommandUseErrorActionPreference=$false
$pg=[bool]$Schema
$proof=$Action.StartsWith('Verify')
$case=$Action.Substring($Action.Length-1)
$automatic=$case -eq 'U'
if ($automatic) {
    if ($pg) { throw 'automatic checkpoints require local WinFsp' }
    $case='P'
    $Extents=$true
}
$point="$Letter"+':'
$root=$point+'\'
$env:LAYERFS_CALLER='windows-1217'
$env:Path='C:\Program Files (x86)\WinFsp\bin;'+$env:Path
if ([IO.DriveInfo]::GetDrives().Name -contains $root) { throw 'occupied drive' }
if ($pg) {
    $secret=[Console]::In.ReadLine()
    if ($secret -notmatch '^[a-f0-9]{48}$' -or $case -in 'P','E','X') {throw 'invalid PostgreSQL setup'}
} else {
    if (!$env:LAYERFS_ROOT) {throw 'private fixture home required'}
    $homeDir="$env:LAYERFS_ROOT\LayerFS-native"
}
Add-Type -Path "$PSScriptRoot\NativeWorkload.cs"
$tree=$case -eq 'T'
$withAcl=$case -eq 'Y'
$multiple=$case -in 'Q','X'
if ($multiple -or $withAcl -or $tree -or $Extents) {
    Add-Type -Path "$PSScriptRoot\AppendWorkload.cs"
}
if ($withAcl) { . "$PSScriptRoot\AccessWorkload.ps1" }
if ($multiple) {
    $tail=[AppendWorkload]::AppendBytes()
    $patch=[AppendWorkload]::OverwriteBytes()
} else {
    $bytes=[NativeWorkload]::EditBytes()
}
if ($tree) {
    # Each directory gets its own deterministic output. Prepare outside
    # the continuous interval in both the driver and the fresh verifier.
    $files=@{}
    foreach ($i in 0..63) {
        $payload=[byte[]]::new(65549)
        [Random]::new(1217+$i).NextBytes($payload)
        $files[$i]=[pscustomobject]@{
            Path=($root+('d{0:D2}\f031.bin' -f $i))
            Payload=$payload
        }
    }
}
function Get-LabAllocation([string]$directory,[string]$pattern) {
    if ($multiple -or $withAcl -or $tree -or $Extents) {return [AppendWorkload]::Allocation($directory,$pattern)}
    # Retain the historical v1 file-size field for the original cases.
    [NativeWorkload]::Allocated($directory,$pattern)
}
function Get-LabNanos([long]$ticks) {
    [long]([double]$ticks * 1000000000 / [Diagnostics.Stopwatch]::Frequency)
}
function Invoke-LabLayer {
    $output=& $Exe @args 2>&1
    if ($LASTEXITCODE) { throw "failed $args $output" }
    return ($output | ConvertFrom-Json).result
}
function Read-LabReply([string]$prefix) {
    $line=$proc.StandardOutput.ReadLine()
    if (!$line -or !$line.StartsWith($prefix)) {throw "missing $prefix"}
    return $line
}
function Start-LabView([string]$token) {
    if ($pg) {
        $start=[Diagnostics.ProcessStartInfo]::new($Exe,"$Schema $Letter")
        $start.UseShellExecute=$false
        $start.CreateNoWindow=$true
        $start.RedirectStandardInput=$true
        $start.RedirectStandardOutput=$true
        $start.RedirectStandardError=$true
    }
    $proc=$null
    $ready=$false
    $saved=$null
    $editNs=$readNs=$publishNs=0
    try {
        $t0=[Diagnostics.Stopwatch]::GetTimestamp()
        if ($pg) {
            $proc=[Diagnostics.Process]::Start($start)
            $errors=$proc.StandardError.ReadToEndAsync()
            $proc.StandardInput.WriteLine($secret)
            $mount=Read-LabReply "READY $Letter"
        } else {
            if ($token) {
                $mount=Invoke-LabLayer workspace recover host:measure --checkpoint $token --path $point
            } elseif ($automatic -and !$proof) {
                $mount=Invoke-LabLayer workspace mount local/tree work --host --name measure --path $point --auto-checkpoint 1
            } else {
                $mount=Invoke-LabLayer workspace mount local/tree work --host --name measure --path $point
            }
            if ($automatic -and !$proof) {
                if ($mount -cnotmatch 'pid=(\d+) auto_slot=auto-[0-9a-f]{32} auto_seconds=1 auto_state=enabled$') {
                    throw 'missing checkpoint timer'
                }
            } elseif ($mount -notmatch 'pid=(\d+)$') {throw 'missing mount owner'}
            $ownerId=[int]$Matches[1]
        }
        $t1=[Diagnostics.Stopwatch]::GetTimestamp()
        $ready=$true
        $t2=$t3=$t1
        if ($proof -or $case -eq 'R') {
            [NativeWorkload]::Read($root,$proof,($case -in 'C','Y' -or ($case -eq 'P' -and [bool]$token)))
            if ($tree) {
                foreach ($i in 0..63) {
                    $entry=$files[$i]
                    $actual=[IO.File]::ReadAllBytes($entry.Path)
                    if ([Convert]::ToBase64String($actual) -cne [Convert]::ToBase64String($entry.Payload)) {
                        throw "content differs in directory $i"
                    }
                }
                'TREE outputs=64 bytes=4195136'
            }
            if ($withAcl) { Confirm-LabProtected $root }
            if ($multiple) { [AppendWorkload]::Verify($root,($case -eq 'Q' -or [bool]$token)) }
            $t2=$t3=[Diagnostics.Stopwatch]::GetTimestamp()
            $readNs=Get-LabNanos ($t2-$t1)
        } elseif ($case -in 'C','E','P','Q','X','Y','T') {
            if ($tree) {
                [NativeWorkload]::Read($root,$false,$false)
                foreach ($i in 0..63) {
                    $entry=$files[$i]
                    [IO.File]::WriteAllBytes($entry.Path,$entry.Payload)
                }
            } elseif ($withAcl) {
                Write-LabProtected $root $bytes
            } elseif ($multiple) {
                [AppendWorkload]::Write($root,$tail,$patch)
            } else {
                [NativeWorkload]::Edit($root,$bytes)
            }
            $t2=$t3=[Diagnostics.Stopwatch]::GetTimestamp()
            if ($case -in 'C','Q','Y','T') {
                if ($pg) {
                    $proc.StandardInput.WriteLine('commit')
                    $reply=Read-LabReply 'COMMITTED '
                } else {
                    $reply=Invoke-LabLayer workspace commit host:measure -m 'Windows measurement'
                    if ($reply -notmatch '^committed ') {throw 'missing commit'}
                }
                $t3=[Diagnostics.Stopwatch]::GetTimestamp()
            } elseif ($automatic) {
                # The interval and every status observation are part of the time.
                $stopwatch=[Diagnostics.Stopwatch]::StartNew()
                do {
                    if ($stopwatch.Elapsed.TotalSeconds -ge 8) {throw 'timer missed the changed revision'}
                    Start-Sleep -Milliseconds 100
                    $state=Invoke-LabLayer workspace status host:measure
                    if ($state -cmatch ' auto_state=failed ') {throw $state}
                    if ($state -cnotmatch ' revision=(\d+) ') {throw 'missing revision'}
                    $revision=$Matches[1]
                } until ($state -cmatch " auto_checkpoint=(auto-[a-f0-9]{32}-[a-f0-9]{32}) auto_revision=$revision auto_state=enabled$")
                $saved=$Matches[1].Substring(0,37)
                $t3=[Diagnostics.Stopwatch]::GetTimestamp()
                "TIMER revision=$revision receipt=$($Matches[1])"
            } elseif ($case -in 'P','X') {
                $reply=Invoke-LabLayer workspace checkpoint host:measure
                if ($reply -cnotmatch '^checkpoint ([a-f0-9]{32})$') {throw 'missing export'}
                $saved=$Matches[1]
                $t3=[Diagnostics.Stopwatch]::GetTimestamp()
            }
            $editNs=Get-LabNanos ($t2-$t1)
            $publishNs=Get-LabNanos ($t3-$t2)
        }
        if (!$pg) { $proc=[Diagnostics.Process]::GetProcessById($ownerId) }
        $expectedOwner=Join-Path (Split-Path -Parent $Exe) 'layerfs-daemon.exe'
        if ($pg -or $LegacyCliOwner) { $expectedOwner=$Exe }
        if ($proc.MainModule.FileName -ine $expectedOwner) {throw 'wrong binary'}
        $null=$proc.Handle
        $proc.Refresh()
        $ws=$proc.WorkingSet64
        $peak=$proc.PeakWorkingSet64
        if ($Extents -and !$proof) { "RESOURCES $([AppendWorkload]::Counters($proc))" }
        if ($pg) {
            $directory=@(Get-ChildItem -LiteralPath $env:TEMP -Filter "layerfs-1217-$($proc.Id)-*" -Directory)
        } else {
            $directory=@(Get-ChildItem -LiteralPath $homeDir -Filter 'overlay-*' -Directory)
        }
        if ($directory.Count -ne 1) {throw 'workspace location'}
        $alloc=Get-LabAllocation $directory[0].FullName '*'
        $export=if ($saved) {Get-LabAllocation $homeDir "checkpoint-$saved.lfc"} else {0}
        $ready=$false
        if ($pg) {
            $proc.StandardInput.WriteLine('unmount')
            $null=Read-LabReply 'UNMOUNTED opens=0 lookups=0'
        } else {
            $discard=@()
            if ($token -or (!$proof -and $case -in 'P','E','X')) { $discard+='--discard' }
            $reply=Invoke-LabLayer workspace unmount host:measure @discard
            if ($reply -notmatch 'opens=0 lookups=0') {throw 'not drained'}
        }
        if (!$proc.WaitForExit(2000) -or $proc.ExitCode) {throw 'mount exit'}
        if ([IO.DriveInfo]::GetDrives().Name -contains $root) {throw 'not detached'}
        if ($proof) {
            "PROOF action=$Action restored=$([bool]$token) files=16384 probes=64 clean=1"
        } else {
            "SAMPLE action=$Action total=$(Get-LabNanos ($t3-$t0)) mount=$(Get-LabNanos ($t1-$t0)) read=$readNs edit=$editNs publish=$publishNs ws=$ws peak=$peak workspace=$alloc export=$export"
        }
    } finally {
        if ($pg -and $proc) {
            if (!$proc.HasExited) {
                $proc.StandardInput.Close()
                if (!$proc.WaitForExit(1000)) { $proc.Kill() }
            }
        } elseif ($ready) {
            $null=Invoke-LabLayer workspace unmount host:measure --discard
        }
        if ($proc) { $proc.Dispose() }
    }
}
Start-LabView ''
if (!$pg) {
    "STORE allocated=$(Get-LabAllocation "$homeDir\store-local" '*')"
    if ($proof -and $case -in 'P','X') {
        $files=@(Get-ChildItem -LiteralPath $homeDir -Filter 'checkpoint-*.lfc' -File)
        if ($files.Count -ne 1) {throw 'expected one checkpoint'}
        Start-LabView $files[0].BaseName.Substring(11)
    }
}
