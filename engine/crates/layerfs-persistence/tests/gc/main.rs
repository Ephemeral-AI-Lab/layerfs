mod admission;
mod backfill;
mod fence;
mod intent_done;
mod lock_scopes;
mod metrics;
mod place_view;
mod place_writers;
mod semantic_admission;
#[path = "../support/mod.rs"]
mod support;
mod visibility_guard;

pub(crate) static FORK_GATE: std::sync::RwLock<()> = std::sync::RwLock::new(());
