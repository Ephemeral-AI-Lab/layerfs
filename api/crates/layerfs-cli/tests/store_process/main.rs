// These Store process tests import nonempty host trees or send Unix signals.
#![cfg(unix)]
mod backup_kill;
mod closed;
#[path = "../support/mod.rs"]
mod common;
mod compact_kill;
mod concurrent_reads;
#[path = "../support/invariants.rs"]
mod invariants;
mod move_kill;
mod project_export_stages;
mod project_init_export_kill;
#[path = "../../../layerfs-api/tests/support/root.rs"]
mod root;
mod upgrade_signals;
