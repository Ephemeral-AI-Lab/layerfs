//! Kind to probe (layerfs-project#227 §2.3): one probe or one small read
//! per node, within its budget, never a data scan (D1). Probes are thin:
//! the facts come from the entity crates and a probe maps them to one
//! [`Verdict`]. When a node has several findings, the probe answers the
//! first in its kind's [`CHECKS`] order.
//!
//! [`CHECKS`] is the one source of the check codes: the doctor docs, the JS
//! SDK skill and `calls.json` are tested against it.
pub mod bucket;
mod checks;
pub mod daemon;
pub mod home;
pub mod machine;
pub mod project;
pub mod remote;
mod request;
pub mod sandbox;
pub mod store;
pub mod store_reach;
pub mod worker;
pub mod workspace;

pub use checks::{check_of, Check, CHECKS};
pub use request::{budget, of, probe, Options, Probe, ProbeFn};
