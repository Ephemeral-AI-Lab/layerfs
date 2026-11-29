//! The opt-in idle ending of a host-mode daemon (`DaemonSetup::idle_exit`).
//!
//! Once the daemon is ControlReady and its registry holds no Workspace and
//! no bind in flight, a quiet period of `after_ms` starts; any admission or
//! departure restarts it. When it passes, the daemon takes its launcher's
//! environment guard with one non-blocking exclusive `flock`. Not taken, the
//! period starts again. Taken, the registry is checked once more under the
//! startup state's lock; a Workspace that appeared releases the guard and
//! the period starts again. Otherwise the daemon gives its Store back as a
//! normal stop does, writes `LAYERFS_DAEMON_IDLE_EXIT` and exits 0 still
//! holding the guard, which the kernel releases with the process.
use super::super::Application;
use layerfs_protocol::{daemon::DaemonPhase, provision::daemon_setup::IdleExit};
use nix::fcntl::{Flock, FlockArg};
use std::{
    fs::File,
    io::{self, Write},
    sync::Arc,
    thread,
    time::Duration,
};

/// The line an idle ending writes to the daemon's log, so its launcher can
/// tell it from a crash; defined beside [`IdleExit`].
pub use layerfs_protocol::provision::daemon_setup::IDLE_EXIT_MARKER as IDLE_EXIT;

/// Starts the one watcher thread; it ends only with the process.
pub(super) fn watch(application: &Arc<Application>, idle: IdleExit) -> io::Result<()> {
    let application = application.clone();
    thread::Builder::new()
        .name("layerfs-idle".into())
        .spawn(move || run(&application, &idle))
        .map(drop)
}

fn run(application: &Application, idle: &IdleExit) {
    let quiet = Duration::from_millis(u64::from(idle.after_ms));
    let mut reported = false;
    loop {
        // Not ready yet (or its registry is unreadable): look again later.
        let Some(service) = ready(application) else {
            thread::sleep(quiet);
            continue;
        };
        let changes = service.changes();
        let (Some(seen), Some(held)) = (changes.count(), service.workspaces()) else {
            thread::sleep(quiet);
            continue;
        };
        // While a Workspace is held only a registry change can end that:
        // sleep until one comes, without a timer.
        if held != 0 {
            changes.wait_moved(seen);
            continue;
        }
        if changes.moved(seen, quiet) {
            continue;
        }
        let guard = match File::open(&idle.guard)
            .map_err(|error| error.to_string())
            .and_then(|file| {
                Flock::lock(file, FlockArg::LockExclusiveNonblock)
                    .map_err(|(_, errno)| errno.to_string())
            }) {
            Ok(guard) => guard,
            Err(cause) => {
                // Held by a placement or mount, or not there yet: wait again.
                if !reported {
                    reported = true;
                    let _ = writeln!(io::stderr().lock(), "LAYERFS_DAEMON_IDLE_GUARD {cause}");
                }
                continue;
            }
        };
        if end(application, seen) {
            let _ = writeln!(io::stderr().lock(), "{IDLE_EXIT}");
            std::process::exit(0);
        }
        drop(guard);
    }
}

fn ready(application: &Application) -> Option<Arc<crate::workspace::Service>> {
    let state = application.state.lock().ok()?;
    if state.startup.phase != DaemonPhase::ControlReady {
        return None;
    }
    state.startup.service.clone()
}

/// Under the startup state's lock: still ready, and the Service decides
/// atomically with every bind that it is empty and unchanged since the
/// quiet period began ([`Service::close_if_idle`]); a bind that comes later,
/// even through a Service a connection already holds, is refused. Then the
/// Service leaves the state and gives back what a normal stop does.
///
/// [`Service::close_if_idle`]: crate::workspace::Service::close_if_idle
fn end(application: &Application, seen: u64) -> bool {
    let Ok(mut state) = application.state.lock() else {
        return false;
    };
    let quiet = state.startup.phase == DaemonPhase::ControlReady
        && state
            .startup
            .service
            .as_ref()
            .is_some_and(|service| service.close_if_idle(seen));
    if !quiet {
        return false;
    }
    let service = state.startup.service.take();
    let existing = state.startup.existing.take();
    let installed = state.startup.installed.take();
    drop(state);
    if let Some(service) = &service {
        service.close_bound();
    }
    drop((service, existing, installed));
    true
}
