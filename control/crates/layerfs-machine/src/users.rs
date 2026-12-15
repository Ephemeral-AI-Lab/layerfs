//! What a machine holds that its own records do not say: its Stores and
//! Sandboxes, read from their records by the crates above this one, which
//! pass these reads in (layerfs-project#104), and the steps a machine call
//! takes on them ([`MachineUsers`]). A machine call runs each at the point
//! it ran before, under the same locks.
use layerfs_home::reply::events::Events;
#[cfg(feature = "machine")]
use layerfs_home::reply::outcome::Outcome;
use layerfs_protocol::sdk::SdkRefusal;
use std::path::Path;

/// A read of the names on machine `name` in home `home`.
type Names = fn(home: &Path, name: &str) -> Result<Vec<String>, SdkRefusal>;
/// An `InUse` check on machine `name` in home `home`.
type Check = fn(home: &Path, name: &str) -> Result<(), SdkRefusal>;
/// The close of the Sandboxes on machine `name` in home `home`, reached as
/// `reach` says, its progress on `events` ([`Related::close_on`]).
type Close = fn(
    home: &Path,
    name: &str,
    reach: Reach,
    events: &mut Events<'_>,
) -> Result<Closed, SdkRefusal>;

/// How a close of the Sandboxes on a machine reaches them (one root, one
/// build, 2026-12-09: Sandboxes are ephemeral, and a machine start that
/// replaces its worker, or a machine stop, closes them).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reach {
    /// The machine's worker answers and is this build's: each Sandbox is
    /// closed through it, forced, once; one it closed (or no longer holds)
    /// loses its home record, one it did not keeps it and is a sentence of
    /// `left`.
    Worker,
    /// The machine's worker is confirmed gone (its provider stopped it):
    /// what ran there ended with it, so each Sandbox's home record goes,
    /// with its retired tombstone, and nothing is sent. The worker's own
    /// records go at its next start (`worker_start`'s sweep).
    Ended,
    /// The machine's calls run in this process (the host machine): each
    /// Sandbox's runtime is stopped here, forced, then its record goes.
    Native,
    /// The machine's worker answers and is this build's, and a
    /// `machine.start` left it as it is (`unchanged`): only the Sandboxes
    /// it no longer holds (it answers `NoSuchSandbox` to a read of one,
    /// as after a VM or Engine restart that restarted the worker, whose
    /// start closed them on its side) lose their home records, as for
    /// [`Reach::Ended`]; every other Sandbox is left as it is, unnamed.
    Lost,
}

/// What a close of the Sandboxes on a machine did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Closed {
    /// The Sandboxes closed, whose home records went, in name order.
    pub closed: Vec<String>,
    /// Each sentence about what may be left: a Sandbox not closed and why,
    /// a tombstone not written, a mount intent not ended.
    pub left: Vec<String>,
}

impl Closed {
    /// Adds what a second close did (a `machine stop` closes through its
    /// worker, then by the records once it stopped): its Sandboxes, in name
    /// order, and each sentence of `left` not already said, so a leftover
    /// both closes skip is named once.
    pub fn absorb(&mut self, more: Closed) {
        self.closed.extend(more.closed);
        self.closed.sort();
        self.closed.dedup();
        for sentence in more.left {
            if !self.left.contains(&sentence) {
                self.left.push(sentence);
            }
        }
    }
}

/// What a machine call reads from and does to the Stores and Sandboxes on
/// the machine, implemented by the crate that owns them (the Sandbox
/// crate's `users::MACHINE`).
pub trait MachineUsers {
    /// The reads and `InUse` checks.
    fn related(&self) -> Related;
    /// `machine.start`: settles, in each Store on machine `machine`, the
    /// mount intents an earlier worker incarnation left, with incarnation
    /// `incarnation`.
    fn reconcile(&self, home: &Path, machine: &str, incarnation: &str) -> Result<(), SdkRefusal>;
    /// `machine.remove`: forgets removed machine `name` where the records of
    /// its users name it (its PostgreSQL Store attachments and its image
    /// copy locks).
    fn forget(&self, home: &Path, name: &str) -> Result<(), SdkRefusal>;
    /// `machine.stop` of the host machine: what still holds it (Sandboxes
    /// not stopped, and Stores another process or a call here holds), each
    /// named; this process's idle Store copies are closed first.
    fn host_holders(&self, home: &Path, name: &str) -> Result<Vec<String>, SdkRefusal>;
    /// `machine.stop --force`: a forced stop of machine `name`, its machine
    /// lock held, reporting on `phases`; the Sandboxes on it are closed
    /// without asking its worker ([`Reach::Ended`], [`Reach::Native`]).
    #[cfg(feature = "machine")]
    fn force_stop(&self, home: &Path, name: &str, phases: crate::Phases<'_, '_>) -> Outcome;
}

/// The reads and `InUse` checks over a machine's Stores and Sandboxes.
#[derive(Clone, Copy)]
pub struct Related {
    /// The Stores whose record names the machine.
    pub stores_on: Names,
    /// The Sandboxes whose record names the machine.
    pub sandboxes_on: Names,
    /// The old Firecracker machine records naming the machine as their
    /// host; read only for a record with no `vm_name`, whose fix removes
    /// them first.
    pub hosted_on: Names,
    /// `machine.remove`: refused while the machine
    /// holds Stores or Sandboxes.
    pub can_remove: Check,
    /// `machine.start` that replaces the machine's worker, and
    /// `machine.stop`: closes every Sandbox on it, never refused because
    /// Sandboxes or Workspaces are there ([`Reach`], [`Closed`]).
    pub close_on: Close,
    /// `machine.update`: refused while a running Sandbox uses its settings.
    pub can_change: Check,
}

impl Related {
    /// `refusal` of a call that needs machine `name`'s VM, with the fix
    /// every view of its state shows when its record has no `vm_name`
    /// (UI2-8) or its VM is gone (area 10): the bare `machine remove` it carries is refused `InUse`
    /// while things are recorded on the machine, so the chain that removes
    /// them first replaces it. The holders are read only here, on the
    /// refusal path; any other refusal, or one whose reads fail, is kept.
    pub fn nameless_fix(&self, home: &Path, name: &str, refusal: SdkRefusal) -> SdkRefusal {
        use crate::record::machine::{no_vm_name_fix, Holders, MachineRecord};
        let bare = no_vm_name_fix(name, Holders::default());
        if refusal.detail.get_text("fix") != Some(bare.as_str()) {
            return refusal;
        }
        let read = || -> Result<_, SdkRefusal> {
            let gone = MachineRecord::read(home, name)?.is_some_and(|r| r.gone());
            let names = [self.sandboxes_on, self.stores_on, self.hosted_on];
            let found: Vec<Vec<String>> = match gone {
                true => names
                    .iter()
                    .map(|on| on(home, name))
                    .collect::<Result<_, _>>()?,
                false => Vec::new(),
            };
            Ok(found)
        };
        match read().as_deref() {
            Ok([sandboxes, stores, hosted]) => {
                let held = Holders {
                    sandboxes,
                    stores,
                    hosted,
                };
                layerfs_home::reply::outcome::with_fix(refusal, no_vm_name_fix(name, held))
            }
            _ => refusal,
        }
    }
}
