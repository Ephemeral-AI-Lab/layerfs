//! MinIO: one path-style S3 bucket over HTTP or HTTPS. Objects up to 50 TiB; one PUT up to 5 TiB;
//! multipart parts of 5 MiB–5 GiB, at most 10,000, so one upload carries at
//! most 48.83 TiB.
#[cfg(feature = "s3")]
use super::S3Config;
use crate::backup::bucket::auth::Credentials;
#[cfg(feature = "s3")]
use crate::backup::bucket::error::RemoteError;
use crate::backup::bucket::limits::Limits;
#[cfg(feature = "s3")]
use std::time::Duration;

pub const MIN_PART: u64 = 5 << 20;
pub const MAX_PART: u64 = 5 << 30;
pub const MAX_PARTS: u64 = 10_000;
const TIB: u64 = 1024 * 1024 * 1024 * 1024;
/// Multipart part size unless settings choose another.
pub const DEFAULT_PART_SIZE: u64 = 64 * 1024 * 1024;

/// What MinIO allows. A file above what one multipart upload carries
/// (10,000 parts of 5 GiB, below MinIO's 50 TiB object limit) goes up as
/// 5 TiB pieces.
pub fn limits() -> Limits {
    Limits {
        max_file: (50 * TIB).min(MAX_PARTS * MAX_PART),
        max_request: 5 * TIB,
        piece_size: 5 * TIB,
    }
}

/// One MinIO remote and its key (`Debug` redacts it).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MinioSettings {
    /// `http://host:port`.
    pub endpoint: String,
    pub bucket: String,
    /// Namespace within the bucket; may be empty.
    pub prefix: String,
    pub region: String,
    pub credentials: Credentials,
    pub part_size: u64,
}

/// A driver for `settings`, resolving its credentials. Sends nothing.
#[cfg(feature = "s3")]
pub fn connect(
    settings: &MinioSettings,
) -> Result<crate::backup::opendal::OpenDalDriver, RemoteError> {
    settings.config().connect()
}

#[cfg(feature = "s3")]
impl MinioSettings {
    pub fn config(&self) -> S3Config {
        S3Config {
            endpoint: self.endpoint.clone(),
            bucket: self.bucket.clone(),
            prefix: self.prefix.clone(),
            region: self.region.clone(),
            credentials: self.credentials.clone(),
            connect_timeout: Duration::from_secs(5),
            io_timeout: Duration::from_secs(60),
            part_size: self.part_size,
            limits: limits(),
        }
    }
}
