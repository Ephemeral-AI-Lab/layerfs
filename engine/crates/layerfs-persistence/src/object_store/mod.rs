//! Host-side OpenDAL operators for immutable objects.
mod client;
mod immutable;

pub use client::{listing, operator, s3, transport, valid_range};
pub(crate) use immutable::ImmutableStore;
pub use immutable::ObjectStoreError;
