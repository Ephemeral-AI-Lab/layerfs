//! The foreground Windows NFS process. The controller owns the two pipes.
#![forbid(unsafe_code)]

#[cfg(windows)]
use layerfs_daemon::application::windows;
#[cfg(windows)]
use std::io::{self, IsTerminal, Read, Write};
use std::process::ExitCode;

#[cfg(windows)]
fn main() -> ExitCode {
    // Keep the same stamp as Hello in the linked image, even under linker GC.
    std::hint::black_box(windows::BUILD_MARKER);
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(stage) => {
            // Setup and Store errors can contain credentials and local paths.
            eprintln!("layerfs-service: {stage}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(windows)]
fn run() -> Result<(), &'static str> {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() != Some(std::ffi::OsStr::new("--windows-nfs-stdin"))
        || args.next().is_some()
        || io::stdin().is_terminal()
    {
        return Err("expected --windows-nfs-stdin and a private setup stream");
    }
    let mut record = Vec::new();
    io::stdin()
        .lock()
        .take(windows::SETUP_LIMIT as u64 + 1)
        .read_to_end(&mut record)
        .map_err(|_| "setup input")?;
    windows::serve(&record, |address| {
        let mut output = io::stdout().lock();
        writeln!(output, "LAYERFS_DAEMON_LISTEN {address}")?;
        output.flush()
    })
}

// A workspace-wide --all-features can select the bin on other targets.
#[cfg(not(windows))]
fn main() -> ExitCode {
    eprintln!("layerfs-service requires Windows");
    ExitCode::FAILURE
}
