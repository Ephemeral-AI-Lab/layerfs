// The raced flight's ninths 0 to 2 of the #768 allocator sweeps (module
// `raced_a` of tests/allocators/), a binary of its own so each stays well under
// the 120 s test ceiling (see tests/allocators/main.rs).
#[allow(dead_code)]
#[path = "../support/verify/adversary.rs"]
mod adversary;
#[allow(dead_code)]
#[path = "../support/fault/proxy.rs"]
mod fault_proxy;
#[path = "../allocators/raced_a.rs"]
mod raced_a;
#[allow(dead_code)]
#[path = "../support/verify/core.rs"]
mod verify768;
