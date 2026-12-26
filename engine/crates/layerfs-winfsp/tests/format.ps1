#Requires -Version 7.4
# Run once per direction under an external wall limit of 120 s or less.
param(
    [Parameter(Mandatory)][string]$Writer,
    [Parameter(Mandatory)][string]$Reader,
    [Parameter(Mandatory)][string]$BeforeFeature,
    [ValidatePattern('^[A-Z]:$')][string]$Drive='R:'
)
$ErrorActionPreference='Stop'
$PSNativeCommandUseErrorActionPreference=$false
if ([IO.DriveInfo]::GetDrives().Name -contains "$Drive\") { throw 'drive occupied' }
$hashes=foreach ($exe in $Writer,$Reader,$BeforeFeature) { (Get-FileHash -LiteralPath $exe).Hash }
if (($hashes | Select-Object -Unique).Count -ne 3) { throw 'expected three distinct builds' }
$env:LAYERFS_ROOT=[IO.Directory]::CreateTempSubdirectory('layerfs-format-').FullName
$env:LAYERFS_CALLER='windows-checkpoint-format'
$src=[IO.Directory]::CreateDirectory("$env:LAYERFS_ROOT\source").FullName
$base="$env:LAYERFS_ROOT\LayerFS-native"
function Invoke-Checked([string]$Program) {
    $result=& $Program @args 2>&1
    if ($LASTEXITCODE) { throw "$args failed $LASTEXITCODE $result" }
    ($result | ConvertFrom-Json).result
}
function Assert-View {
    if ([IO.File]::ReadAllText("$Drive\old") -cne 'unchanged' -or
        (Get-FileHash -LiteralPath "$Drive\new").Hash -cne $expected -or
        (Get-FileHash -LiteralPath "$Drive\alias").Hash -cne $expected) { throw 'bytes differ' }
}
"WRITER $($hashes[0]) READER $($hashes[1]) OLD $($hashes[2])"
[IO.File]::WriteAllText("$src\old",'unchanged')
$null=Invoke-Checked $Writer store create local
$null=Invoke-Checked $Writer project init local/test $src
$null=Invoke-Checked $Writer workspace mount local/test work --host --path $Drive --name first
try {
    $bytes=[byte[]]::new(552031)
    [Random]::new(1217).NextBytes($bytes)
    [IO.File]::WriteAllBytes("$Drive\new",$bytes)
    $expected=(Get-FileHash -LiteralPath "$Drive\new").Hash
    $null=Invoke-Checked $Writer workspace hardlink host:first new alias
    $answer=Invoke-Checked $Writer workspace checkpoint host:first
    if ($answer -cnotmatch '^checkpoint ([0-9a-f]{32})$') { throw 'missing receipt' }
    $id=$Matches[1]
} finally { $null=Invoke-Checked $Writer workspace unmount host:first --discard }
$artifact="$base\checkpoint-$id.lfc"
$seal=(Get-FileHash -LiteralPath $artifact).Hash
$reply=& $BeforeFeature workspace recover host:older --checkpoint $id --path $Drive 2>&1
if ($LASTEXITCODE -ne 2 -or "$reply" -notmatch 'workspace recover' -or
    [IO.Directory]::Exists("$Drive\") -or (Get-ChildItem $base -Filter '*.endpoint') -or
    (Get-FileHash -LiteralPath $artifact).Hash -cne $seal) { throw "unexpected old CLI response $reply" }
$null=Invoke-Checked $Reader workspace mount local/test work --host --path $Drive --name control
try {
    if ([IO.File]::ReadAllText("$Drive\old") -cne 'unchanged' -or
        [IO.File]::Exists("$Drive\new") -or [IO.File]::Exists("$Drive\alias")) { throw 'base moved' }
} finally { $null=Invoke-Checked $Reader workspace unmount host:control }
$null=Invoke-Checked $Reader workspace recover host:view --checkpoint $id --path $Drive
try {
    Assert-View
    $result=Invoke-Checked $Reader workspace commit host:view -m 'Publish recovered view'
    if ($result -cnotmatch '^committed ') { throw "unexpected Commit $result" }
} finally { $null=Invoke-Checked $Reader workspace unmount host:view --discard }
$null=Invoke-Checked $Writer workspace mount local/test work --host --path $Drive --name again
try { Assert-View }
finally { $null=Invoke-Checked $Writer workspace unmount host:again }
if ((Get-FileHash -LiteralPath $artifact).Hash -cne $seal) { throw 'export changed' }
"PASS LFSWCP01 old refusal, immutable artifact, cross-build recovery, Commit and remount $expected"
