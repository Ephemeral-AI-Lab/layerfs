//! Single-attempt wire contracts and a cold catalog bootstrap.
mod minio;
#[path = "../support/mod.rs"]
mod support;
mod wire;

use layerfs_persistence::object_store::{
    CloudflareObjectStore, CloudflareR2Config, ObjectStoreError,
};
use layerfs_storage::{
    location::PackDomain,
    port::{PackRange, PublishedPack},
};
use std::time::{Duration, Instant};

fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(10)
}
