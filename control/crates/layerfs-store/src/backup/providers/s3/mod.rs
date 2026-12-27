//! The MinIO provider over the S3 API.
pub(crate) mod settings;
pub(crate) mod url;

#[cfg(feature = "s3")]
pub use settings::connect;
pub use settings::{limits, MinioSettings, DEFAULT_PART_SIZE, MAX_PART, MAX_PARTS, MIN_PART};
#[cfg(feature = "s3")]
mod config;
#[cfg(feature = "s3")]
pub use config::S3Config;
