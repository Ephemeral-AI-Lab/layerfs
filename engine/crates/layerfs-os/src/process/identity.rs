//! A local process named by its id, kernel start time and boot, so a reused
//! id, or the same id and start time after a reboot or snapshot restore, is
//! never taken for the process that was started. The three facts come from
//! `/proc` on Linux and from `proc_pidinfo`/`sysctl` on macOS (see
//! `darwin.rs`).
use super::{boot, stat};
use nix::{sys::signal::Signal, unistd::Pid};
use std::io;

/// One started process: its id, its start time in clock ticks since boot
/// (`/proc/<pid>/stat` field 22) and the boot it started in
/// (`/proc/sys/kernel/random/boot_id`). All must match for it to count as
/// alive.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LocalProcess {
    /// The process id.
    pub pid: u32,
    /// The start time: clock ticks since boot on Linux, microseconds since
    /// the epoch on macOS; 0 when its writer could not read it.
    pub start: u64,
    /// The boot id as a number. `None` only for a record written before boot
    /// ids were kept: it is matched by id and start time alone, as it was
    /// then, and never signalled.
    pub boot: Option<u128>,
}

impl LocalProcess {
    /// The process running now under `pid`, read once from this kernel, in
    /// this boot.
    pub fn observe(pid: u32) -> io::Result<Self> {
        let stat = stat(pid)?;
        Ok(Self {
            pid,
            start: stat.start,
            boot: Some(boot()?),
        })
    }
    /// True while this exact process exists and has not exited: a zombie
    /// (or a dead entry) is not alive, and another process under the same id
    /// has another start time or another boot.
    pub fn alive(self) -> bool {
        let this_boot = self
            .boot
            .is_none_or(|recorded| boot().ok() == Some(recorded));
        match stat(self.pid) {
            Ok(stat) => this_boot && stat.start == self.start && !stat.ended(),
            Err(_) => false,
        }
    }
    /// True only when this process is proven gone: its boot ended (this
    /// kernel's boot, read without error, differs from the recorded one,
    /// whatever runs under its id now), this kernel answers that no process
    /// has its id, or one under its id was read and is another (its start
    /// time differs) or has ended (a zombie or a dead entry). The boot is
    /// asked first: after a reboot the id may belong to another user's
    /// process, which cannot be read. A read that fails for any other
    /// reason (a permission refusal, a boot id that cannot be read) proves
    /// nothing, so it is false, where [`Self::alive`] would also be false:
    /// what deletes a process's state on its absence asks this, never
    /// `!alive()`. A read that answers no such process is checked once
    /// more by signal 0 ([`absent`]): macOS's read also answers it when the
    /// call failed without an error number, which proves nothing. A start of
    /// 0 is unknown: a process running under the id then proves nothing
    /// either way, while an absent or ended one still proves it gone.
    pub fn gone(self) -> bool {
        if self
            .boot
            .is_some_and(|recorded| boot().is_ok_and(|now| now != recorded))
        {
            return true;
        }
        match stat(self.pid) {
            Err(error) => error.kind() == io::ErrorKind::NotFound && absent(self.pid),
            Ok(stat) => (self.start != 0 && stat.start != self.start) || stat.ended(),
        }
    }
    /// Sends `signal` once, only after this exact process was observed alive.
    pub fn signal(self, signal: Signal) -> io::Result<()> {
        if self.boot.is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "a local process recorded without its boot is never signalled",
            ));
        }
        if !self.alive() {
            return Ok(());
        }
        match nix::sys::signal::kill(pid(self.pid)?, signal) {
            Ok(()) | Err(nix::errno::Errno::ESRCH) => Ok(()),
            Err(errno) => Err(errno.into()),
        }
    }
}

/// Whether this kernel answers that no process has id `id`: signal 0
/// (`kill(id, 0)`, which delivers nothing) refused `ESRCH`. A process of
/// another user (`EPERM`) or a zombie exists.
fn absent(id: u32) -> bool {
    pid(id).is_ok_and(|id| {
        matches!(
            nix::sys::signal::kill(id, None),
            Err(nix::errno::Errno::ESRCH)
        )
    })
}

/// What this kernel says of one process.
#[derive(Clone, Copy, Debug)]
pub struct Stat {
    /// Its state letter (`Z` a zombie, `X`/`x` dead).
    pub state: u8,
    /// Its process group.
    pub group: u32,
    /// Its start time, as [`LocalProcess::start`].
    pub start: u64,
}

impl Stat {
    /// A zombie or a dead entry: it runs nothing any more.
    pub fn ended(self) -> bool {
        matches!(self.state, b'Z' | b'X' | b'x')
    }
}

/// A process id as the kernel's signed type.
pub fn pid(id: u32) -> io::Result<Pid> {
    i32::try_from(id)
        .map(Pid::from_raw)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "process id width"))
}
