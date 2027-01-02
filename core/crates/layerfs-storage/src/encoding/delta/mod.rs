//! Payload DELTA: record framing, candidate acquisition, selection and chains.
//!
//! Entry module: declarations and re-exports only.

pub mod candidates;
mod chain_root;
pub mod chunk_index;
pub mod edge;
pub(crate) mod full;
pub mod losing;
pub mod program_page;
pub mod read;
pub mod record;
pub mod select;
pub(crate) mod trial;
