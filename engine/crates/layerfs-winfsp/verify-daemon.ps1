#Requires -Version 7.4
# Native end-to-end check using a fresh SQLite Store or a dedicated empty
# PostgreSQL database. PostgreSQL keeps the created schema for inspection.
param(
    [ValidatePattern('^[A-Z]:$')][string]$Drive='R:',
    [string]$PgUrl,
    [string]$PgUser,
    [switch]$Child
)
$ErrorActionPreference='Stop'
$PSNativeCommandUseErrorActionPreference=$false
$pg=[bool]$PgUrl
if ($pg -ne [bool]$PgUser) {throw 'Supply both -PgUrl and -PgUser'}
if ($pg) {
    if ([Console]::IsInputRedirected -eq $false) {throw 'Pipe one PostgreSQL test password line on stdin'}
    [Console]::InputEncoding=[Text.UTF8Encoding]::new($false)
    $secret=[Console]::ReadLine()
    if (!$secret -or $secret.Length -lt 12) {throw 'Use a dedicated test credential with at least 12 characters'}
    $OutputEncoding=[Text.UTF8Encoding]::new($false)
}
if (!$Child) {
    $start=[Diagnostics.ProcessStartInfo]::new((Get-Process -Id $PID).Path)
    $start.UseShellExecute=$false
    foreach ($a in @('-NoProfile','-NonInteractive','-File',$PSCommandPath,'-Drive',$Drive,'-Child')) {$start.ArgumentList.Add($a)}
    if ($pg) {
        $start.RedirectStandardInput=$true
        $start.StandardInputEncoding=[Text.UTF8Encoding]::new($false)
        foreach ($a in @('-PgUrl',$PgUrl,'-PgUser',$PgUser)) {$start.ArgumentList.Add($a)}
    }
    $childProcess=[Diagnostics.Process]::Start($start)
    if ($pg) {$childProcess.StandardInput.WriteLine($secret); $childProcess.StandardInput.Close()}
    if (!$childProcess.WaitForExit(110000)) { $childProcess.Kill($true); throw 'Native daemon test hung' }
    if ($childProcess.ExitCode) {throw 'Native daemon verification failed'}
    return
}

$exe=(Resolve-Path "$PSScriptRoot\..\..\..\target\release\layerfs.exe").Path
$daemon=Join-Path (Split-Path -Parent $exe) 'layerfs-daemon.exe'
# The pair must start without adding the WinFsp developer directory to PATH.
$env:Path=($env:Path.Split(';') | Where-Object {$_ -notmatch 'WinFsp'}) -join ';'
$env:LAYERFS_CALLER='verify-native-daemon'
$root=[IO.Directory]::CreateTempSubdirectory('layerfs-pair-').FullName
$env:LAYERFS_ROOT=$root
$homeDir="$root\LayerFS-native"
$source=[IO.Directory]::CreateDirectory("$root\source").FullName
$folder="$root\folder mount"
$engine=if ($pg) {'postgresql'} else {'sqlite'}
$active=$null

function Require([bool]$ok,[string]$detail) {
    if (!$ok) {throw $detail}
}
function Check-Private([string]$text) {
    if ($pg -and ($text.Contains($secret) -or $text.Contains([Uri]::EscapeDataString($secret)))) {
        throw 'PostgreSQL password escaped the private path'
    }
}
function Invoke-Local {
    $out=& $exe @args 2>&1
    Check-Private "$out"
    if ($LASTEXITCODE) {throw "LayerFS $($args[0]) $($args[1]) failed $out"}
    return ($out | ConvertFrom-Json).result
}
function Refusal([string]$reason,[string[]]$words) {
    $out=& $exe @words 2>&1
    Check-Private "$out"
    Require ($LASTEXITCODE -eq 125 -and "$out" -match $reason) "Unexpected refusal $out"
}
function Connect-Pg([string]$name,[string]$password,[string[]]$extra,[string]$failure) {
    $out=$password | & $exe store connect $name $PgUrl --user $PgUser --password-stdin @extra 2>&1
    $code=$LASTEXITCODE
    Check-Private "$out"
    if ($failure) {
        Require ($code -eq 125 -and "$out" -match $failure) "Expected $failure"
    } else {
        Require ($code -eq 0) "Connect failed $out"
        return ($out | ConvertFrom-Json).result
    }
}
function Confirm-Owner([string]$receipt,[string]$name) {
    Require ($receipt -cmatch '\bpid=(\d+)\b') 'Mount has no PID'
    $process=[Diagnostics.Process]::GetProcessById([int]$Matches[1])
    # GetProcessById otherwise loses ExitCode when the daemon exits before WaitForExit.
    $null=$process.Handle
    Require ($process.MainModule.FileName -ieq $daemon) 'Expected the paired native daemon'
    $cmd=(Get-CimInstance Win32_Process -Filter "ProcessId=$($process.Id)").CommandLine
    Check-Private $cmd
    Require ($cmd.Contains('--winfsp-v1') -and $cmd -notmatch 'postgres(ql)?://') 'Unexpected daemon arguments'
    $status=Invoke-Local workspace status $name
    Require ($status.Contains("store=$engine daemon_pid=$($process.Id)")) 'Wrong provider or daemon'
    Write-Host "Owner $($process.Id) $engine $($process.MainModule.FileName)"
    return $process
}
function Close-View($owner,[switch]$discard) {
    $tail=@()
    if ($discard) {$tail+='--discard'}
    $reply=Invoke-Local workspace unmount $script:active @tail
    Require ($reply -match 'opens=0 lookups=0') 'The view did not drain'
    $script:active=$null
    Require ($owner.WaitForExit(5000)) 'Daemon failed to exit'
    Require ($owner.ExitCode -eq 0) "Daemon exited with code $($owner.ExitCode)"
    $owner.Dispose()
}
function Check-Files([string]$where) {
    Require ([IO.File]::ReadAllText("$where\renamed") -ceq 'first commit') 'Committed rename missing'
    Require ([IO.File]::ReadAllText("$where\alias") -ceq 'first commit') 'Missing alias'
    Require ([IO.File]::ReadAllText("$where\pending") -ceq 'pending changes') 'Missing pending edits'
}

