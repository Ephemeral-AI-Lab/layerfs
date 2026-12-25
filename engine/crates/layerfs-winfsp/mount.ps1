#requires -Version 7.4
# Interactive launcher for an existing local spike fixture only.
param(
    [ValidatePattern('^spike1217_[a-z0-9_]+$')][string]$Schema = 'spike1217_sample1',
    [ValidatePattern('^[A-Z]$')][string]$Drive = 'R',
    [switch]$ListOnly
)
$ErrorActionPreference = 'Stop'
$root = "$($Drive.ToUpperInvariant()):\"
if ([IO.DriveInfo]::GetDrives().Name -contains $root) { throw "$root is busy" }
$bin = (Resolve-Path "$PSScriptRoot\..\..\..\target\release\examples\winfsp_spike.exe").Path
$linux = @('-d','Ubuntu','-u','layerfs-dev','--exec')
$secret = wsl.exe @linux cat /home/layerfs-dev/lfs-1217/pg.pass
if ($LASTEXITCODE -or $secret -notmatch '^[0-9a-f]{48}$') { throw 'missing fixture password' }

# The named volume survives removal. Stop only the container we just created.
$launch = @'
set -eu
docker volume inspect layerfs-1217-pg >/dev/null
export POSTGRES_PASSWORD="$(cat ~/lfs-1217/pg.pass)"
exec docker run --rm -d --pull=never --name layerfs-1217-db \
  --mount type=volume,src=layerfs-1217-pg,dst=/var/lib/postgresql/data \
  -p 127.0.0.1:55417:5432 -e POSTGRES_PASSWORD -e POSTGRES_DB=layerfs postgres:17-bookworm
'@
$id = wsl.exe @linux bash -lc ($launch.Replace("`r",""))
if ($LASTEXITCODE -or $id -notmatch '^[a-f0-9]{64}$') { throw 'private PostgreSQL startup failed' }
$waiter = $null
$mount = $null
try {
    # Keep Ubuntu alive even when the Windows application is the only client.
    $keep = [Diagnostics.ProcessStartInfo]::new('wsl.exe', "$linux docker wait $id")
    $keep.UseShellExecute = $false
    $keep.CreateNoWindow = $true
    # wsl.exe forwards its stdin even when docker wait reads no input.
    # Keep the launcher's command stream private.
    $keep.RedirectStandardInput = $true
    $keep.RedirectStandardOutput = $true
    $waiter = [Diagnostics.Process]::Start($keep)
    $waiter.StandardInput.Close()
    wsl.exe @linux docker exec $id bash -c 'for i in {1..50}; do pg_isready -q -h 127.0.0.1 -U postgres -d layerfs && exit 0; sleep .2; done; exit 1'
    if ($LASTEXITCODE) { throw 'database did not become ready' }

    $start = [Diagnostics.ProcessStartInfo]::new($bin, "$Schema $($Drive.ToUpperInvariant())")
    $start.UseShellExecute = $false
    $start.CreateNoWindow = $true
    $start.Environment['PATH'] = "C:\Program Files (x86)\WinFsp\bin;$env:PATH"
    $start.RedirectStandardInput = $true
    $start.RedirectStandardOutput = $true
    $start.RedirectStandardError = $true
    $mount = [Diagnostics.Process]::Start($start)
    $errors = $mount.StandardError.ReadToEndAsync()
    $mount.StandardInput.WriteLine($secret)
    $next = 'READY'
    while ($true) {
        $line = $mount.StandardOutput.ReadLineAsync().WaitAsync([TimeSpan]::FromSeconds(15)).GetAwaiter().GetResult()
        if (!$line -or !$line.StartsWith("$next ")) { throw "expected $next, got $line" }
        $line
        if ($next -eq 'UNMOUNTED') { break }
        if ($ListOnly) {
            $entries = [IO.Directory]::GetFileSystemEntries($root)
            "root entries=$($entries.Count)"
            $command = 'unmount'
        } elseif ([Console]::IsInputRedirected) {
            $command = [Console]::ReadLine()
            if ($command -cnotin 'commit','unmount') { throw 'expected commit or unmount on stdin' }
        } else {
            do {
                $command = Read-Host 'Close files first. Type commit or unmount (unmount discards uncommitted edits)'
            } until ($command -cin 'commit','unmount')
        }
        $mount.StandardInput.WriteLine($command)
        $next = if ($command -ceq 'commit') { 'COMMITTED' } else { 'UNMOUNTED' }
    }
    if (!$mount.WaitForExit(3000) -or $mount.ExitCode) { throw 'unclean shutdown' }
} finally {
    if ($mount) {
        if (!$mount.HasExited) {
            $mount.StandardInput.Close()
            if (!$mount.WaitForExit(5000)) { $mount.Kill() }
        }
        [Console]::Error.Write($errors.Result)
        $mount.Dispose()
    }
    wsl.exe @linux docker stop $id | Out-Null
    if ($LASTEXITCODE) { Write-Warning "Check the test container $id" }
    if ($waiter) { $waiter.Dispose() }
}
