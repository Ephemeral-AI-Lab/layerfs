#Requires -Version 7.4
# The pinned checkout stays read-only. Import its tracked files, build on
# the selected Windows backend, then invalidate only one compiler input by changing its mtime.
param([Parameter(Mandatory)][string]$Source,
    [ValidatePattern('^[A-Z]:$')][string]$Drive='R:', [switch]$NetworkVolume, [switch]$Smb,
    [string]$PgUrl, [string]$PgUser,
    [string]$CliDirectory='', [switch]$FileAcls, [switch]$Child,
    [ValidateSet('All','Setup','Configure','Full','TestFull','CheckFull','Incremental','TestIncremental','CheckIncremental','Publish')]
    [string]$Stage='All', [string]$Fixture='')
$ErrorActionPreference = 'Stop'
$pg=[bool]$PgUrl
if ($pg -ne [bool]$PgUser -or ($pg -and $Smb)) {throw 'Use -PgUrl and -PgUser together with WinFsp only'}
$connect=$pg -and $Stage -in 'All','Setup'
if ($connect) {
    if (![Console]::IsInputRedirected) {throw 'Pipe one test password line on stdin'}
    [Console]::InputEncoding=[Text.UTF8Encoding]::new($false)
    $password=[Console]::ReadLine()
    if (!$password) {throw 'Missing PostgreSQL password'}
    $OutputEncoding=[Text.UTF8Encoding]::new($false)
}
if ($Smb -and $NetworkVolume) {throw 'Choose SMB or WinFsp network mode'}
$all=$Stage -eq 'All'
if ($Smb -and $all) {throw 'Run SMB in bounded stages from Setup through Publish'}
if (!$all -and !$Fixture) { throw 'Staged runs require -Fixture' }
$Source=(Get-Item -LiteralPath $Source).FullName
$runMode=ConvertTo-Json -Compress -InputObject @($Drive,[bool]$Smb,[bool]$FileAcls,[bool]$NetworkVolume,$Source,$CliDirectory,$pg)
if (!$Child) {
    $start = [Diagnostics.ProcessStartInfo]::new((Get-Process -Id $PID).Path)
    $start.UseShellExecute = $false
    foreach ($arg in @('-NoProfile','-NonInteractive','-File',$PSCommandPath,'-Source',$Source,'-Drive',$Drive,'-Child')) {
        $start.ArgumentList.Add($arg)
    }
    if (!$all) {
        foreach ($arg in @('-Stage',$Stage,'-Fixture',$Fixture)) { $start.ArgumentList.Add($arg) }
    }
    if ($NetworkVolume) { $start.ArgumentList.Add('-NetworkVolume') }
    if ($Smb) { $start.ArgumentList.Add('-Smb') }
    if ($FileAcls) {
        if (!$Smb) {throw 'FileAcls requires SMB'}
        $start.ArgumentList.Add('-FileAcls')
    }
    if ($CliDirectory) {
        $start.ArgumentList.Add('-CliDirectory')
        $start.ArgumentList.Add($CliDirectory)
    }
    if ($pg) {
        foreach ($arg in @('-PgUrl',$PgUrl,'-PgUser',$PgUser)) { $start.ArgumentList.Add($arg) }
    }
    if ($connect) {
        $start.RedirectStandardInput=$true
        $start.StandardInputEncoding=[Text.UTF8Encoding]::new($false)
    }
    $process = [Diagnostics.Process]::Start($start)
    if ($connect) { $process.StandardInput.WriteLine($password); $process.StandardInput.Close(); $password=$null }
    if (!$process.WaitForExit(115000)) {
        $process.Kill($true)
        throw 'JsonCpp test hung'
    }
    if ($process.ExitCode) { throw 'JsonCpp verification failed' }
    return
}
$exe = (Resolve-Path "$PSScriptRoot\..\..\..\target\release\layerfs.exe").Path
$rev='89e2973c754a9c02a49974d839779b151e95afd6'
if ((git -C $Source rev-parse HEAD) -cne $rev) { throw 'Expected JsonCpp 1.9.6' }
$vswhere = Join-Path ([Environment]::GetFolderPath('ProgramFilesX86')) 'Microsoft Visual Studio\Installer\vswhere.exe'
$vs = & $vswhere -products '*' -latest -version '[17.0,18.0)' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
$msbuild = Join-Path $vs 'MSBuild\Current\Bin\MSBuild.exe'
if ($all) {
    $root = [IO.Directory]::CreateTempSubdirectory('layerfs-jsoncpp-').FullName
} else {
    $root=(Get-Item -LiteralPath $Fixture -Force).FullName
    $state="$root\next.txt"
    if ($Stage -eq 'Setup') {
        if (Get-ChildItem -LiteralPath $root -Force) {throw 'Setup needs an empty fixture'}
    } elseif ([IO.File]::ReadAllText($state) -cne "$runMode $Stage") {
        throw 'Wrong fixture, drive or stage'
    }
}
function Complete-Stage([string]$Next) {
    if (!$all) { [IO.File]::WriteAllText($state,"$runMode $Next") }
}
$env:LAYERFS_ROOT=$root
$env:LAYERFS_CALLER='verify-jsoncpp'
# JsonCpp's test sources contain UTF-8 literals even on CP936 installations.
$env:CL='/utf-8'
$store=@()
$volume=@()
$type=[IO.DriveType]::Fixed
if ($NetworkVolume) {
    $volume+='--network-volume'
    $type=[IO.DriveType]::Network
}
if ($Smb) {
    $type=[IO.DriveType]::Network
    $volume=@('--backend','smb')
    $store=@('--backend','smb')
    if ($FileAcls) { $store+='--file-acls' }
    if ($CliDirectory) { $store+=@('--cli-dir',$CliDirectory) }
}
Write-Host "Fixture $root ($type SMB=$Smb)"
function Invoke-Checked([string]$Program) {
    & $Program @args
    if ($LASTEXITCODE) { throw "Failed $Program $args" }
}
function Invoke-Logged([string]$Log,[string]$Program) {
    & $Program @args 2>&1 | Out-File -FilePath "$root\$Log.log" -Encoding utf8
    if ($LASTEXITCODE) {
        Get-Content "$root\$Log.log" -Tail 28
        throw "Failed $Log"
    }
    Get-Content "$root\$Log.log" -Tail 6
}
function Test-Products([string]$Log) {
    if ($Smb) {
        foreach ($program in 'jsoncpp_test.exe','jsontestrunner_exe.exe') {
            Invoke-Checked $exe workspace chmod host:cpp u+x "build/bin/Release/$program"
        }
    }
    $filter=@()
    if ($FileAcls) { $filter=@('-R','^jsoncpp_readerwriter$') }
    Invoke-Logged $Log ctest --test-dir $build -C Release --output-on-failure --no-tests=error @filter
}
if ($all -or $Stage -eq 'Setup') {
    $null=[IO.Directory]::CreateDirectory("$root\input\jsoncpp")
    Invoke-Checked git -C $Source archive --format=tar --output="$root\src.tar" $rev
    Invoke-Checked tar -xf "$root\src.tar" -C "$root\input\jsoncpp"
    if ($pg) {
        $answer=$password | & $exe store connect local $PgUrl --user $PgUser --password-stdin --dry-run
        if ($LASTEXITCODE -or ($answer | ConvertFrom-Json).result -notmatch 'schema=absent') {
            throw 'Use a dedicated empty test database'
        }
        $answer=$password | & $exe store connect local $PgUrl --user $PgUser --password-stdin
        $password=$null
        if ($LASTEXITCODE -or ($answer | ConvertFrom-Json).result -notmatch 'schema=created') {
            throw 'PostgreSQL fixture connection failed'
        }
        Invoke-Checked $exe store doctor local
    } else {
        Invoke-Checked $exe store create local @store
    }
    Invoke-Checked $exe project init local/jsoncpp "$root\input"
    Invoke-Checked $exe workspace mount local/jsoncpp work --host --name cpp --path $Drive --ignore-case @volume
}
$mounted=$true
$keep=$false
try {
    if ([IO.DriveInfo]::new($Drive).DriveType -ne $type) { throw 'Wrong drive type' }
    $build="$Drive\build"
    $code="$Drive\jsoncpp"
    if ($all -or $Stage -eq 'Setup') { Complete-Stage Configure }
    if ($all -or $Stage -eq 'Configure') {
        Invoke-Logged configure cmake -S $code -B $build -G 'Visual Studio 17 2022' -A x64 -DBUILD_SHARED_LIBS=OFF -DBUILD_STATIC_LIBS=ON -DBUILD_OBJECT_LIBS=OFF -DJSONCPP_WITH_TESTS=ON -DJSONCPP_WITH_POST_BUILD_UNITTEST=OFF
        Complete-Stage Full
    }
    if ($all -or $Stage -in 'Full','Incremental') {
        $sln=(Get-Item "$build\ALL_BUILD.vcxproj").FullName
        $options=@($sln,'/t:Build','/p:Configuration=Release','/p:Platform=x64','/m:2','/nr:false','/v:normal')
    }
    if ($all -or $Stage -eq 'Full') {
        Invoke-Logged full $msbuild @options
        $objects=@(Get-ChildItem "$build\src" -Filter '*.obj' -File -Recurse)
        if ($objects.Count -lt 7) { throw "Incomplete build, found $($objects.Count) objects" }
        $before=@{}
        foreach ($obj in $objects) { $before[$obj.FullName]=$obj.LastWriteTimeUtc.Ticks }
        if (!$all) { $before | ConvertTo-Json | Set-Content "$root\objects.json" }
        Complete-Stage TestFull
    }
    if ($all -or $Stage -eq 'TestFull') {
        Test-Products tests-full
        if ($FileAcls) { Complete-Stage CheckFull } else { Complete-Stage Incremental }
    }
    if ($Stage -eq 'CheckFull') {
        Invoke-Logged check-full ctest --test-dir $build -C Release --output-on-failure --no-tests=error -E '^jsoncpp_readerwriter$'
        Complete-Stage Incremental
    }
    if ($all -or $Stage -eq 'Incremental') {
        if (!$all) {
            $before=Get-Content "$root\objects.json" -Raw | ConvertFrom-Json -AsHashtable
            $objects=foreach ($name in $before.Keys) { Get-Item -LiteralPath $name }
        }
        [IO.File]::SetLastWriteTimeUtc("$code\src\lib_json\json_writer.cpp",[DateTime]::UtcNow)
        Invoke-Logged incremental $msbuild @options
        $changed=@(foreach ($obj in $objects) {
            $obj.Refresh()
            if ($obj.LastWriteTimeUtc.Ticks -ne $before[$obj.FullName]) { $obj.Name }
        })
        Write-Host "Full build $($objects.Count) objects, rebuilt $changed"
        if ($changed.Count -ne 1 -or $changed[0] -cne 'json_writer.obj') { throw 'Unexpected incremental work' }
        Complete-Stage TestIncremental
    }
    if ($all -or $Stage -eq 'TestIncremental') {
        Test-Products tests-incremental
        if ($FileAcls) { Complete-Stage CheckIncremental } else { Complete-Stage Publish }
    }
    if ($Stage -eq 'CheckIncremental') {
        Invoke-Logged check-incremental ctest --test-dir $build -C Release --output-on-failure --no-tests=error -E '^jsoncpp_readerwriter$'
        Complete-Stage Publish
    }
    if ($all -or $Stage -eq 'Publish') {
        $products=@(Get-ChildItem $build -File -Recurse -Include 'jsoncpp.lib','jsoncpp_test.exe','jsontestrunner_exe.exe')
        if ($products.Count -ne 3) { throw "Missing products $products" }
        $hashes=$products.FullName | Get-FileHash
        Invoke-Checked $exe workspace commit host:cpp -m 'JsonCpp 1.9.6 MSBuild full and incremental'
        Invoke-Checked $exe workspace unmount host:cpp
        $mounted=$false
        Invoke-Checked $exe workspace mount local/jsoncpp work --host --name cpp --path $Drive --ignore-case @volume
        $mounted=$true
        if ([IO.DriveInfo]::new($Drive).DriveType -ne $type) { throw 'Wrong remount type' }
        foreach ($product in $hashes) {
            if ((Get-FileHash $product.Path).Hash -cne $product.Hash) { throw "Changed product $($product.Path)" }
        }
        Invoke-Checked $exe workspace unmount host:cpp
        $mounted=$false
        Write-Host 'PASS JsonCpp full build, incremental build, unit tests and remounted products'
        Complete-Stage Done
    }
    $keep=$true
} finally {
    if ($mounted -and !$keep) { & $exe workspace unmount host:cpp --force --discard }
}
