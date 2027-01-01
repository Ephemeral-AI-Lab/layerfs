mod background_checkpoint;
mod concurrent_first_installs;
mod concurrent_pooled_saves;
mod counters_during_lane;
mod idle_checkpoint;
mod interleaved_saves;
mod lifetime_locks;
mod reads_beside_writes;
#[path = "../support/mod.rs"]
mod support;
mod thread_work;
mod writer_admission;

pub(crate) static FORK_GATE: std::sync::RwLock<()> = std::sync::RwLock::new(());
