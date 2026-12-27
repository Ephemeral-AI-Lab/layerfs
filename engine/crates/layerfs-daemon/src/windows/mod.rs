//! Windows kernel route. One process owns one mounted Workspace. Store
//! resolution stays in the caller. The only startup secret carrier is stdin.
mod automatic;
pub mod channel;
mod checkpoint;
mod entry;
pub mod local;
mod options;
pub mod recovery;
mod session;
mod store;

pub use checkpoint::{checkpoint_plan, Plan};
pub use entry::{greeting, main, PROBE, START};
pub use local::{Directory, Result};
pub use options::{Mount, MountOptions, Origin};
pub use session::validate_point;
pub use store::{identity, postgres, postgres_record, Store};
