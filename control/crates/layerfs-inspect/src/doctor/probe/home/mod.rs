//! The home probe (layerfs-project#227 §2.3; from `home/doctor.rs`):
//! `home.layout` (the folder is a home this build reads, and its id matches
//! its records), `home.record` (every record reads and names what exists)
//! and `home.disk` (under 2 GiB free at the home is a warning, D10), in that
//! order; the first finding is the verdict. It observes only: nothing is
//! opened, locked or written, and no worker or daemon is asked.
//!
//! What moved out: the host daemon and the Linux bundle are the machine
//! probe's (`machine.daemon` on the host machine, `machine.bundle` on a
//! worker machine), and so is a machine's recorded daemon file; the record
//! fingerprint is dropped (§2.3: a record rewritten during the read can show
//! as `home.record` once, and a rerun clears it). `home.build` (this
//! program runs) and `home.prerequisites` (a host tool a Sandbox needs)
//! have no check code and are not made.
pub mod disk;
pub mod host_identity;
pub mod layout;
pub mod records;
mod run;
pub mod scan;

pub use run::probe;
