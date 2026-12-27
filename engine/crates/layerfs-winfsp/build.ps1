# From a Windows x64 checkout or export with the WinFsp developer component.
# Run in a fresh PowerShell session. The override is local to this build.
param([switch]$Cli)
$ErrorActionPreference = 'Stop'
Push-Location "$PSScriptRoot\..\..\.."
$originalPath = $env:Path
$original = $env:LIBSQLITE3_FLAGS
try {
    # MSVC has no GCC visibility attribute. Preserve all SQLite configuration
    # options apart from the final definition that only controls symbol visibility.
    $env:LIBSQLITE3_FLAGS = ((Get-Content .cargo/config.toml |
        Where-Object { $_ -match '^-[UD]SQLITE_' -and $_ -notmatch 'SQLITE_API' }) -replace ' \\$', '') -join ' '
    $env:Path = "$env:USERPROFILE\.cargo\bin;$env:Path"
    if ($Cli) {
        cargo build --release --locked -p layerfs-cli --bin layerfs -p layerfs-daemon --bin layerfs-daemon
    } else {
        cargo build --release --locked -p layerfs-daemon --example winfsp_spike
    }
    if ($LASTEXITCODE) { throw 'Windows spike build failed' }
} finally {
    $env:LIBSQLITE3_FLAGS = $original
    $env:Path = $originalPath
    Pop-Location
}
