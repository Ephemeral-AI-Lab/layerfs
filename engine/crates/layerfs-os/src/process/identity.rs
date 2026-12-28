//! A local process named by its id, kernel start time and boot, so a reused
//! id, or the same id and start time after a reboot or snapshot restore, is
//! never taken for the process that was started. The three facts come from
//! `/proc` on Linux and from `proc_pidinfo`/`sysctl` on macOS (see
//! `darwin.rs`).
use super::{boot, boots_comparable, stat};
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
        self.alive_with(boot().ok())
    }

    /// `alive` with one already-taken boot observation, so a caller that
    /// decides more than liveness (a signal) never reads the boot twice.
    /// Only `Different` (two comparable session ids) takes the process for
    /// dead on the boot alone; `Unknown` (either id is a fallback) proves
    /// nothing either way, so the pid and start time decide.
    fn alive_with(self, current: Option<u128>) -> bool {
        let this_boot = match (self.boot, current) {
            // a record from before boot ids: id and start time alone, as then
            (None, _) => true,
            // a failed boot read verifies nothing: not alive, so a signal
            // is the reported no-op it always was, never a kill of an
            // unverified process
            (Some(_), None) => false,
            (Some(recorded), Some(now)) => compare_boot(recorded, now) != BootRelation::Different,
        };
        match stat(self.pid) {
            Ok(stat) => this_boot && stat.start == self.start && !stat.ended(),
            Err(_) => false,
        }
    }
    /// True only when this process is proven gone: its boot ended (two
    /// comparable session boot ids differ, whatever runs under its id now;
    /// a fallback id involved in the comparison proves nothing, since a
    /// clock change moves it), this kernel answers that no process has its
    /// id, or one under its id was read and is another (its start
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
        // One observation drives the whole comparison: no second read, and
        // a failed read proves nothing. Different only when the two ids are
        // comparable (both session ids): a recorded fallback compared with
        // a later session id of the same boot is Unknown, never gone.
        if let (Some(recorded), Ok(now)) = (self.boot, boot()) {
            if compare_boot(recorded, now) == BootRelation::Different {
                return true;
            }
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
        // One observation for the whole decision: no second boot read, and
        // a failed read keeps the old rule — an unverifiable process is
        // not signalled, and the no-op is reported as before.
        let current = boot().ok();
        if let (Some(recorded), Some(now)) = (self.boot, current) {
            match compare_boot(recorded, now) {
                BootRelation::Same => {}
                // The recorded process's boot ended: nothing is signalled,
                // and the no-op is reported as before.
                BootRelation::Different => return Ok(()),
                // A fallback id moved with the clock, or a fallback met a
                // session id: the process cannot be verified, so report an
                // error rather than a success that was never delivered.
                BootRelation::Unknown => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "the boot ids are not comparable; the process was not signalled",
                    ));
                }
            }
        }
        if !self.alive_with(current) {
            return Ok(());
        }
        match nix::sys::signal::kill(pid(self.pid)?, signal) {
            Ok(()) | Err(nix::errno::Errno::ESRCH) => Ok(()),
            Err(errno) => Err(errno.into()),
        }
    }

}

/// How this kernel's boot id relates to a recorded one.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum BootRelation {
    /// The same boot.
    Same,
    /// Another boot, proven by two comparable session ids (#1613).
    Different,
    /// Not comparable: either id is a fallback (macOS `kern.boottime`),
    /// which a clock change moves, so the pair proves nothing.
    Unknown,
}

/// The relation of two boot ids, comparability from `boots_comparable` on
/// both ids, so a fallback in EITHER position is Unknown (#1701).
fn compare_boot(recorded: u128, current: u128) -> BootRelation {
    if recorded == current {
        BootRelation::Same
    } else if boots_comparable(recorded, current) {
        BootRelation::Different
    } else {
        BootRelation::Unknown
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

#[cfg(test)]
mod tests {
    use super::{compare_boot, BootRelation};

    /// A session id has its high 64 bits set on macOS; a `kern.boottime`
    /// fallback does not. Both mixed directions must be Unknown, never
    /// Different (#1701 review).
    #[test]
    fn boot_relation_covers_both_fallback_directions() {
        let (session, other_session) = (u128::MAX, u128::MAX - 1);
        let boottime = 1_798_000_000_000_000;
        let earlier = 1_790_000_000_000_000;
        assert_eq!(compare_boot(session, session), BootRelation::Same);
        if cfg!(target_os = "linux") {
            assert_eq!(compare_boot(session, other_session), BootRelation::Different);
            // Linux has one id form, so every pair is comparable
            assert_eq!(compare_boot(boottime, session), BootRelation::Different);
            assert_eq!(compare_boot(session, boottime), BootRelation::Different);
            assert_eq!(compare_boot(boottime, earlier), BootRelation::Different);
        } else {
            assert_eq!(compare_boot(session, other_session), BootRelation::Different);
            // a recorded fallback meeting this boot's session id: Unknown
            assert_eq!(compare_boot(boottime, session), BootRelation::Unknown);
            // a recorded session id meeting a fallback now: Unknown
            assert_eq!(compare_boot(session, boottime), BootRelation::Unknown);
            // two fallback ids, a clock change apart: Unknown
            assert_eq!(compare_boot(boottime, earlier), BootRelation::Unknown);
            assert_eq!(compare_boot(boottime, boottime), BootRelation::Same);
        }
    }
}

#[cfg(test)]
mod observation_tests {
    use super::LocalProcess;

    /// A failed boot read must not verify the process: not alive, so a
    /// signal stays a no-op instead of killing an unverified pid (#1701
    /// head review).
    #[test]
    fn a_failed_boot_read_is_not_alive() {
        let me = LocalProcess {
            pid: std::process::id(),
            start: super::stat(std::process::id()).unwrap().start,
            boot: Some(1),
        };
        assert!(!me.alive_with(None));
        // the legacy record (no boot kept) still matches by id and start
        assert!(LocalProcess { boot: None, ..me }.alive_with(None));
        // the matching successful observation is alive
        assert!(me.alive_with(Some(1)));
    }
}
