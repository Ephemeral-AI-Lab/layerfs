//! The Cloudflare R2 provider over the S3 API.
pub(crate) mod settings;
pub(crate) mod url;

#[cfg(feature = "s3")]
pub use settings::connect;
pub use settings::{limits, R2Settings};
