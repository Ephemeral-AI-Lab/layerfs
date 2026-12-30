// These proofs use the Unix backup provider, restore guards and host locks.
#![cfg(unix)]
mod copies;
#[path = "../../src/backup/copy/guard.rs"]
mod guard;
mod guard_tests;
mod load_stop;
mod progress;
mod restore_install;
mod restored_records;
#[path = "../../../layerfs-machine/tests/support/thread_limit.rs"]
mod thread_limit;