Write-Host "Fixture $root"
Require (![IO.Directory]::Exists("$Drive\")) 'Test drive in use'
$doctor=Invoke-Local machine doctor native
Require ($doctor.Contains("daemon=$daemon") -and $doctor.Contains('WinFsp ')) 'No paired daemon in doctor'
[IO.File]::WriteAllText("$source\seed",'original')
if ($pg) {
    $test=Connect-Pg lab $secret @('--dry-run') ''
    Require ($test -match 'schema=absent') 'Use a dedicated database with no layerfs schema'
    Require (!(Test-Path "$homeDir\store-lab")) 'Dry run registered a Store'
    Connect-Pg denied ("invalid-"+$secret) @() 'connection failed'
    Require (!(Test-Path "$homeDir\store-denied")) 'Rejected login registered a Store'
    $connected=Connect-Pg lab $secret @() ''
    Require ($connected -match 'schema=created synchronous_commit=local') 'Connect did not select synchronous_commit=local'
    Connect-Pg duplicate $secret @() 'already registered'
    Require (!(Test-Path "$homeDir\store-duplicate")) 'Duplicate binding registered'
    $null=Invoke-Local store connect lab $PgUrl --synchronous-commit on
    Require ((Invoke-Local store doctor lab) -match 'postgresql schema=layerfs synchronous_commit=on') 'Lost updated setting'
    Refusal 'password-stdin' @('store','connect','lab',$PgUrl,'--user','another_role')
    foreach ($file in [IO.Directory]::GetFiles("$homeDir\store-lab")) {
        Check-Private ([Text.Encoding]::UTF8.GetString([IO.File]::ReadAllBytes($file)))
    }
} else {
    $null=Invoke-Local store create lab --machine native
    Require ((Invoke-Local store doctor lab) -match 'normal WAL NTFS synchronous=1 busy_timeout=0 wal_autocheckpoint=0') 'Wrong SQLite profile'
}
Require ((Invoke-Local store list) -ceq 'lab') 'Unexpected Store list'
$otherMarker=if ($pg) {'authority'} else {'pg-authority'}
foreach ($marker in @($otherMarker,'smb-route')) {
    $conflict=Join-Path "$homeDir\store-lab" $marker
    Require (!(Test-Path -LiteralPath $conflict)) 'Mixed registration already present'
    [IO.File]::WriteAllText($conflict,'conflict')
    try { Refusal 'exactly one native|ambiguous SMB' @('store','doctor','lab') }
    finally { [IO.File]::Delete($conflict) }
}
$null=Invoke-Local project init lab/demo $source
$null=Invoke-Local branch fork lab/demo task work

try {
    $receipt=Invoke-Local workspace mount lab/demo task --host --name dev --path $Drive --auto-checkpoint 1
    $active='host:dev'
    $owner=Confirm-Owner $receipt $active
    Require ([IO.File]::ReadAllText("$Drive\seed") -ceq 'original') 'Initial read failed'
    [IO.File]::Move("$Drive\seed","$Drive\renamed")
    [IO.File]::WriteAllText("$Drive\renamed",'first commit')
    $null=Invoke-Local workspace hardlink $active renamed alias
    $first=Invoke-Local workspace commit $active -m 'native rename'
    Require ($first -match '^committed [a-f0-9]{66}$') 'No first Commit'
    Write-Host $first
    [IO.File]::WriteAllText("$Drive\pending",'pending changes')
    $checkpoint=Invoke-Local workspace checkpoint $active
    Require ($checkpoint -cmatch '^checkpoint ([a-f0-9]{32})$') 'Missing checkpoint'
    $token=$Matches[1]
    $timer=[Diagnostics.Stopwatch]::StartNew()
    $saved=$null
    while (!$saved -and $timer.ElapsedMilliseconds -lt 12000) {
        $status=Invoke-Local workspace status $active
        Require (!$status.Contains('auto_state=failed')) 'Automatic checkpoint failed'
        if ($status -cmatch ' revision=(\d+) ') {
            $rev=$Matches[1]
            if ($status -cmatch " auto_checkpoint=(auto-[a-f0-9]{32}-[a-f0-9]{32}) auto_revision=$rev auto_state=enabled$") {
                $saved=$Matches[1]
            }
        }
        if (!$saved) { Start-Sleep -Milliseconds 125 }
    }
    Require ([bool]$saved) 'Timed out waiting for the current automatic checkpoint'
    Refusal 'lease unavailable' @('workspace','recover',$active,'--pending')
    $endpoint="$homeDir\mount-dev.endpoint"
    $registration=[IO.File]::ReadAllText($endpoint)
    Check-Private $registration

    # Kill only the already-verified test owner. The request to read the
    # checkpoint completed and all ordinary file handles are closed.
    $owner.Kill()
    Require ($owner.WaitForExit(5000)) 'Test daemon did not exit'
    $owner.Dispose()
    $active=$null
    $timer=[Diagnostics.Stopwatch]::StartNew()
    while ([IO.Directory]::Exists("$Drive\") -and $timer.ElapsedMilliseconds -lt 5000) {Start-Sleep -Milliseconds 40}
    Require (![IO.Directory]::Exists("$Drive\")) 'Drive still mounted'
    $single=[IO.Directory]::CreateDirectory("$root\unpaired").FullName
    [IO.File]::Copy($exe,"$single\layerfs.exe")
    $pair=$exe
    try {
        $exe="$single\layerfs.exe"
        Refusal 'paired layerfs-daemon' @('workspace','recover','host:dev')
        Require ([IO.File]::ReadAllText($endpoint) -ceq $registration) 'Missing daemon lost the registration'
        [IO.File]::Copy($pair,"$single\layerfs-daemon.exe")
        Refusal 'incompatible layerfs-daemon' @('workspace','recover','host:dev','--pending')
        Require ([IO.File]::ReadAllText($endpoint) -ceq $registration) 'Incompatible pair replaced the registration'
    } finally { $exe=$pair }
    if ($pg) {
        $login="$homeDir\store-lab\login.dpapi"
        $cipher=[IO.File]::ReadAllBytes($login)
        try {
            [IO.File]::WriteAllBytes($login,[byte[]]@(1,2,3))
            Refusal 'cannot unlock' @('workspace','recover','host:dev')
            Require ([IO.File]::ReadAllText($endpoint) -ceq $registration) 'Unreadable login lost the registration'
        } finally { [IO.File]::WriteAllBytes($login,$cipher) }
    }
    $receipt=Invoke-Local workspace recover host:dev --pending
    $active='host:dev'
    $owner=Confirm-Owner $receipt $active
    Check-Files $Drive
    Close-View $owner -discard

    $receipt=Invoke-Local workspace recover host:timed --checkpoint $saved --path $Drive
    $active='host:timed'
    $owner=Confirm-Owner $receipt $active
    Check-Files $Drive
    Require (!(Invoke-Local workspace status $active).Contains('auto_slot=')) 'Restore rearmed a timer'
    Close-View $owner -discard

    $receipt=Invoke-Local workspace recover host:saved --checkpoint $token --path $folder
    $active='host:saved'
    $owner=Confirm-Owner $receipt $active
    Check-Files $folder
    $final=Invoke-Local workspace commit $active -m 'checkpoint import'
    Require ($final -match '^committed [a-f0-9]{66}$' -and $first -cne $final) 'Missing checkpoint Commit'
    Write-Host $final
    Close-View $owner
    Require (![IO.Directory]::Exists($folder)) 'Folder left attached'

    $project='lab/demo'
    if ($pg) {
        $env:LAYERFS_ROOT=[IO.Directory]::CreateDirectory("$root\other-home").FullName
        $other=Connect-Pg second $secret @() ''
        Require ($other -match 'schema=existing') 'Did not attach existing schema'
        $project='second/demo'
    }
    $receipt=Invoke-Local workspace mount $project task --host --path $Drive --name readback
    $active='host:readback'
    $owner=Confirm-Owner $receipt $active
    Check-Files $Drive
    Require ((Invoke-Local workspace status $active) -match 'dirty_inodes=0 dirty_entries=0') 'Readback is dirty'
    Close-View $owner

    $receipt=Invoke-Local workspace mount $project work --host --path $folder --name untouched
    $active='host:untouched'
    $owner=Confirm-Owner $receipt $active
    Require ([IO.File]::ReadAllText("$folder\seed") -ceq 'original' -and ![IO.File]::Exists("$folder\pending")) 'Branch leaked'
    Close-View $owner
    Write-Host "PASS $engine native daemon, drive, directory, Commit, pending recovery, automatic and manual checkpoints, remount, Branch isolation"
} finally {
    if ($active) { & $exe workspace unmount $active --discard }
}
