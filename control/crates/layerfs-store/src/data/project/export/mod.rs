//! `project.export`: exports a project's committed Branch snapshot from its
//! Store to a local folder on the caller's host, with live progress (`prepare`,
//! `export`, `finalize`) across `native` SQLite, PostgreSQL and worker-backed
//! SQLite Stores (layerfs-project#53). The snapshot is read on several
//! Store sessions at once, in batches (layerfs-project#405).
mod destination;
mod pipeline;
mod read;
mod records;
pub(crate) mod run;
mod walk;
mod writer;

pub(crate) use destination::sweep_dead_staging;
pub use run::{in_worker, run, ProjectExport};
