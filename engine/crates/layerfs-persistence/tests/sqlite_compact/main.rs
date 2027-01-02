mod artifacts;
mod capacity;
mod compact;
#[path = "../support/compact_tables.rs"]
mod compact_tables;
mod crash;
mod done;
mod fixtures;
mod lifetime_handoff;
mod matrix;
mod repack;
#[path = "../support/mod.rs"]
mod support;
mod units;
mod values;

pub(crate) static FORK_GATE: std::sync::RwLock<()> = std::sync::RwLock::new(());
