//! Host-side OpenDAL operators for immutable objects and streaming backups.
mod client;
mod cloudflare;
mod immutable;

pub use client::{listing, operator, s3, transport, valid_range};
pub use cloudflare::{CloudflareObjectStore, CloudflareR2Config};
pub(crate) use immutable::ImmutableStore;
pub use immutable::ObjectStoreError;
