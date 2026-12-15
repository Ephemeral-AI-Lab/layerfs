// The slot release's #768 fault sweeps in reverse order and the held release
// (module `release_faults` of tests/commit_abort/), a binary of their own so
// each stays well under the 120 s test ceiling (see tests/commit_abort/main.rs).
#[allow(dead_code)]
#[path = "../support/verify/adversary.rs"]
mod adversary;
#[allow(dead_code)]
#[path = "../support/fault/proxy.rs"]
mod fault_proxy;
#[path = "../commit_abort/release_faults.rs"]
mod release_faults;
#[allow(dead_code)]
#[path = "../support/verify/core.rs"]
mod verify768;
#[allow(dead_code)]
#[path = "../support/fault/wire_tap.rs"]
mod verify768_tap;
