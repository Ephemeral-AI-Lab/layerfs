//! The ten call families, one folder each and one file per call (rules 8,
//! 10); each family's `mod.rs` lists its calls.

#[macro_use]
mod catalog;

mod backup;
mod branch;
mod commit;
mod file;
pub(crate) mod home;
mod machine;
mod project;
mod sandbox;
mod store;
mod workspace;

use crate::dispatch::{Families, Family};

pub(crate) use crate::dispatch::table::{Cancellation, Route};

catalog!(home, project, branch, commit, file, sandbox, workspace, machine, store, backup);
