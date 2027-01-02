//! How one command is stopped (compute-plane 2.0 §5.3, layerfs-project#113):
//! the backend fills its stop handle in at spawn ([`Stop`], reported through
//! [`ExecSlot`]) and acts on it at cancel ([`cancel`]). There are two forms.
//!
//! - `Cgroup { path }` (`namespaces`): the command's own child cgroup,
//!   `<sandbox cgroup>/ws-<workspace id>/exec-<exec id>`. Cancel sends
//!   `SIGTERM` to its processes, waits up to the grace, then writes
//!   `cgroup.kill` and checks it is empty; a child that left its process
//!   group ends too. Once it is empty, the cancel removes the group: the run
//!   that waited for the command removes it only if nothing else of it was
//!   left when the command ended, and a signalled child may end after that.
//! - `Group { pgid, leader }` (`process`): the command's own process
//!   group, known by its leader (id, start time, boot) against id reuse.
//!   Cancel sends `SIGTERM` to the group, waits up to the grace, then
//!   `SIGKILL`. A child that calls `setsid` itself escapes it.
//!
//! Cancel is one explicit attempt: nothing here times a command out,
//! retries or replays.
use layerfs_os::process::LocalProcess;
use nix::sys::signal::Signal;
use std::{
    io,
    path::PathBuf,
    time::{Duration, Instant},
};

/// One command's stop handle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Stop {
    /// Its own cgroup (`namespaces`).
    Cgroup {
        /// The cgroup's directory on this kernel.
        path: PathBuf,
    },
    /// Its own process group (`process`).
    Group {
        /// The group's id: its leader's process id.
        pgid: u32,
        /// The group's leader, against id reuse.
        leader: LocalProcess,
    },
}

impl Stop {
    /// Which form it is, as an exec result names it: `cgroup` or `group`.
    pub fn form(&self) -> &'static str {
        match self {
            Self::Cgroup { .. } => "cgroup",
            Self::Group { .. } => "group",
        }
    }
}

/// What one command's spawn names: the Workspace and exec ids its own
/// cgroup is named by (`namespaces`), and `spawned`, told the command's
/// stop handle while its process waits to become the command. A `spawned`
/// that fails ends that process, the command never runs, and the run
/// answers that failure.
pub struct ExecSlot<'a> {
    /// The Workspace's id (64 hex digits).
    pub workspace: &'a str,
    /// The command's exec id, unique in its Workspace.
    pub exec: &'a str,
    /// Told the stop handle once it is known.
    pub spawned: &'a mut dyn FnMut(&Stop) -> io::Result<()>,
}

/// How a cancel ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cancelled {
    /// Nothing of the command ran: it had ended already.
    Ended,
    /// Its processes were ended with this signal: `SIGTERM` within the
    /// grace, else `SIGKILL`.
    Signalled(Signal),
}

/// Pause between two looks at a signalled command.
const PAUSE: Duration = Duration::from_millis(20);
/// Wait for its processes to be gone after the kill.
const KILL_WAIT: Duration = Duration::from_secs(5);

/// A name usable as one path component of a stop handle: 1 to 128 ASCII
/// letters, digits, `.`, `_` or `-`, not starting with `.` or `-`.
pub fn component(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && !name.starts_with(['.', '-'])
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Whether any process of the command `stop` names still runs.
pub fn running(stop: &Stop) -> io::Result<bool> {
    match stop {
        #[cfg(target_os = "linux")]
        Stop::Cgroup { path } => crate::backend::namespaces::ExecGroup(path).running(),
        #[cfg(not(target_os = "linux"))]
        Stop::Cgroup { .. } => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "a cgroup stop handle is acted on by the Linux kernel that holds it",
        )),
        Stop::Group { pgid, leader } => {
            crate::backend::process::instance::groups::Led(*pgid, *leader).running()
        }
    }
}

