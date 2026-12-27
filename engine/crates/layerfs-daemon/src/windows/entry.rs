//! Paired native entry, with no login in the launch arguments.
use super::{session, Directory, Mount, Result, Store};
use layerfs_protocol::provision::windows::WindowsSetup;
use std::{
    io::{Read, Write},
    process::ExitCode,
};
/// A version match is required before reading the private pipe.
pub const START: &str = "--winfsp-v1";
pub const PROBE: &str = "--probe-winfsp-v1";

/// Detect mismatched installations before sending the Store URL or keys.
/// Like the CLI, this requires a trusted installation directory.
pub fn greeting() -> String {
    format!(
        "LFS-WINFSP/1 {} {}",
        env!("CARGO_PKG_VERSION"),
        env!("LAYERFS_DAEMON_BUILD_IDENTITY")
    )
}

pub fn main() -> ExitCode {
    let args = std::env::args_os()
        .skip(1)
        .map(|arg| arg.into_string())
        .collect::<std::result::Result<Vec<_>, _>>();
    let Ok(args) = args else {
        return ExitCode::from(2);
    };
    if args == ["--version"] {
        println!(
            "layerfs-daemon {} experimental-windows {START}",
            env!("CARGO_PKG_VERSION")
        );
        return ExitCode::SUCCESS;
    }
    if let Err(error) = run(&args) {
        // A disconnected launcher must not turn the original error into a panic.
        let _ = writeln!(std::io::stdout().lock(), "ERR {error}");
        return ExitCode::from(125);
    }
    ExitCode::SUCCESS
}
fn run(args: &[String]) -> Result<()> {
    if args == [PROBE] {
        let version = layerfs_winfsp::Drive::version()?;
        writeln!(std::io::stdout().lock(), "{}\nOK {version}", greeting())?;
        return Ok(());
    }
    let (dir, request) = Mount::parse(args)?;
    let (store_name, _) = super::local::project(request.id)?;
    let home = Directory::checked(dir.into())?;
    layerfs_winfsp::Drive::version()?;
    writeln!(std::io::stdout().lock(), "{}", greeting())?;
    let store = {
        let mut bytes = Vec::new();
        std::io::stdin()
            .lock()
            .take(WindowsSetup::LIMIT as u64 + 1)
            .read_to_end(&mut bytes)?;
        let setup = WindowsSetup::decode(&bytes)?;
        Store::from_setup(setup)?
    };
    store.check_location(&home, store_name)?;
    session::serve(&home, store, request)
}
