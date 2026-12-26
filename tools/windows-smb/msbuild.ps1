# Compile through a hard link. Edit the other name with no clean or rebuild.
function Invoke-TestBuild([string]$Drive) {
    $vswhere=Join-Path ([Environment]::GetFolderPath('ProgramFilesX86')) 'Microsoft Visual Studio\Installer\vswhere.exe'
    $vs=& $vswhere -products '*' -latest -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
    $msbuild=Join-Path $vs 'MSBuild\Current\Bin\MSBuild.exe'
    $src="$PSScriptRoot\..\..\engine\crates\layerfs-winfsp\tests\msbuild"
    foreach ($file in 'Workspace.cpp','Workspace.vcxproj') {
        [IO.File]::Copy("$src\$file","$Drive\$file")
    }
    $source="$Drive\Workspace.cpp"
    $alias="$Drive\src\Workspace.cpp"
    $null=[IO.Directory]::CreateDirectory("$Drive\src")
    $code=[ProbeFile]::Link($alias,$source)
    if ($code) {throw "Native compiler input link failed Win32=$code"}
    $previous=$null
    foreach ($phase in 'first','second') {
        if ($phase -eq 'second') {
            $text=[IO.File]::ReadAllText($source).Replace('MSBuild-first','MSBuild-second')
            [IO.File]::WriteAllText($source,$text)
        }
        & $msbuild "$Drive\Workspace.vcxproj" /t:Build /p:Configuration=Release /p:Platform=x64 '/p:WorkspaceSource=src\Workspace.cpp' /nr:false /v:quiet /nologo | Out-Host
        if ($LASTEXITCODE) {throw "MSBuild $phase failed ($LASTEXITCODE)"}
        $products=Get-Products $Drive $phase
        if ($previous -and !(Compare-Object $previous $products)) {throw 'Stale incremental build'}
        $previous=$products
        Write-Host "MSBuild $phase through native hard link verified"
    }
    return $previous
}
function Get-Products([string]$Drive,[string]$Phase) {
    foreach ($file in 'obj\Workspace.obj','out\Workspace.lib') {
        $path="$Drive\$file"
        $text=[Text.Encoding]::ASCII.GetString([IO.File]::ReadAllBytes($path))
        if (!$text.Contains("LayerFS-MSBuild-$Phase")) {throw "Wrong compiler input for $file"}
        (Get-FileHash -LiteralPath $path).Hash
    }
}
