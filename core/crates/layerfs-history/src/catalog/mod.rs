//! The history catalog: its provider contract, path grammar and bounded queries.
//!
//! Entry module: declarations and re-exports only.

mod batch;
pub mod contract;
pub mod listing;
pub mod path;
pub mod query;

pub use batch::{first_parent_window_serial, write_bindings, RecordedBindings};
pub use contract::{
    read_context_serial, ChainRow, ContextTarget, HistoryCatalog, HistoryCatalogConfig,
    MountMarkers, NamedSnapshot, NodeRecord, NodeRemovals, PublishLane, ReadContext,
};
