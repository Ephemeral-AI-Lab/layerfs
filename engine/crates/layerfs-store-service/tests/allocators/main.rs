// The cold flight's quarters 0 and 1. The other modules here are binaries
// of their own, so each stays well under the 120 s test ceiling (a process
// runs at most `verify768::SWEEPS` sweeps at once): `allocators_cold_cd`
// (`cold_c`, `cold_d`), `allocators_warm` (`unknown`, `warm_b`),
// `allocators_raced` (`raced_a`), `allocators_raced_b` and
// `allocators_raced_c`.
#[allow(dead_code)]
#[path = "../support/verify/adversary.rs"]
mod adversary;
mod cold_a;
mod cold_b;
#[allow(dead_code)]
#[path = "../support/fault/proxy.rs"]
mod fault_proxy;
#[allow(dead_code)]
#[path = "../support/verify/core.rs"]
mod verify768;
