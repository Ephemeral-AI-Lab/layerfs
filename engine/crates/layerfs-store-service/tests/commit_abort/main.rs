// Its sweeps that hold `verify768::sweep_slot` for long are binaries of
// their own, so each stays well under the 120 s test ceiling (a process runs
// at most `verify768::SWEEPS` sweeps at once): `commit_abort_release`
// (module `release_faults`), `commit_abort_release_in_order`
// (`release_faults_in_order`), `commit_abort_paused_third_a` and
// `commit_abort_paused_third_b` (`paused_commit_sweeps_third_a` and `_b`).
#[allow(dead_code)]
#[path = "../support/verify/adversary.rs"]
mod adversary;
mod fallback_custody;
#[allow(dead_code)]
#[path = "../support/fault/proxy.rs"]
mod fault_proxy;
mod fused_injected_aborts;
mod proxy_accept;
mod sqlite_fused_aborts;
mod tap_accept;
#[allow(dead_code)]
#[path = "../support/verify/core.rs"]
mod verify768;
#[allow(dead_code)]
#[path = "../support/fault/wire_tap.rs"]
mod verify768_tap;
