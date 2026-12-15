// The third-writer pause sweeps' share B of a raced Commit (module
// `paused_commit_sweeps_third_b` of tests/commit_abort/), a binary of its own
// so each stays well under the 120 s test ceiling (see
// tests/commit_abort/main.rs).
#[allow(dead_code)]
#[path = "../support/verify/adversary.rs"]
mod adversary;
#[allow(dead_code)]
#[path = "../support/fault/proxy.rs"]
mod fault_proxy;
#[path = "../commit_abort/paused_commit_sweeps_third_b.rs"]
mod paused_commit_sweeps_third_b;
#[allow(dead_code)]
#[path = "../support/verify/core.rs"]
mod verify768;
