// The warm flight's halves of the #768 allocator sweeps (modules `unknown` and
// `warm_b` of tests/allocators/), a binary of its own so each stays well under
// the 120 s test ceiling (see tests/allocators/main.rs).
#[allow(dead_code)]
#[path = "../support/verify/adversary.rs"]
mod adversary;
#[allow(dead_code)]
#[path = "../support/fault/proxy.rs"]
mod fault_proxy;
#[path = "../allocators/unknown.rs"]
mod unknown;
#[allow(dead_code)]
#[path = "../support/verify/core.rs"]
mod verify768;
#[path = "../allocators/warm_b.rs"]
mod warm_b;
