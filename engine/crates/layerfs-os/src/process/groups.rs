//! One Unix process-group shutdown budget shared by all stop handles.
//! Backend handles own the signal delivery and the proof of exit.
use nix::sys::signal::Signal;
use std::{
    io,
    time::{Duration, Instant},
};

/// Pause between two looks at a signalled command.
pub const PAUSE: Duration = Duration::from_millis(20);
/// Wait for its processes to be gone after the kill.
pub const KILL_WAIT: Duration = Duration::from_secs(5);

/// What a stop handle acts on: its running processes, a signal to all of
/// them, and the kill that cannot be refused.
pub trait Stoppable {
    /// Whether any of its processes still runs.
    fn running(&self) -> io::Result<bool>;
    /// Sends `signal` to each of its processes once.
    fn signal(&self, signal: Signal) -> io::Result<()>;
    /// Ends every one of its processes with `SIGKILL`.
    fn kill(&self) -> io::Result<()>;
    /// Once nothing of it runs: removes what the handle names, if anything
    /// is left of it (a command's own cgroup). Best effort, one attempt;
    /// what cannot be removed stays and ends with its Sandbox.
    fn release(&self);
}

/// Send TERM to every running group before waiting. Escalate once
/// for survivors and release only handles known to have stopped.
pub fn end_groups(mut groups: Vec<&dyn Stoppable>, deadline: Instant) -> io::Result<()> {
    let now = Instant::now();
    let grace = now + (deadline.saturating_duration_since(now) / 2).min(KILL_WAIT);
    let mut error = None;
    for (kill, until) in [(false, grace), (true, deadline)] {
        for group in &groups {
            if !matches!(group.running(), Ok(true)) {
                continue;
            }
            let signal = if kill {
                group.kill()
            } else {
                group.signal(Signal::SIGTERM)
            };
            if let Err(cause) = signal {
                error.get_or_insert(cause);
            }
        }
        let empty = super::wait_bounded(until, PAUSE, || {
            groups.retain(|group| match group.running() {
                Ok(false) => {
                    group.release();
                    false
                }
                Ok(true) => true,
                Err(cause) => {
                    error.get_or_insert(cause);
                    true
                }
            });
            Ok::<_, io::Error>(groups.is_empty().then_some(()))
        })?;
        if empty.is_some() {
            return Ok(());
        }
    }
    Err(error.unwrap_or_else(|| io::Error::other("Workspace commands still running after SIGKILL")))
}
