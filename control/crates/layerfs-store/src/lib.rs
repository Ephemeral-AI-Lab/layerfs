//! Stores in the 2.0 home (#533; cut from `layerfs-control` by
//! layerfs-project#105). `admin/` is the Store itself: its records, the
//! route each Store call takes, chosen from records, the Stores this process
//! holds open with their leases, maintenance, status and the host worker's
//! Store side. `backend/` is where a Store lives: `sqlite/` and
//! `postgresql/` never import each other; the kind-neutral `admin/` chooses
//! by `StoreKind`. `data/` is what a Store holds: its projects and the
//! `branch`, `commit` and `file` families. Backups to buckets (`backup/`)
//! are Store records too. What uses a Store from outside (a Sandbox of one
//! of its projects) comes from the caller ([`Related`]).
//!
//! Windows exposes the shared Store records, lock and intent vocabulary,
//! PostgreSQL address checks and login resolution. The native Windows
//! SQLite path supports a new private Store, empty project and Branch fork.
//! Unix hosts additionally own worker leases, directory sweeping, backups
//! and the full import and Store surface.
#![forbid(unsafe_code)]
#![deny(missing_docs)]

/// A Store operation with a typed value or a public refusal.
pub(crate) type Result<T> = std::result::Result<T, layerfs_protocol::sdk::SdkRefusal>;

pub mod admin;
pub mod backend;
#[cfg(unix)]
#[doc(hidden)]
pub mod backup;
#[cfg(unix)]
pub mod data;
#[cfg(windows)]
#[doc(hidden)]
pub mod data {
    #[path = "commit_get.rs"]
    pub mod commit;
}
#[cfg(unix)]
pub(crate) mod users;
pub mod words;

#[cfg(unix)]
/// The Store connection reaper (not lifecycle, #535 D11), for its test.
#[doc(hidden)]
pub use admin::open::close::close_idle;
pub use admin::record::store::stores;
#[cfg(unix)]
pub use users::{Related, StoreUsers, LEASES};

// below re-exports an old path; wave 3 rewrites its callers and deletes it.
#[cfg(unix)]
#[doc(hidden)]
pub use crate::admin::host_worker::stream as host_stream;
#[cfg(unix)]
#[doc(hidden)]
pub use crate::admin::maintenance::upgrade;

pub use admin::formats::FORMATS;
