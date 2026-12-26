#requires -Version 7.4
# One fresh fixture per run. The child owns the two independent mount processes.
param(
    [Parameter(Mandatory)][ValidatePattern('^spike1217_[a-z0-9_]+$')][string]$Schema,
    [ValidatePattern('^[A-Z]$')][string]$Drive = 'R',
    [switch]$Child
)
$ErrorActionPreference = 'Stop'
if (!$Child) {
    $start = [Diagnostics.ProcessStartInfo]::new((Get-Process -Id $PID).Path)
    $start.UseShellExecute = $false
    $start.CreateNoWindow = $true
    $start.RedirectStandardOutput = $true
    $start.RedirectStandardError = $true
    foreach ($arg in '-NoProfile','-NonInteractive','-File',$PSCommandPath,'-Schema',$Schema,'-Drive',$Drive,'-Child') {
        $start.ArgumentList.Add($arg)
    }
    $clock = [Diagnostics.Stopwatch]::StartNew()
    $check = [Diagnostics.Process]::Start($start)
    $output = $check.StandardOutput.ReadToEndAsync()
    $errors = $check.StandardError.ReadToEndAsync()
    $finished = $check.WaitForExit(15000)
    if (!$finished) { $check.Kill($true) }
    [Console]::Write($output.Result)
    [Console]::Error.Write($errors.Result)
    "wall_ns=$([long]$clock.Elapsed.TotalNanoseconds)"
    if (!$finished) { throw '15 s sample limit exceeded' }
    if ($check.ExitCode) { throw 'verification failed' }
    return
}

$root = "$($Drive.ToUpperInvariant()):\"
if ([IO.DriveInfo]::GetDrives().Name -contains $root) { throw "$root is busy" }
$bin = (Resolve-Path "$PSScriptRoot\..\..\..\target\release\examples\winfsp_spike.exe").Path
$pass = wsl.exe -d Ubuntu -u layerfs-dev --exec cat /home/layerfs-dev/lfs-1217/pg.pass
if ($LASTEXITCODE -or $pass -notmatch '^[0-9a-f]{48}$') { throw 'missing private fixture secret' }

function Read-Reply([string]$Prefix) {
    $line = $process.StandardOutput.ReadLineAsync().WaitAsync([TimeSpan]::FromSeconds(9)).GetAwaiter().GetResult()
    if (!$line -or !$line.StartsWith($Prefix)) { throw "expected $Prefix, got $line" }
    [Console]::WriteLine($line)
}

function Invoke-Drive([scriptblock]$Body) {
    $start = [Diagnostics.ProcessStartInfo]::new($bin, "$Schema $($Drive.ToUpperInvariant())")
    $start.UseShellExecute = $false
    $start.CreateNoWindow = $true
    $start.RedirectStandardInput = $true
    $start.RedirectStandardOutput = $true
    $start.RedirectStandardError = $true
    $start.Environment['PATH'] = "C:\Program Files (x86)\WinFsp\bin;$env:PATH"
    $process = [Diagnostics.Process]::Start($start)
    $errors = $process.StandardError.ReadToEndAsync()
    try {
        $process.StandardInput.WriteLine($pass)
        Read-Reply 'READY '
        & $Body
        $process.StandardInput.WriteLine('unmount')
        Read-Reply 'UNMOUNTED opens=0 lookups=0'
        if (!$process.WaitForExit(2000) -or $process.ExitCode) { throw 'mount process failed' }
        if ([IO.DriveInfo]::GetDrives().Name -contains $root) { throw 'drive still mounted' }
    } finally {
        if (!$process.HasExited) {
            $process.StandardInput.Close()
            if (!$process.WaitForExit(2000)) { $process.Kill() }
        }
        [Console]::Error.Write($errors.Result)
        $process.Dispose()
    }
}

function Get-FileId([string]$Path) {
    $answer = fsutil.exe file queryfileid $Path
    if ($LASTEXITCODE -or $answer -notmatch '0x[0-9a-fA-F]+') { throw "file ID unavailable for $Path" }
    return $Matches[0]
}

# The drive does not exist until the child reports READY.
$from = [IO.Path]::Combine($root, 'd00\change.tmp')
$to = [IO.Path]::Combine($root, 'd00\提交.txt')
$content = 'Windows → LayerFS'
$sequence = [Diagnostics.Stopwatch]::StartNew()
Invoke-Drive {
    $read = [Diagnostics.Stopwatch]::StartNew()
    $files = [IO.Directory]::GetFiles($root, '*', [IO.SearchOption]::AllDirectories)
    if ($files.Count -ne 16384 -or [Collections.Generic.HashSet[string]]::new($files).Count -ne 16384) {
        throw "unexpected tree, found $($files.Count) entries"
    }
    for ($d = 0; $d -lt 64; $d++) {
        $data = [IO.File]::ReadAllBytes([IO.Path]::Combine($root, ('d{0:00}\f127.bin' -f $d)))
        $expected = (('{0:00}/127/' -f $d) * 586).Substring(0,4096)
        if ([Text.Encoding]::ASCII.GetString($data) -cne $expected) { throw "bad data in d$d" }
    }
    $read.Stop()
    "entries=$($files.Count) bytes_read=262144 read_ns=$([long]$read.Elapsed.TotalNanoseconds) cumulative_ns=$([long]$sequence.Elapsed.TotalNanoseconds)"
    [IO.File]::WriteAllText($from, $content)
    $id = Get-FileId $from
    $stream = [IO.File]::Open($from,'Open','Read','ReadWrite,Delete')
    try {
        [IO.File]::Move($from, $to)
        if ((Get-FileId $to) -ne $id -or $stream.ReadByte() -ne 87) { throw 'rename lost open identity' }
    } finally { $stream.Dispose() }
    if ([IO.File]::Exists($from) -or [IO.File]::ReadAllText($to) -cne $content) { throw 'rename failed' }
    "rename_id=$id"
    $process.StandardInput.WriteLine('commit')
    Read-Reply 'COMMITTED '
    "through_commit_ns=$([long]$sequence.Elapsed.TotalNanoseconds)"
    if ([IO.File]::ReadAllText($to) -cne $content) { throw 'stale after Commit' }
}
$verify = [Diagnostics.Stopwatch]::StartNew()
Invoke-Drive {
    if ([IO.File]::Exists($from) -or [IO.File]::ReadAllText($to) -cne $content) { throw 'persistence failed' }
    if ([IO.Directory]::GetFiles([IO.Path]::Combine($root, 'd00')).Count -ne 257) { throw 'wrong directory count' }
}
"verified_fresh_process_ns=$([long]$verify.Elapsed.TotalNanoseconds)"
