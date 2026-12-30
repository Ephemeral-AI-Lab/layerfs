// All installation fixtures import a Unix host tree.
#![cfg(unix)]
#[allow(dead_code)]
#[path = "../support/complete/bytes.rs"]
mod bytes;
mod complete_installed_roots;
#[allow(dead_code)]
#[path = "../support/complete/fixture.rs"]
mod fixture;
mod host_handoff;
mod host_install;
#[allow(dead_code)]
#[path = "../support/installed_store.rs"]
mod installed;
mod installed_store;
#[allow(dead_code)]
#[path = "../support/install/host.rs"]
mod support;
mod survival;
