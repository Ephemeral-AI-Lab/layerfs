//! PostgreSQL test support: the test server's connection and schemas, a
//! fault-injecting proxy, old-format fixtures, a wire tap and the accept-loop
//! checks of the test proxies. The fault proxy and the wire tap are the
//! store-service crate's; its `commit_abort` tests them. The doctor's oracle
//! (`doctor.rs` with `conninfo`, `namespace`, `oracle_proxy`) and the
//! delta-chain fixtures (`chains.rs`) are loaded by the tests that use them.
mod connection;
#[allow(unused_imports)] // binaries that use no PostgreSQL support
pub use connection::*;
pub mod accept;
pub mod amcheck;
#[path = "../../../../layerfs-store-service/tests/support/fault/proxy.rs"]
pub mod fault_proxy;
pub mod fixture;
#[path = "../../../../layerfs-store-service/tests/support/fault/wire_tap.rs"]
pub mod wire_tap;
