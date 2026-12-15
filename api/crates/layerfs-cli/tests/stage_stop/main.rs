//! A stop at every stage boundary (stopfix E1, rule S1): each case starts a
//! real `layerfs` call parked at one named boundary of `layerfs-store`'s
//! `admin/stage.rs` (`store.upgrade`'s: `layerfs-persistence`'s
//! `backend/fault.rs` `stage`, the same gate), then `SIGKILL`s it there or sends `SIGINT`, and asserts
//! #225 §9.3: I1 the Store is usable, I2 it is exactly the before or the
//! after state, as the answer's `committed` and the records say, I3 `last_op` names the phase,
//! I4 the call runs again, I5 the next maintenance call leaves nothing, and
//! for `SIGINT` I7 the answer is `Stopped { phase, committed, where }`.
//!
//! The boundaries exist only with the `store-fault` feature, so this
//! binary is empty without it:
//! `cargo test -p layerfs-cli --features store-fault --test stage_stop`.
//! Linux only, as the other kill tests: they read `SIGKILL` through
//! `ExitStatusExt::signal` and run a `layerfs worker` on loopback.
#![cfg(feature = "store-fault")]
#![cfg(target_os = "linux")]
mod answer_stages;
mod backup_stages;
#[path = "../support/mod.rs"]
mod common;
mod fixture;
mod gate;
mod init_stages;
#[path = "../support/invariants.rs"]
mod invariants;
mod move_stages;
mod remove_stages;
#[path = "../../../layerfs-api/tests/support/root.rs"]
mod root;
mod upgrade_stages;
