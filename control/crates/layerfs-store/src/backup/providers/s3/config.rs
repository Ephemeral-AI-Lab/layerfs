//! Explicit path-style S3 settings shared by MinIO, R2 and AWS.
use super::{MAX_PART, MIN_PART};
use crate::backup::bucket::{Credentials, Limits, RemoteError};
use crate::backup::opendal::OpenDalDriver;
use std::time::Duration;

#[derive(Clone, Debug)]
pub struct S3Config {
    pub endpoint: String,
    pub bucket: String,
    pub prefix: String,
    pub region: String,
    pub credentials: Credentials,
    pub connect_timeout: Duration,
    pub io_timeout: Duration,
    pub part_size: u64,
    pub limits: Limits,
}

impl S3Config {
    pub fn connect(&self) -> Result<OpenDalDriver, RemoteError> {
        super::super::cloud::validate_bucket(&self.bucket, "s3")?;
        super::super::cloud::validate_region(&self.region)?;
        super::super::cloud::validate_endpoint(&self.endpoint)?;
        self.credentials.checked()?;
        if !(MIN_PART..=MAX_PART.min(self.limits.max_request)).contains(&self.part_size) {
            return Err(RemoteError::Invalid(
                "S3 part size outside provider limits".into(),
            ));
        }
        let builder = opendal_service_s3::S3::default()
            .root(&self.prefix)
            .bucket(&self.bucket)
            .region(&self.region)
            .endpoint(&self.endpoint)
            .disable_config_load()
            .disable_ec2_metadata()
            .credential_provider(
                opendal_service_s3::reqsign_aws_v4::StaticCredentialProvider::new(
                    &self.credentials.access_key,
                    &self.credentials.secret_key,
                ),
            );
        OpenDalDriver::new(
            builder,
            &self.prefix,
            self.limits,
            self.part_size,
            self.connect_timeout,
            self.io_timeout,
        )
    }
}