/// Releases what `stop` names once nothing of it runs (best effort).
pub fn release(stop: &Stop) {
    match stop {
        #[cfg(target_os = "linux")]
        Stop::Cgroup { path } => crate::backend::namespaces::ExecGroup(path).release(),
        #[cfg(not(target_os = "linux"))]
        Stop::Cgroup { .. } => {}
        Stop::Group { pgid, leader } => {
            crate::backend::process::instance::groups::Led(*pgid, *leader).release()
        }
    }
}

/// What [`end_all`] answers when all that is left of the commands was sent
/// `SIGKILL`, again at each look, and nothing else went wrong.
pub(crate) const STUCK: &str = "Workspace commands still running after SIGKILL";

/// Signal all of a retiring Workspace's groups before waiting. Reserve
/// the latter half of a short budget for observing the kill. A failure
/// on one handle never prevents another group receiving its signals.
pub(crate) fn end_all(stops: &[Stop], deadline: Instant) -> io::Result<()> {
    let groups: Vec<Box<dyn Stoppable + '_>> = stops
        .iter()
        .map(|stop| -> io::Result<Box<dyn Stoppable + '_>> {
            match stop {
                #[cfg(target_os = "linux")]
                Stop::Cgroup { path } => Ok(Box::new(crate::backend::namespaces::ExecGroup(path))),
                #[cfg(not(target_os = "linux"))]
                Stop::Cgroup { .. } => Err(io::Error::other("cgroup requires Linux")),
                Stop::Group { pgid, leader } => Ok(Box::new(
                    crate::backend::process::instance::groups::Led(*pgid, *leader),
                )),
            }
        })
        .collect::<io::Result<_>>()?;
    let groups: Vec<_> = groups.iter().map(|group| group.as_ref()).collect();
    end_groups(groups, deadline)
}

fn end_groups(mut groups: Vec<&dyn Stoppable>, deadline: Instant) -> io::Result<()> {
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
        loop {
            groups.retain(|group| match group.running() {
                Ok(false) => {
                    group.release();
                    false
                }
                Ok(true) => {
                    // macOS can miss a process that is just being forked.
                    if let Some(Err(cause)) = kill.then(|| group.kill()) {
                        error.get_or_insert(cause);
                    }
                    true
                }
                Err(cause) => {
                    error.get_or_insert(cause);
                    true
                }
            });
            if groups.is_empty() {
                return Ok(());
            }
            let remaining = until.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            std::thread::sleep(PAUSE.min(remaining));
        }
    }
    Err(error.unwrap_or_else(|| io::Error::other(STUCK)))
}

/// Ends one command, allowing its individual grace period.
pub fn cancel(stop: &Stop, grace: Duration) -> io::Result<Cancelled> {
    match stop {
        #[cfg(target_os = "linux")]
        Stop::Cgroup { path } => {
            let group = crate::backend::namespaces::ExecGroup(path);
            ended(&group, grace)
        }
        #[cfg(not(target_os = "linux"))]
        Stop::Cgroup { .. } => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "a cgroup stop handle is acted on by the Linux kernel that holds it",
        )),
        Stop::Group { pgid, leader } => ended(
            &crate::backend::process::instance::groups::Led(*pgid, *leader),
            grace,
        ),
    }
}

/// Ends the command `stop` names once with the kill alone, no `SIGTERM`
/// first: a cancel already answered as `SIGKILL` (it came before the
/// handle was told) leaves the command no grace, and its exit reports 137.
/// A command with nothing left running is [`Cancelled::Ended`].
pub fn kill(stop: &Stop) -> io::Result<Cancelled> {
    match stop {
        #[cfg(target_os = "linux")]
        Stop::Cgroup { path } => killed(&crate::backend::namespaces::ExecGroup(path)),
        #[cfg(not(target_os = "linux"))]
        Stop::Cgroup { .. } => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "a cgroup stop handle is acted on by the Linux kernel that holds it",
        )),
        Stop::Group { pgid, leader } => killed(&crate::backend::process::instance::groups::Led(
            *pgid, *leader,
        )),
    }
}

