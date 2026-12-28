//! Thin actual deployment CLI; no launcher or shell command mode.
#[cfg(unix)]
use super::{
    super::{Application, ApplicationError},
    config,
};
#[cfg(unix)]
use std::{
    io::{self, Write},
    net::TcpListener,
    path::Path,
    process::ExitCode,
};

/// Runs the Linux filesystem application from one protected configuration file.
/// Args/env carry no key and no command; ordinary runtime execution is separate.
#[cfg(unix)]
pub fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(cause) => {
            eprintln!("{cause}");
            ExitCode::FAILURE
        }
    }
}
/// The flag that puts the daemon in a session of its own, so a daemon
/// started from a terminal (host mode) outlives that terminal and its
/// process group. Absent, the daemon stays where its launcher put it.
pub const NEW_SESSION: &str = "--new-session";
/// `--flush-volume <dir>`: flush the volume mounted there and end. The daemon
/// runs itself so for the NFS write-back it may have to give up.
pub const FLUSH_VOLUME: &str = "--flush-volume";
#[cfg(unix)]
fn run() -> Result<(), ApplicationError> {
    let usage = || {
        ApplicationError::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            "usage: layerfs-daemon --config <protected-file> [--new-session] | --flush-volume <dir>",
        ))
    };
    let mut args = std::env::args_os();
    let _program = args.next();
    let first = args.next();
    if first.as_deref() == Some(std::ffi::OsStr::new(FLUSH_VOLUME)) {
        let (Some(directory), None) = (args.next(), args.next()) else {
            return Err(usage());
        };
        return crate::workspace::flush_volume(Path::new(&directory))
            .map_err(|detail| ApplicationError::Io(io::Error::other(detail)));
    }
    if first.as_deref() != Some(std::ffi::OsStr::new("--config")) {
        return Err(usage());
    }
    let path = args.next().ok_or_else(|| {
        ApplicationError::Io(io::Error::new(io::ErrorKind::InvalidInput, "config path"))
    })?;
    let session = match args.next() {
        None => false,
        Some(flag) if flag == NEW_SESSION => true,
        Some(_) => {
            return Err(ApplicationError::Io(io::Error::new(
                io::ErrorKind::InvalidInput,
                "unexpected argument",
            )))
        }
    };
    if args.next().is_some() {
        return Err(usage());
    }
    // One attempt, before anything else: a process group leader is refused
    // `EPERM`, and the daemon then does not start.
    if session {
        nix::unistd::setsid().map_err(|errno| ApplicationError::Io(errno.into()))?;
    }
    let setup = config::read(Path::new(&path)).map_err(ApplicationError::Io)?;
    let listener = TcpListener::bind(&setup.listen).map_err(ApplicationError::Io)?;
    let idle = setup.idle_exit.clone();
    let application = Application::start(setup)?;
    println!(
        "LAYERFS_DAEMON_LISTEN {}",
        listener.local_addr().map_err(ApplicationError::Io)?
    );
    io::stdout().flush().map_err(ApplicationError::Io)?;
    if let Some(idle) = idle {
        super::idle::watch(&application, idle).map_err(ApplicationError::Io)?;
    }
    // A daemon without its trim watcher still serves: it only keeps the
    // memory its Commits freed, as before layerfs-project#352.
    if layerfs_os::process::TRIMS {
        if let Err(error) = layerfs_os::process::heap::watch(application.quiet.clone()) {
            eprintln!("layerfs-daemon: heap trim watcher not started: {error}");
        }
    }
    application.serve(listener)
}
