//! Cloudflare R2: path-style over HTTPS, SigV4 region `auto`. Objects up to 4.995 TiB; one PUT up to
//! 4.995 GiB; multipart parts of 5 MiB–5 GiB, equal-sized but the last, at
//! most 10,000.
#[cfg(feature = "s3")]
use super::super::s3::S3Config;
use crate::backup::bucket::auth::Credentials;
use crate::backup::bucket::error::RemoteError;
use crate::backup::bucket::limits::Limits;
#[cfg(feature = "s3")]
use std::time::Duration;

const MIB: u64 = 1024 * 1024;
const GIB: u64 = 1024 * MIB;

/// What R2 allows. A file above 4.995 TiB goes up as pieces of that size.
pub fn limits() -> Limits {
    let max_file = 5 * 1024 * GIB - 5 * GIB;
    Limits {
        max_file,
        max_request: 5 * GIB - 5 * MIB,
        piece_size: max_file,
    }
}

/// One R2 remote. Debug output redacts credentials.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct R2Settings {
    /// The Cloudflare account id: 32 lowercase hex digits.
    pub account: String,
    /// `eu` or `fedramp` for a bucket in that jurisdiction; empty otherwise.
    pub jurisdiction: String,
    pub bucket: String,
    /// Namespace within the bucket; may be empty.
    pub prefix: String,
    pub credentials: Credentials,
    pub part_size: u64,
}

impl R2Settings {
    /// Refuses an account id or jurisdiction R2 does not have.
    pub fn validate(&self) -> Result<(), RemoteError> {
        let account = self.account.as_bytes();
        if account.len() != 32
            || !account
                .iter()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
        {
            return Err(RemoteError::Invalid(
                "R2 account id: 32 lowercase hex digits".to_owned(),
            ));
        }
        if !matches!(self.jurisdiction.as_str(), "" | "eu" | "fedramp") {
            return Err(RemoteError::Invalid(format!(
                "R2 jurisdiction {:?}: eu, fedramp or none",
                self.jurisdiction
            )));
        }
        Ok(())
    }

    /// The account's S3 endpoint, in its jurisdiction.
    pub fn endpoint(&self) -> String {
        match self.jurisdiction.as_str() {
            "" => format!("https://{}.r2.cloudflarestorage.com", self.account),
            j => format!("https://{}.{j}.r2.cloudflarestorage.com", self.account),
        }
    }

    /// The static S3 inputs for this account.
    #[cfg(feature = "s3")]
    pub fn config(&self) -> Result<S3Config, RemoteError> {
        self.validate()?;
        Ok(S3Config {
            endpoint: self.endpoint(),
            bucket: self.bucket.clone(),
            prefix: self.prefix.clone(),
            region: "auto".to_owned(),
            credentials: self.credentials.clone(),
            connect_timeout: Duration::from_secs(10),
            io_timeout: Duration::from_secs(60),
            part_size: self.part_size,
            limits: limits(),
        })
    }
}

/// A driver for `settings`, resolving its credentials. Sends nothing.
#[cfg(feature = "s3")]
pub fn connect(
    settings: &R2Settings,
) -> Result<crate::backup::opendal::OpenDalDriver, RemoteError> {
    let config = settings.config()?;
    let builder = layerfs_persistence::object_store::CloudflareR2Config {
        account_id: &settings.account,
        jurisdiction: &settings.jurisdiction,
        endpoint: None,
        bucket: &config.bucket,
        prefix: &config.prefix,
        access_key: &config.credentials.access_key,
        secret_key: &config.credentials.secret_key,
    }
    .builder()
    .map_err(|_| RemoteError::Invalid("R2 configuration".into()))?;
    config.connect_with(builder)
}
