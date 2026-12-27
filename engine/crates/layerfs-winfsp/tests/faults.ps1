param([ValidateSet('Prepare','Dirty','Protect','Inspect','Recover','Restore','Interrupt','RestorePrior','Automatic','Rotate','RestoreAuto')][string]$Phase,[string]$Prior)
$ErrorActionPreference='Stop'
if ($env:COMPUTERNAME -cne 'LFS1217LAB' -or (Get-CimInstance Win32_DiskDrive -Filter 'Index=0').Model -notlike 'QEMU HARDDISK*') { throw 'Only for the isolated test image' }
$base="$env:LAYERFS_ROOT\LayerFS-native"
$bytes=New-Object byte[] 1048751
[Random]::new(71217).NextBytes($bytes)
function Digest([byte[]]$inputBytes) {
    $sha=[Security.Cryptography.SHA256]::Create()
    try { return [BitConverter]::ToString($sha.ComputeHash($inputBytes)).Replace('-','') }
    finally { $sha.Dispose() }
}
function Inspect {
    Events
    Get-ChildItem $base -Recurse -File -ErrorAction SilentlyContinue | Where-Object Name -match 'owner.lock|^1.sqlite|mount-.*endpoint' | ForEach-Object { Report "backing $($_.Name) length=$($_.Length)" }
    Get-ChildItem 'C:\Windows\Minidump' -File -ErrorAction SilentlyContinue | ForEach-Object { Report "dump $($_.Name) length=$($_.Length)" }
}
function Check {
    Require ([IO.File]::ReadAllText('R:\edited') -ceq 'dirty-after-base') 'old or missing bytes'
    Require ([IO.File]::ReadAllText('R:\moved') -ceq 'kept') 'rename failed'
    Require (![IO.File]::Exists('R:\original') -and ![IO.File]::Exists('R:\gone')) 'whiteout lost'
    Require ((Digest ([IO.File]::ReadAllBytes('R:\fresh\binary'))) -eq (Digest $bytes)) 'wrong new bytes'
    Require ((Digest ([IO.File]::ReadAllBytes('R:\alias'))) -eq (Digest $bytes)) 'wrong alias bytes'
    $acl=Get-Acl -LiteralPath 'R:\edited'
    $rules=$acl.GetAccessRules($true,$true,[Security.Principal.SecurityIdentifier])
    $who=[Security.Principal.WindowsIdentity]::GetCurrent().User
    $expected=[Security.AccessControl.FileSystemAccessRule]::new($who,'Read','Allow')
    Require ($acl.AreAccessRulesProtected -and $rules.Count -eq 1 -and $rules[0].IdentityReference -eq $who -and
        $rules[0].AccessControlType -eq 'Allow' -and $rules[0].FileSystemRights -eq $expected.FileSystemRights) 'pending ACL differs'
    $ids=foreach($path in 'R:\fresh\binary','R:\alias') {
        $line=fsutil.exe file queryfileid $path
        if ($LASTEXITCODE -or "$line" -notmatch '0x[0-9a-f]+') { throw "file identity $line" }
        $Matches[0]
    }
    Require ($ids.Count -eq 2 -and $ids[0] -eq $ids[1]) 'link identity differs'
    Report "MATCH size=$($bytes.Length) sha256=$(Digest $bytes) rename delete write hardlink acl"
}
switch ($Phase) {
    'Prepare' {
        [IO.File]::WriteAllText("$lab\src\edited",'initial')
        [IO.File]::WriteAllText("$lab\src\original",'kept')
        [IO.File]::WriteAllText("$lab\src\gone",'remove')
        $null=Layer store create lab
        $null=Layer project init lab/proj "$lab\src"
        $null=Layer workspace mount lab/proj work --host --path R: --name sample
        [IO.File]::WriteAllText('R:\base','committed-control')
        $null=Layer workspace commit host:sample -m 'Clean guest checkpoint'
        $null=Layer workspace unmount host:sample
    }
    { $_ -in 'Dirty','Protect','Automatic' } {
        Require (![IO.Directory]::Exists('R:\')) 'drive in use'
        $timer=@()
        if ($Phase -eq 'Automatic') { $timer=@('--auto-checkpoint','1') }
        $null=Layer workspace mount lab/proj work --host --path R: --name sample @timer
        [IO.File]::WriteAllText('R:\edited','dirty-after-base')
        [IO.File]::Move('R:\original','R:\moved')
        [IO.File]::Delete('R:\gone')
        $null=[IO.Directory]::CreateDirectory('R:\fresh')
        [IO.File]::WriteAllBytes('R:\fresh\binary',$bytes)
        $null=Layer workspace hardlink host:sample fresh/binary alias
        $acl=Get-Acl -LiteralPath 'R:\edited'
        $acl.SetAccessRuleProtection($true,$false)
        $acl.SetAccessRule([Security.AccessControl.FileSystemAccessRule]::new([Security.Principal.WindowsIdentity]::GetCurrent().User,'Read','Allow'))
        Set-GuestAccess ([IO.FileInfo]::new('R:\edited')) $acl
        Check
        $state=Layer workspace status host:sample
        Require ($state -match 'dirty_inodes=[1-9]') 'missing pending rows'
        Require ($state -match 'opens=0 ') 'not quiescent'
        if ($Phase -eq 'Protect') {
            $receipt=Layer workspace checkpoint host:sample
            Require ($receipt -cmatch '^checkpoint [0-9a-f]{32}$') 'missing receipt'
        }
        if ($Phase -eq 'Automatic') {
            Require ($state -cmatch ' revision=(\d+) ') 'revision absent'
            $revision=$Matches[1]
            $clock=[Diagnostics.Stopwatch]::StartNew()
            while ($state -cnotmatch " auto_checkpoint=(auto-[0-9a-f]{32}-[0-9a-f]{32}) auto_revision=$revision auto_state=enabled") {
                Require ($state -notmatch ' auto_state=failed ') 'timer failed'
                Require ($clock.Elapsed.TotalSeconds -lt 18) 'no completed checkpoint'
                Start-Sleep -Milliseconds 220
                $state=Layer workspace status host:sample
            }
            $receipt=$Matches[1]
            Require ($receipt -cmatch '^auto-[0-9a-f]{32}-[0-9a-f]{32}$') 'no version'
            Report "RECEIPT $receipt"
        }
        Report 'ARMED closed files, overlay not committed'
    }
    { $_ -in 'Interrupt','Rotate' } {
        # After Protect, prepare a distinct version. The controller can cut
        # guest power when it sees INFLIGHT. No fault is issued here.
        $saved=@(Get-ChildItem $base -File -Filter 'checkpoint-*.lfc')
        Require ($saved.Count -eq 1) 'expected a protected frontier'
        $size=32MB
        $suffix=New-Object byte[] $size
        [Random]::new(71218).NextBytes($suffix)
        $automatic=$Phase -eq 'Rotate'
        # Compile and exercise the observer before the export. Starting
        # a PowerShell pipeline for each directory scan can miss the whole
        # interval. Directory entries may still show the create-time length.
        Add-Type -TypeDefinition @'
using System;
using System.Diagnostics;
using System.IO;
using System.Threading;

public static class ExportObserver {
    public static string Inspect(string directory, string skip, long bound, string pattern) {
        foreach (var file in Directory.GetFiles(directory, pattern)) {
            if (String.Equals(file, skip, StringComparison.OrdinalIgnoreCase)) continue;
            long length;
            using (var stream = File.Open(file, FileMode.Open, FileAccess.Read, FileShare.ReadWrite)) {
                length = stream.Length;
            }
            if (length > 0 && length < bound)
                return "INFLIGHT id=" + Path.GetFileNameWithoutExtension(file).Substring(11) + " bytes=" + length;
        }
        return null;
    }
    public static string Wait(Process writer, string directory, string skip, long bound, string pattern) {
        var timer = Stopwatch.StartNew();
        while (!writer.HasExited && timer.ElapsedMilliseconds < 20000) {
            string observed = Inspect(directory, skip, bound, pattern);
            if (observed != null && !writer.HasExited) return observed;
            Thread.Yield();
        }
        return null;
    }
}
'@
        $priorName=$saved[0].FullName
        $probe=[ExportObserver]::Inspect($base,'',$size,'checkpoint-*.lfc')
        Require ($probe -like "INFLIGHT id=$($saved[0].BaseName.Substring(11)) bytes=*") 'observer control'
        if ($automatic) {
            $state=Layer workspace status host:sample
            Require ($state -cmatch ' auto_state=enabled') 'missing timer'
            $owners=@(Get-Process -Name layerfs-daemon | Where-Object { $_.Path -ieq $daemon })
            Require ($owners.Count -eq 1) 'expected only the mounted owner'
            $proc=$owners[0]
            try {
                Require ($proc.MainModule.FileName -ieq $daemon) 'unexpected owner'
                [IO.File]::WriteAllBytes('R:\later',$suffix)
                $notice=[ExportObserver]::Wait($proc,$base,$priorName,$size,'checkpoint-auto-*.tmp')
                Require ([bool]$notice) 'missed automatic export'
                Report $notice
            } finally { $proc.Dispose() }
            break
        }
        [IO.File]::WriteAllBytes('R:\later',$suffix)
        $state=Layer workspace status host:sample
        Require ($state -match 'opens=0 ' -and $state -match 'dirty_inodes=[1-9]') 'not ready for the second export'
        $start=[Diagnostics.ProcessStartInfo]::new($exe,'workspace checkpoint host:sample')
        $start.UseShellExecute=$false
        $start.CreateNoWindow=$true
        $start.RedirectStandardOutput=$true
        $start.RedirectStandardError=$true
        $proc=[Diagnostics.Process]::Start($start)
        try {
            $out=$proc.StandardOutput.ReadToEndAsync()
            $err=$proc.StandardError.ReadToEndAsync()
            $notice=[ExportObserver]::Wait($proc,$base,$priorName,$size,'checkpoint-*.lfc')
            if ($notice) { Report $notice }
            if (!$proc.WaitForExit(15000)) { $proc.Kill(); throw 'second export hung' }
            throw "missed interruption $($proc.ExitCode) $($out.Result) $($err.Result)"
        } finally { $proc.Dispose() }
    }
    'Inspect' {
        Inspect
        $null=Layer workspace mount lab/proj work --host --path T: --name committed
        try {
            Require ([IO.File]::ReadAllText('T:\base') -ceq 'committed-control') 'lost committed control'
            Require ([IO.File]::ReadAllText('T:\edited') -ceq 'initial') 'committed bytes changed'
            Require ([IO.File]::ReadAllText('T:\original') -ceq 'kept') 'committed name changed'
            Require ([IO.File]::ReadAllText('T:\gone') -ceq 'remove') 'committed deletion'
            Require (![IO.File]::Exists('T:\alias') -and ![IO.Directory]::Exists('T:\fresh')) 'unpublished changes visible'
            Report 'PASS unchanged committed Branch on separate mount'
        } finally { $null=Layer workspace unmount host:committed }
    }
    { $_ -in 'Recover','Restore','RestorePrior','RestoreAuto' } {
        Inspect
        $null=Layer store doctor lab
        if ($Phase -eq 'RestoreAuto') {
            Require ($Prior -cmatch '^auto-[a-f0-9]{32}-[a-f0-9]{32}$') 'need exact off-guest receipt'
            $slot=$Prior.Substring(0,37)
            $artifact="$base\checkpoint-$slot.lfc"
            Require ([IO.File]::Exists($artifact)) 'automatic checkpoint missing'
            $fragments=@(Get-ChildItem $base -File -Filter "checkpoint-$slot-*.tmp")
            Require ($fragments.Count -le 1) 'unexpected partial exports'
            if ($fragments.Count) {
                Report "TEMP length=$($fragments[0].Length)"
                Require ($fragments[0].Length -lt 32MB) 'partial export not established'
            } else { Report 'TEMP absent' }
            $active='host:rescued'
            $null=Layer workspace recover $active --checkpoint $Prior --path R:
            Require (![IO.File]::Exists('R:\later')) 'unacknowledged bytes crossed frontier'
            Report "PRIOR $Prior"
        } elseif ($Phase -eq 'RestorePrior') {
            Require ($Prior -cmatch '^[a-f0-9]{32}$') 'supply the off-guest receipt'
            $expected="checkpoint-$Prior.lfc"
            Require ([IO.File]::Exists("$base\$expected")) 'acknowledged checkpoint missing'
            $extra=@(Get-ChildItem $base -File -Filter 'checkpoint-*.lfc' | Where-Object Name -ne $expected)
            Require ($extra.Count -le 1) 'unexpected checkpoint count'
            if ($extra.Count) {
                Report "INTERRUPTED length=$($extra[0].Length)"
                Require ($extra[0].Length -lt 32MB) 'interruption not confirmed'
                $unknown=$extra[0].BaseName.Substring(11)
                # Windows PowerShell can turn redirected stderr into a
                # terminating error. Inspect the native exit and mount state.
                $previous=$ErrorActionPreference
                try {
                    $ErrorActionPreference='Continue'
                    $reply=& $exe workspace recover host:incomplete --checkpoint $unknown --path R: 2>&1
                    $code=$LASTEXITCODE
                } finally { $ErrorActionPreference=$previous }
                Require ($code -eq 125 -and ![IO.Directory]::Exists('R:\')) 'incomplete checkpoint accepted'
                Require (!(Test-Path "$base\mount-incomplete.endpoint")) 'incomplete mount registered'
                Report "REFUSED $reply"
            } else {
                Report 'INTERRUPTED absent'
            }
            $active='host:rescued'
            $null=Layer workspace recover $active --checkpoint $Prior --path R:
            Require (![IO.File]::Exists('R:\later')) 'unacknowledged data crossed frontier'
            Report "PRIOR $Prior"
        } elseif ($Phase -eq 'Restore') {
            $files=@(Get-ChildItem $base -File -Filter 'checkpoint-*.lfc')
            Require ($files.Count -eq 1) 'expected one retained artifact'
            $id=$files[0].BaseName.Substring(11)
            Report "RESTORE $id"
            $active='host:rescued'
            $null=Layer workspace recover $active --checkpoint $id --path R:
        } else {
            $active='host:sample'
            $answer=Layer workspace recover host:sample --pending
            Require ($answer -match 'restored uncommitted overlay') 'not a pending recovery'
        }
        $state=Layer workspace status $active
        Require ($state -match 'dirty_inodes=[1-9]') 'recovered an empty workspace'
        Require ([IO.File]::ReadAllText('R:\base') -ceq 'committed-control') 'base lost'
        Check
        $null=Layer workspace commit $active -m 'Publish recovered edits'
        $null=Layer workspace unmount $active
        $null=Layer workspace mount lab/proj work --host --path R: --name again
        if ($Phase -in 'RestorePrior','RestoreAuto') { Require (![IO.File]::Exists('R:\later')) 'later bytes published' }
        Check
        $null=Layer workspace unmount host:again
        Report 'PASS recovered, committed and checked on a fresh mount'
    }
}
