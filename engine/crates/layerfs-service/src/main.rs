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
    let record = setup_input()?;
    windows::serve(&record, |address| {
        let mut output = io::stdout().lock();
        writeln!(output, "LAYERFS_DAEMON_LISTEN {address}")?;
        output.flush()
    })
}

/// A private pipe can remain open after its controller stops making
/// progress. Only the foreground thread can start a daemon. On timeout
/// it exits the process, including the blocked reader, before any setup
/// is decoded or any Store or Workspace directory can be opened.
#[cfg(windows)]
fn setup_input() -> Result<Vec<u8>, &'static str> {
    use std::sync::mpsc::{sync_channel, RecvTimeoutError};
    use std::time::Duration;

    let (send, receive) = sync_channel(1);
    let reader = std::thread::Builder::new()
        .name("layerfs-setup".into())
        .spawn(move || {
            let mut record = Vec::new();
            let result = io::stdin()
                .lock()
                .take(windows::SETUP_LIMIT as u64 + 1)
                .read_to_end(&mut record)
                .map(|_| record);
            let _ = send.send(result);
        })
        .map_err(|_| "setup input")?;
    let result = receive
        .recv_timeout(Duration::from_secs(5))
        .map_err(|e| match e {
            RecvTimeoutError::Timeout => "setup input deadline",
            RecvTimeoutError::Disconnected => "setup input",
        })?;
    reader.join().map_err(|_| "setup input")?;
    result.map_err(|_| "setup input")
}

// A workspace-wide --all-features can select the bin on other targets.
#[cfg(not(windows))]
fn main() -> ExitCode {
    eprintln!("layerfs-service requires Windows");
    ExitCode::FAILURE
}
