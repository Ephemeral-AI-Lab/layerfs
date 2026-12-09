//! What a machine holds that its own records do not say: its Stores and
//! Sandboxes, read from their records by the crates above this one, which
//! pass these reads in (layerfs-project#104), and the steps a machine call
//! takes on them ([`MachineUsers`]). A machine call runs each at the point
//! it ran before, under the same locks.
#[cfg(feature = "machine")]
use layerfs_home::reply::outcome::Outcome;
use layerfs_protocol::sdk::SdkRefusal;
use std::path::Path;

/// A read of the names on machine `name` in home `home`.
type Names = fn(home: &Path, name: &str) -> Result<Vec<String>, SdkRefusal>;
/// An `InUse` check on machine `name` in home `home`.
type Check = fn(home: &Path, name: &str) -> Result<(), SdkRefusal>;

/// A shell script run once, as root, in a running machine's guest, never
/// through its worker: what it does (for a refusal's message), its body
/// and positional arguments; its stdout, or a refusal when it fails or
/// ends with a nonzero status.
#[cfg(feature = "machine")]
pub type GuestScript<'a> = &'a dyn Fn(&str, &str, &[&str]) -> Result<String, SdkRefusal>;

/// What became of one Sandbox a `machine.start` carried to its machine's
/// new worker ([`MachineUsers::revive`]).
#[cfg(feature = "machine")]
#[derive(Debug)]
pub enum Revived {
    /// It runs there again; each sentence says what its start again left
    /// undone (a daemon not reclaimed, and why).
    Running(Vec<String>),
    /// This home no longer records it on the machine: its record was put
    /// back in the worker's folder, which the worker's next start sweeps as
    /// any ended Sandbox's. The sentence says so.
    Released(String),
    /// It did not start again: why.
    Refused(SdkRefusal),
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
    /// `machine.stop --force`: a forced stop of machine `name` and its
    /// Sandboxes, its machine lock held, reporting on `phases`.
    #[cfg(feature = "machine")]
    fn force_stop(&self, home: &Path, name: &str, phases: crate::Phases<'_, '_>) -> Outcome;
    /// Settles `machine_stop_unknown` Sandboxes on `machine` (and hosted child
    /// machines) once a machine write observes the machine stopped or missing.
    #[cfg(feature = "machine")]
    fn settle_stop_unknown(&self, _home: &Path, _machine: &str) -> Result<(), SdkRefusal> {
        Ok(())
    }
    /// `machine.start` over a worker of another build, before it stops
    /// anything: the Workspaces mounted in the Sandboxes on machine
    /// `machine` (`<sandbox>:<workspace>`), read from the worker's own
    /// records through `guest` (that worker is sent nothing).
    #[cfg(feature = "machine")]
    fn mounted(
        &self,
        home: &Path,
        machine: &str,
        guest: GuestScript<'_>,
    ) -> Result<Vec<String>, SdkRefusal>;
    /// `machine.start` over a worker of another build, once nothing is
    /// mounted and just before the old worker stops: moves aside, through
    /// `guest`, the record of each Sandbox this home records running on
    /// machine `machine`, so no worker's start (of any build) sweeps its
    /// folder or run folder; answers the Sandboxes carried. All or nothing:
    /// one that cannot be is `Failed`, every record put back.
    #[cfg(feature = "machine")]
    fn carry(
        &self,
        home: &Path,
        machine: &str,
        guest: GuestScript<'_>,
    ) -> Result<Vec<String>, SdkRefusal>;
    /// Puts back, through `guest`, the records [`Self::carry`] moved aside
    /// for the Sandboxes `names` on machine `machine`.
    #[cfg(feature = "machine")]
    fn release(
        &self,
        home: &Path,
        machine: &str,
        names: &[String],
        guest: GuestScript<'_>,
    ) -> Result<(), SdkRefusal>;
    /// `machine.start` once the machine's worker is this build's: starts
    /// each of the Sandboxes `carried` again on it, in its run folder, and
    /// records its new runtime; one this home no longer records there is
    /// released through `guest`. Each one's outcome, in order.
    #[cfg(feature = "machine")]
    fn revive(
        &self,
        home: &Path,
        machine: &str,
        carried: &[String],
        guest: GuestScript<'_>,
        events: &mut layerfs_home::reply::events::Events<'_>,
    ) -> Vec<(String, Revived)>;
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
    /// `machine.stop`: refused while Sandboxes run on it.
    pub can_stop: Check,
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
