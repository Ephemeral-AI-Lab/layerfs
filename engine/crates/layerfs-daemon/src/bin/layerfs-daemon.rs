//! Unix filesystem daemon entry. Windows builds select layerfs-service.

/// The build this binary came from, after the marker
/// `layerfs-build-identity:` that `layerfs home get` looks for in the file.
#[cfg(unix)]
#[used]
static BUILD_IDENTITY: &[u8] = concat!(
    "layerfs-build-identity:",
    env!("LAYERFS_DAEMON_BUILD_IDENTITY")
)
.as_bytes();

#[cfg(unix)]
fn main() -> std::process::ExitCode {
    layerfs_daemon::application::main()
}

// Cargo may compile every workspace binary. Never accept the private Windows
// setup under the old executable name, even in an unbundled build.
#[cfg(windows)]
fn main() -> std::process::ExitCode {
    eprintln!("layerfs-daemon is the Unix entry. Use layerfs-service.exe on Windows.");
    std::process::ExitCode::FAILURE
}
