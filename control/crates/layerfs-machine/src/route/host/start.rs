//! The host worker's background start (#833).
//!
//! An ordinary call that finds no ready worker (no endpoint, a refused
//! connect, a socket not yet private, or another caller starting one) runs
//! on its direct route, chosen before anything is sent to a worker, and
//! starts the worker without waiting, so the next call finds it ready. The
//! start takes the startup lock without waiting and hands it to the worker
//! as its stdin: the worker keeps it until its endpoints are published, so
//! concurrent first calls start one worker, and one that dies first frees
//! it. A start that fails never fails the call: its reason is in the trace
//! and, when the log can be opened, one line of `log/worker.log`.
use super::client::{probe, worker_log, Probe, Reached};
use super::endpoint::{existing_socket, hold, HostPaths};
use layerfs_home::disk::paths;
use layerfs_home::log::rotate::ROTATE_AT;
use layerfs_home::log::trace;
use layerfs_home::reply::outcome::refused;
use layerfs_protocol::sdk::SdkRefusal;
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::Child;
use std::time::Instant;

/// The most bytes of a failed start's reason its log line keeps.
const START_FAILURE_LIMIT: usize = 1024;
/// The route reason of a call whose worker another caller is starting.
const STARTING: &str = "worker starting";
/// The route reason of a call whose worker holds its lifetime lock with no
/// endpoint published yet (starting without the startup lock, or exiting).
const HELD: &str = "worker not ready";
/// The route reason of the call that started the worker.
const STARTED: &str = "worker started";

impl HostPaths {
    /// The route of an ordinary call that found no ready worker at `path`:
    /// direct, after starting the worker unless another caller is starting
    /// it, or the worker's stream when a start finished meanwhile. A host
    /// machine stopped meanwhile is today's refusal.
    pub(super) fn start_detached(&self, path: &Path, end: Instant) -> Result<Reached, SdkRefusal> {
        let ready = || match probe(path, end)? {
            Probe::Connected(stream) => Ok(Some(stream)),
            _ => Ok(None),
        };
        Ok(match self.start_unless(ready)? {
            Ok(stream) => Reached::Stream(stream, None, false),
            Err(reason) => Reached::Direct(reason),
        })
    }

    /// Starts the worker in the background under the startup lock unless
    /// `ready`, asked once that lock is held, finds it ready (`Ok` with what
    /// it found); otherwise the direct route's reason (`Err`).
    fn start_unless<T>(
        &self,
        ready: impl FnOnce() -> Result<Option<T>, SdkRefusal>,
    ) -> Result<Result<T, String>, SdkRefusal> {
        let startup = match hold(&paths::host_worker_startup_lock(&self.home)) {
            Ok(Some(lock)) => lock,
            Ok(None) => return Ok(Err(STARTING.to_owned())),
            Err(refusal) => return Ok(Err(self.start_failed(&refusal))),
        };
        // a start that finished while this caller took the lock
        if let Some(found) = ready()? {
            return Ok(Ok(found));
        }
        match self.try_hold() {
            Ok(Some(unowned)) => drop(unowned),
            Ok(None) => return Ok(Err(HELD.to_owned())),
            Err(refusal) => return Ok(Err(self.start_failed(&refusal))),
        }
        crate::record::machine::MachineRecord::admit_host(
            &self.home,
            layerfs_home::names::HOST_MACHINE,
        )?;
        // the waiter is admitted before the worker starts: one the OS
        // refuses refuses the start, with no worker to leave unreaped
        let reaper = Reaper::admit();
        match reaper.and_then(|reaper| self.spawn(Some(startup)).map(|child| reaper.keep(child))) {
            Ok(()) => Ok(Err(STARTED.to_owned())),
            Err(refusal) => Ok(Err(self.start_failed(&refusal))),
        }
    }

    /// Whether streamed write `op` goes direct because no worker's write
    /// endpoint is published, decided as a background start decides (and
    /// starting the worker), but before the caller copies a piped input
    /// into its spool, which a direct write would only read back. It never
    /// dials: the write dials an endpoint published meanwhile itself.
    pub fn direct_unless_published(&self, op: &str) -> Result<bool, SdkRefusal> {
        let published = || {
            Ok(existing_socket(&self.writes)?
                .is_some_and(|metadata| metadata.mode() & 0o777 == 0o600))
        };
        if published()? {
            return Ok(false);
        }
        self.check_paths()?;
        crate::record::machine::MachineRecord::admit_host(
            &self.home,
            layerfs_home::names::HOST_MACHINE,
        )?;
        match self.start_unless(|| Ok(published()?.then_some(())))? {
            Ok(()) => Ok(false),
            Err(reason) => {
                trace::step("background_start");
                trace::route(&self.writes.to_string_lossy(), op, "direct", &reason);
                Ok(true)
            }
        }
    }

    /// Names a failed background start as the route reason and appends it
    /// to the worker's log when that log can be opened; best effort.
    fn start_failed(&self, refusal: &SdkRefusal) -> String {
        append_start_failure(&self.home, &refusal.message);
        format!("worker start failed: {}", refusal.message)
    }
}

/// Appends one line naming a failed start to `log/worker.log`, at most
/// [`START_FAILURE_LIMIT`] bytes of `message`, in one `write` to a file
/// opened to append, so concurrent lines never interleave; it takes no lock.
/// A home that is gone is not made again, and a log that reached
/// [`ROTATE_AT`] is not grown: only a spawn, holding the startup lock,
/// rotates it.
fn append_start_failure(home: &Path, message: &str) {
    if !home.is_dir() {
        return;
    }
    let Ok(file) = worker_log(home) else {
        return;
    };
    if file
        .metadata()
        .map_or(true, |found| found.len() >= ROTATE_AT)
    {
        return;
    }
    let mut end = message.len().min(START_FAILURE_LIMIT);
    while !message.is_char_boundary(end) {
        end -= 1;
    }
    let message = message[..end].replace(['\n', '\r'], " ");
    let line = format!("layerfs host worker: background start failed: {message}\n");
    let _ = (&file).write(line.as_bytes());
}

/// The host worker's waiter, admitted before the worker starts and handed
/// the worker once it runs: the worker outlives its caller and is never
/// waited for, except here, so a caller that lives on reaps it when it ends.
/// Admitted and handed no worker (its start failed), it ends at once.
struct Reaper {
    child: std::sync::mpsc::Sender<Child>,
}

impl Reaper {
    /// The named waiter; `Unavailable` when the OS refuses its thread.
    fn admit() -> Result<Self, SdkRefusal> {
        let (child, waited) = std::sync::mpsc::channel::<Child>();
        std::thread::Builder::new()
            .name("layerfs-host-reaper".to_owned())
            .spawn(move || {
                if let Ok(mut child) = waited.recv() {
                    let _ = child.wait();
                }
            })
            .map_err(|error| {
                refused(
                    "Unavailable",
                    format!("could not start the worker's reaper ({error})"),
                )
            })?;
        Ok(Self { child })
    }

    /// Hands `child` to the waiter.
    fn keep(self, child: Child) {
        let _ = self.child.send(child);
    }
}