/// What a stop handle acts on: its running processes, a signal to all of
/// them, and the kill that cannot be refused.
pub(crate) trait Stoppable {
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

/// Every answer but an error comes once nothing of `group` runs, after its
/// [`Stoppable::release`].
fn ended(group: &dyn Stoppable, grace: Duration) -> io::Result<Cancelled> {
    if !group.running()? {
        group.release();
        return Ok(Cancelled::Ended);
    }
    group.signal(Signal::SIGTERM)?;
    if gone(group, grace)? {
        group.release();
        return Ok(Cancelled::Signalled(Signal::SIGTERM));
    }
    killed(group)
}

/// The kill, then up to [`KILL_WAIT`] for its processes to be gone.
fn killed(group: &dyn Stoppable) -> io::Result<Cancelled> {
    if !group.running()? {
        group.release();
        return Ok(Cancelled::Ended);
    }
    group.kill()?;
    if gone(group, KILL_WAIT)? {
        group.release();
        return Ok(Cancelled::Signalled(Signal::SIGKILL));
    }
    Err(io::Error::other(
        "a process of the command still runs after SIGKILL",
    ))
}

/// Waits up to `wait` for `group` to have no process left.
fn gone(group: &dyn Stoppable, wait: Duration) -> io::Result<bool> {
    let deadline = Instant::now() + wait;
    loop {
        if !group.running()? {
            return Ok(true);
        }
        if Instant::now() >= deadline {
            return Ok(false);
        }
        std::thread::sleep(PAUSE.min(deadline.saturating_duration_since(Instant::now())));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    struct Resistant<'a> {
        terms: &'a Cell<usize>,
        killed: Cell<bool>,
    }

    impl Stoppable for Resistant<'_> {
        fn running(&self) -> io::Result<bool> {
            Ok(!self.killed.get())
        }

        fn signal(&self, signal: Signal) -> io::Result<()> {
            assert_eq!(signal, Signal::SIGTERM);
            self.terms.set(self.terms.get() + 1);
            Ok(())
        }

        fn kill(&self) -> io::Result<()> {
            assert_eq!(
                self.terms.get(),
                32,
                "all groups must receive TERM before escalation"
            );
            assert!(!self.killed.replace(true));
            Ok(())
        }

        fn release(&self) {
            assert!(self.killed.get());
        }
    }

    /// Its first kill misses one process.
    struct Forking(Cell<usize>);

    impl Stoppable for Forking {
        fn running(&self) -> io::Result<bool> {
            Ok(self.0.get() < 2)
        }

        fn signal(&self, _: Signal) -> io::Result<()> {
            Ok(())
        }

        fn kill(&self) -> io::Result<()> {
            self.0.set(self.0.get() + 1);
            Ok(())
        }

        fn release(&self) {}
    }

    #[test]
    fn one_grace_for_all_resistant_commands_even_when_the_deadline_has_elapsed() {
        let terms = Cell::new(0);
        let commands: Vec<_> = (0..32)
            .map(|_| Resistant {
                terms: &terms,
                killed: Cell::new(false),
            })
            .collect();
        let targets = commands
            .iter()
            .map(|group| group as &dyn Stoppable)
            .collect();
        end_groups(targets, Instant::now()).unwrap();
        assert!(commands.iter().all(|command| command.killed.get()));
        // A later cleanup may still find the marked records. Only groups
        // that still run need signals. Resistant::kill also rejects a repeat.
        let targets = commands
            .iter()
            .map(|group| group as &dyn Stoppable)
            .collect();
        end_groups(targets, Instant::now()).unwrap();
        assert_eq!(terms.get(), 32);
        // Without time left one is not looked at again after its second kill.
        let forking = Forking(Cell::new(0));
        end_groups(vec![&forking], Instant::now()).unwrap_err();
        assert_eq!(
            forking.0.get(),
            2,
            "what the first kill missed is killed too"
        );
    }
}
