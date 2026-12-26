#Requires -Version 7.4
param([ValidatePattern('^[A-Z]:$')][string]$Drive='R:', [switch]$Child, [switch]$DebugBuild)
$ErrorActionPreference = 'Stop'
if (!$Child) {
    $start = [Diagnostics.ProcessStartInfo]::new((Get-Process -Id $PID).Path)
    $start.UseShellExecute = $false
    foreach ($arg in @('-NoProfile','-NonInteractive','-File',$PSCommandPath,'-Drive',$Drive,'-Child')) {
        $start.ArgumentList.Add($arg)
    }
    if ($DebugBuild) { $start.ArgumentList.Add('-DebugBuild') }
    $process = [Diagnostics.Process]::Start($start)
    if (!$process.WaitForExit(110000)) {
        $process.Kill($true)
        throw 'MSBuild test hung'
    }
    if ($process.ExitCode) { throw 'MSBuild verification failed' }
    return
}
$vswhere = Join-Path ([Environment]::GetFolderPath('ProgramFilesX86')) 'Microsoft Visual Studio\Installer\vswhere.exe'
$installation = & $vswhere -products '*' -latest -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
$msbuild = Join-Path $installation 'MSBuild\Current\Bin\MSBuild.exe'
$profileName = if ($DebugBuild) {'debug'} else {'release'}
$exe = (Resolve-Path "$PSScriptRoot\..\..\..\target\$profileName\layerfs.exe").Path
$env:LAYERFS_ROOT = [IO.Directory]::CreateTempSubdirectory('layerfs-msbuild-').FullName
$env:LAYERFS_CALLER = 'msbuild-test'
function Invoke-LayerCommand {
    & $exe @args
    if ($LASTEXITCODE) { throw "Failed $args" }
}
function Invoke-WorkspaceBuild {
    & $msbuild "$Drive\Workspace.vcxproj" /t:Build /p:Configuration=Release /p:Platform=x64 '/p:WorkspaceSource=current\Workspace.cpp' /nr:false /v:normal
    if ($LASTEXITCODE) { throw "MSBuild exited $LASTEXITCODE" }
}
function Get-Products([string]$Marker) {
    foreach ($path in "$Drive\obj\Workspace.obj","$Drive\out\Workspace.lib") {
        $file = Get-Item -LiteralPath $path
        if ($file.Length -lt 1) { throw "Empty $path" }
        $bytes = [Text.Encoding]::ASCII.GetString([IO.File]::ReadAllBytes($path))
        if (!$bytes.Contains("LayerFS-MSBuild-$Marker")) { throw "Unexpected compiler input in $path" }
        "$($file.Name) $($file.Length) $((Get-FileHash -LiteralPath $path).Hash)"
    }
}
Write-Host "Fixture $env:LAYERFS_ROOT"
Invoke-LayerCommand store create native
Invoke-LayerCommand project init native/msbuild "$PSScriptRoot\tests\msbuild"
Invoke-LayerCommand workspace mount native/msbuild work --host --path $Drive --name build
$name='host:build'
$mounted = $true
try {
    $null = [IO.Directory]::CreateDirectory("$Drive\src")
    Invoke-LayerCommand workspace hardlink host:build Workspace.cpp src/Workspace.cpp
    Invoke-LayerCommand workspace symlink host:build src/ current
    Invoke-WorkspaceBuild
    $initial = Get-Products first
    # MSBuild tracks current\Workspace.cpp. Edit the same inode via its other
    # name, with no clean, changed arguments or explicit Rebuild.
    $source = "$Drive\Workspace.cpp"
    $code = [IO.File]::ReadAllText($source)
    [IO.File]::WriteAllText($source, $code.Replace('MSBuild-first','MSBuild-second'))
    Invoke-WorkspaceBuild
    $before = Get-Products second
    if (!(Compare-Object $initial $before)) { throw 'Incremental build did not change products' }
    Invoke-LayerCommand workspace commit host:build -m 'Build static library on WinFsp'
    Invoke-LayerCommand workspace unmount host:build
    $mounted = $false
    Invoke-LayerCommand workspace mount native/msbuild work --host --path $Drive --name again
    $mounted = $true
    $name='host:again'
    $after = Get-Products second
    if (Compare-Object $before $after) { throw 'Products changed across remount' }
    $after
    Invoke-LayerCommand workspace unmount host:again
    $mounted = $false
    Write-Host 'PASS MSBuild, incremental build across links and remounted binary products'
} finally {
    if ($mounted) { & $exe workspace unmount $name --force --discard }
}
