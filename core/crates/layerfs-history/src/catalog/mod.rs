//! The history catalog: its provider contract, path grammar and bounded queries.
//!
//! Entry module: declarations and re-exports only.

mod batch;
pub mod contract;
pub mod path;
pub mod query;

pub use batch::{first_parent_window_serial, first_parent_within_serial, read_context_serial};
pub use contract::{
    ChainRow, ContextTarget, HistoryCatalog, HistoryCatalogConfig, MountMarkers, NamedSnapshot,
    NodeRecord, NodeRemovals, PublishLane, ReadContext,
};
