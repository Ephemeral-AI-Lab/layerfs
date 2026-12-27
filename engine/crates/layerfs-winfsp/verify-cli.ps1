#Requires -Version 7.4
# Build with build.ps1 -Cli first. Own a fresh Store, not the user's home.
param([switch]$DebugBuild, [ValidatePattern('^[A-Z]:$')][string]$Drive = 'R:', [switch]$Child)
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $false
if (!$Child) {
    $start = [Diagnostics.ProcessStartInfo]::new((Get-Process -Id $PID).Path)
    $start.UseShellExecute = $false
    foreach ($arg in @('-NoProfile','-NonInteractive','-File',$PSCommandPath,'-Drive',$Drive,'-Child')) {
        $start.ArgumentList.Add($arg)
    }
    if ($DebugBuild) { $start.ArgumentList.Add("-DebugBuild") }
    $process = [Diagnostics.Process]::Start($start)
    if (!$process.WaitForExit(110000)) {
        $process.Kill($true)
        throw 'Native CLI test hung'
    }
    if ($process.ExitCode) { throw 'Native CLI verification failed' }
    return
}

$profileName = if ($DebugBuild) { "debug" } else { "release" }
$exe = (Resolve-Path "$PSScriptRoot\..\..\..\target\$profileName\layerfs.exe").Path
$daemon=(Resolve-Path -LiteralPath (Join-Path (Split-Path -Parent $exe) "layerfs-daemon.exe")).Path
$root = [IO.Directory]::CreateTempSubdirectory('layerfs-native-').FullName
$env:LAYERFS_ROOT = $root
$env:LAYERFS_CALLER = 'verify-native'
$env:GIT_CONFIG_NOSYSTEM = '1'
$env:GIT_CONFIG_GLOBAL = 'NUL'
$env:GIT_TERMINAL_PROMPT = '0'
$source = [IO.Directory]::CreateDirectory("$root\source").FullName
$folder = "$root\workspace folder"
$point = "$Drive"
if ([IO.Directory]::Exists("$point\")) { throw "Drive already in use $Drive" }

function Invoke-LayerCommand {
    $output = & $exe @args
    if ($LASTEXITCODE) { throw "Failed $args" }
    $result = ($output | ConvertFrom-Json).result
    Write-Host $result
    return $result
}
function Confirm-Refusal([string]$Reason, [string[]]$Words) {
    $output = & $exe @Words 2>&1
    if ($LASTEXITCODE -ne 125 -or "$output" -notmatch $Reason) {
        throw "Expected refusal $Reason, got $output"
    }
}
function Assert-Native([bool]$Ok, [string]$What) {
    if (!$Ok) { throw $What }
}
function Stop-TestHost($response) {
    if ($response -notmatch 'pid=(\d+)') { throw 'no owner' }
    $hostProcess=[Diagnostics.Process]::GetProcessById([int]$Matches[1])
    Assert-Native ($hostProcess.MainModule.FileName -eq $daemon) 'wrong owner'
    $hostProcess.Kill()
    if (!$hostProcess.WaitForExit(8000)) { throw 'test host did not exit' }
}
function Invoke-GitCheck {
    $output = git @args
    if ($LASTEXITCODE) { throw "Git failed $args" }
    return $output
}
function Confirm-Clean([string]$Name) {
    $status = Invoke-LayerCommand workspace status $Name
    Assert-Native ($status.Contains('dirty_inodes=0 dirty_entries=0')) "dirty $Name"
}

Write-Host "Fixture $root"
[IO.File]::WriteAllText("$source\初始.txt", 'original')
$null = [IO.Directory]::CreateDirectory("$source\many")
foreach ($i in 0..599) { [IO.File]::WriteAllText("$source\many\entry-$i.txt", "entry-$i") }
$null = Invoke-LayerCommand machine doctor native
$null = Invoke-LayerCommand store create local --machine native
$null = Invoke-LayerCommand store doctor local
$null = Invoke-LayerCommand project init local/demo $source
$null = Invoke-LayerCommand branch fork local/demo check main
$active = $null
try {
    $null = Invoke-LayerCommand workspace mount local/demo check --host --path $Drive --name test
    $active = 'host:test'
    Confirm-Clean $active
    Confirm-Refusal 'already in use' @('workspace','mount','local/demo','work','--host','--path',$Drive,'--name','other')
    Assert-Native ([IO.File]::ReadAllText("$point\初始.txt") -ceq 'original') 'import'
    & "$PSScriptRoot\tests\hardlinks.ps1" -Native $root -Mounted "$Drive\"
    $entries = [IO.Directory]::GetFiles("$point\many")
    Assert-Native ($entries.Count -eq 600 -and ($entries | Sort-Object -Unique).Count -eq 600) 'directory resume'
    $dir = [IO.Directory]::CreateDirectory("$point\临时").FullName
    [IO.File]::WriteAllText("$dir\file", 'content')
    $nonEmpty = $false
    try { [IO.Directory]::Delete($dir) } catch [IO.IOException] { $nonEmpty = $true }
    Assert-Native $nonEmpty 'nonempty directory deleted'
    [IO.File]::Move("$dir\file","$point\moved")
    [IO.Directory]::Delete($dir)
    [IO.File]::Delete("$point\moved")
    $temp = [IO.FileStream]::new("$point\delete-me",'CreateNew','Write','None',4096,[IO.FileOptions]::DeleteOnClose)
    $temp.Dispose()
    Assert-Native (![IO.File]::Exists("$point\delete-me")) 'delete on close'
    [IO.File]::WriteAllText("$point\src", 'one')
    [IO.File]::WriteAllText("$point\dst", 'two')
    $shared = [IO.FileShare]::ReadWrite -bor [IO.FileShare]::Delete
    $handle = [IO.File]::Open("$point\src", 'Open', 'Read', $shared)
    try {
        $id = (fsutil.exe file queryfileid "$point\src") -replace '^.*0x',''
        Assert-Native ($LASTEXITCODE -eq 0 -and $id -match '^[a-f0-9]+$') 'file ID'
        [IO.File]::Move("$point\src","$point\dst",$true)
        $after = (fsutil.exe file queryfileid "$point\dst") -replace '^.*0x',''
        Assert-Native ($id -eq $after -and $handle.ReadByte() -eq 111) 'identity over open source rename'
    } finally { $handle.Dispose() }
    Assert-Native ([IO.File]::ReadAllText("$point\dst") -ceq 'one') 'replacement'
    $file = "$point\Case"
    [IO.File]::WriteAllText($file,'abcdef')
    [IO.File]::WriteAllText("$point\case",'lower')
    $open = [IO.File]::Open($file, 'Open','ReadWrite','Read')
    try {
        $open.SetLength(3)
        Confirm-Refusal 'busy' @('workspace','commit',$active)
    } finally { $open.Dispose() }
    [IO.File]::AppendAllText($file,'de')
    $map = [IO.MemoryMappedFiles.MemoryMappedFile]::CreateFromFile($file,[IO.FileMode]::Open)
    try {
        $view = $map.CreateViewAccessor()
        try { $view.Write(1,[byte]88); $view.Flush() } finally { $view.Dispose() }
    } finally { $map.Dispose() }
    Assert-Native ([IO.File]::ReadAllText($file) -ceq 'aXcde') 'mapped write'
    $timestamp = [DateTime]::Parse('2025-02-03T04:05:06Z').ToUniversalTime()
    [IO.File]::SetLastWriteTimeUtc($file,$timestamp)
    [IO.File]::SetAttributes($file,[IO.FileAttributes]::ReadOnly)
    foreach ($kind in 'HardLink','SymbolicLink') {
        $refused = $false
        try { $null = New-Item -ItemType $kind -Path "$point\$kind" -Target $file }
        catch { $refused = $true }
        Assert-Native ($refused -and ![IO.File]::Exists("$point\$kind")) "$kind was not refused cleanly"
    }
    $repo = "$point\repo"
    $null = Invoke-GitCheck init -q $repo
    [IO.File]::WriteAllText("$repo\tracked.txt", 'hello')
    $null = Invoke-GitCheck -C $repo add tracked.txt
    Assert-Native ((Invoke-GitCheck -C $repo status --short) -ceq 'A  tracked.txt') 'Git index'
    Confirm-Refusal 'uncommitted' @('workspace','unmount',$active)
    $commit = Invoke-LayerCommand workspace commit $active -m 'native CLI verification'
    Assert-Native ($commit -match '^committed [a-f0-9]+$') 'Commit outcome'
    Confirm-Clean $active
    Assert-Native ([IO.File]::ReadAllText($file) -ceq 'aXcde') 'live view after Commit'
    $null = Invoke-LayerCommand workspace unmount $active
    $active = $null
    Assert-Native (![IO.Directory]::Exists("$point\")) 'drive still mounted'

    $null = Invoke-LayerCommand workspace mount local/demo check --host --path $folder --name again
    $active = 'host:again'
    Confirm-Clean $active
    Assert-Native (![IO.File]::Exists("$folder\src") -and [IO.File]::ReadAllText("$folder\dst") -ceq "one") "persisted rename"
    Assert-Native ([IO.File]::ReadAllText("$folder\Case") -ceq 'aXcde') 'remounted bytes'
    Assert-Native ([IO.File]::ReadAllText("$folder\case") -ceq 'lower') 'case preservation'
    Assert-Native (([IO.File]::GetAttributes("$folder\Case") -band 1) -eq 1) 'read-only'
    Assert-Native ([IO.File]::GetLastWriteTimeUtc("$folder\Case") -eq $timestamp) 'mtime'
    Assert-Native ((Invoke-GitCheck -C "$folder\repo" status --short) -ceq 'A  tracked.txt') 'Git remount'
    $null = Invoke-LayerCommand workspace unmount $active --discard
    $active = $null
    Assert-Native (![IO.Directory]::Exists($folder)) 'directory still mounted'

    $null = Invoke-LayerCommand workspace mount local/demo work --host --path $Drive --name independent
    $active = 'host:independent'
    Assert-Native (![IO.File]::Exists($file)) 'Branch leaked'
    $held = [IO.File]::Create("$point\held.tmp")
    try {
        $null = Invoke-LayerCommand workspace unmount $active --force --discard
        $active = $null
    } finally { $held.Dispose() }
    Assert-Native (![IO.Directory]::Exists("$point\")) 'force did not detach drive'
    Assert-Native (!(Get-ChildItem "$root\LayerFS-native" -Filter 'overlay-*')) 'overlay leak'
    Assert-Native (!(Get-ChildItem "$root\LayerFS-native" -Filter '*.endpoint')) 'registration leak'
    Write-Host 'PASS native Windows CLI, SQLite, WinFsp and Git'
    & "$PSScriptRoot\tests\compat.ps1"
    & "$PSScriptRoot\tests\recovery.ps1"
    & "$PSScriptRoot\tests\attributes.ps1"
    & "$PSScriptRoot\tests\production.ps1"
    & "$PSScriptRoot\tests\production.ps1" -NetworkVolume
} finally {
    if ($active) { & $exe workspace unmount $active --force --discard }
}
