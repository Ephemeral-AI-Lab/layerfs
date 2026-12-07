//! The Store probe (layerfs-project#227 §2.3, 5 s): its record, then the
//! Store where it lives, reached with one connection and checked to its
//! id and format, reading no data: a sqlite Store through its machine (in
//! this process for one this computer runs, else the worker op
//! `store.diagnose` with `cut: schema`, [`worker`]), a PostgreSQL Store
//! from this computer. Then its live mount holders ([`mount_holders`],
//! Ephemeral-AI-Lab/layerfs#748) and, for a sqlite Store linked to buckets,
//! whether a backup is behind (`store.backup`). Last, from the record and
//! cheap reads of this computer's files, a dead owner's `op` or a leftover
//! of an ended operation (`store.leftovers`, [`leftovers`]); the doctor
//! settles and deletes nothing (stopfix J3).
//!
//! One verdict per node: the checks run in [`CHECKS`](super::CHECKS) order
//! and an error, warning or `not_checked` ends the probe; a notice does
//! not, and a later error or warning outranks it ([`Findings`]). Only the
//! mount holders' finding has a proven remedy; every other finding answers
//! `no_fix_reason` (D6). An orphan holder is an error on the Store but
//! blocks nothing below it: projects depend on the Store's connection.
pub mod leftovers;
pub mod mount_holders;
mod postgresql;
mod run;
pub mod schema;
mod sqlite;
pub mod worker;

pub(crate) use run::Findings;
pub use run::{probe, BACKUP, CONNECTION, FORMAT, IDENTITY, LEFTOVERS, MOUNT_HOLDERS};
