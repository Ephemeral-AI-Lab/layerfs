// The cold flight's quarters 2 and 3 of the #768 allocator sweeps (modules
// `cold_c` and `cold_d` of tests/allocators/), a binary of its own so each
// stays well under the 120 s test ceiling (see tests/allocators/main.rs).
#[allow(dead_code)]
#[path = "../support/verify/adversary.rs"]
mod adversary;
#[path = "../allocators/cold_c.rs"]
mod cold_c;
#[path = "../allocators/cold_d.rs"]
mod cold_d;
#[allow(dead_code)]
#[path = "../support/fault/proxy.rs"]
mod fault_proxy;
#[allow(dead_code)]
#[path = "../support/verify/core.rs"]
mod verify768;
