//! Where a bucket keeps a Store: its provider ([`Provider`], from the
//! bucket's record, or from the URL `backup.connect` is given by its
//! scheme, [`record_of_url`]) and the remote file of each Store under its name
//! ([`store_object`]): Store `NAME` is the file `NAME/store.sqlite` in the
//! bucket's prefix (plus its pieces when split).
use crate::backup::bucket::record::BucketConnect;
use crate::backup::bucket::{Credentials, Driver, RemoteError};
use crate::backup::providers::r2::{self, R2Settings};
use crate::backup::providers::s3::{self, MinioSettings, DEFAULT_PART_SIZE};
use layerfs_home::reply::outcome::refused;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};

/// The file name of every Store on a remote, under the Store's name.
pub const STORE_FILE: &str = "store.sqlite";

/// The remote file of the Store named `store` (one segment of
/// `[A-Za-z0-9._-]`, not starting with a dot).
pub fn store_object(store: &str) -> Result<String, String> {
    let valid = !store.is_empty()
        && store.len() <= 128
        && !store.starts_with('.')
        && store
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
    if !valid {
        return Err(format!(
            "Store name {store:?}: use [A-Za-z0-9._-], at most 128, not starting with a dot"
        ));
    }
    Ok(format!("{store}/{STORE_FILE}"))
}

/// Where one remote keeps the Store.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Provider {
    Minio(MinioSettings),
    R2(R2Settings),
    S3(MinioSettings),
    Gcs {
        bucket: String,
        prefix: String,
        credentials: Credentials,
    },
    Azblob {
        account: String,
        container: String,
        prefix: String,
        credentials: Credentials,
    },
}

impl Provider {
    pub fn driver(&self) -> Result<Box<dyn Driver>, RemoteError> {
        #[cfg(feature = "s3")]
        {
            Ok(Box::new(self.open()?))
        }
        #[cfg(not(feature = "s3"))]
        {
            Err(RemoteError::Unsupported(
                "bucket access requires a host build".into(),
            ))
        }
    }

    #[cfg(feature = "s3")]
    pub(crate) fn open(&self) -> Result<crate::backup::opendal::OpenDalDriver, RemoteError> {
        use crate::backup::bucket::Limits;
        #[cfg(any(feature = "gcs", feature = "azblob"))]
        use crate::backup::providers::cloud;
        #[cfg(any(feature = "gcs", feature = "azblob"))]
        use std::time::Duration;
        match self {
            Self::Minio(settings) => s3::connect(settings),
            Self::R2(settings) => r2::connect(settings),
            Self::S3(settings) => {
                let mut config = settings.config();
                if config.endpoint.is_empty() {
                    config.endpoint = format!("https://s3.{}.amazonaws.com", config.region);
                }
                config.limits = Limits {
                    max_file: 5 << 40,
                    max_request: 5 << 30,
                    piece_size: 5 << 40,
                };
                config.connect()
            }
            #[cfg(feature = "gcs")]
            Self::Gcs {
                bucket,
                prefix,
                credentials,
            } => {
                cloud::validate_bucket(bucket, "gcs")?;
                let builder = opendal_service_gcs::Gcs::default()
                    .bucket(bucket)
                    .root(prefix)
                    .disable_config_load()
                    .disable_vm_metadata()
                    .token(credentials.checked()?.secret_key);
                crate::backup::opendal::OpenDalDriver::new(
                    builder,
                    prefix,
                    Limits {
                        max_file: 5 << 40,
                        max_request: 5 << 30,
                        piece_size: 5 << 40,
                    },
                    DEFAULT_PART_SIZE,
                    Duration::from_secs(10),
                    Duration::from_secs(60),
                )
            }
            #[cfg(not(feature = "gcs"))]
            Self::Gcs { .. } => Err(RemoteError::Unsupported("GCS feature disabled".into())),
            #[cfg(feature = "azblob")]
            Self::Azblob {
                account,
                container,
                prefix,
                credentials,
            } => {
                use opendal_service_azblob::reqsign_azure_storage::StaticCredentialProvider;
                cloud::validate_account(account)?;
                cloud::validate_bucket(container, "azblob")?;
                let key = credentials.checked()?;
                if key.access_key != *account {
                    return Err(RemoteError::Invalid(
                        "Azure access key ID must be the account name".into(),
                    ));
                }
                let builder = opendal_service_azblob::Azblob::default()
                    .endpoint(&format!("https://{account}.blob.core.windows.net"))
                    .container(container)
                    .root(prefix)
                    .account_name(account)
                    .credential_provider(StaticCredentialProvider::new_shared_key(
                        account,
                        &key.secret_key,
                    ));
                crate::backup::opendal::OpenDalDriver::new(
                    builder,
                    prefix,
                    Limits {
                        max_file: 5 << 40,
                        max_request: 4000 << 20,
                        piece_size: 5 << 40,
                    },
                    DEFAULT_PART_SIZE,
                    Duration::from_secs(10),
                    Duration::from_secs(60),
                )
            }
            #[cfg(not(feature = "azblob"))]
            Self::Azblob { .. } => Err(RemoteError::Unsupported(
                "Azure Blob feature disabled".into(),
            )),
        }
    }
}

impl Provider {
    /// The provider bucket record `record` names, holding `credentials`.
    pub fn from_record(record: &SdkValue, credentials: Credentials) -> Result<Self, SdkRefusal> {
        let text = |name: &str| record.get_text(name).unwrap_or("").to_owned();
        let part_size = DEFAULT_PART_SIZE;
        let provider = match record.get_text("provider") {
            Some(provider @ ("minio" | "s3")) => {
                let settings = MinioSettings {
                    endpoint: text("endpoint"),
                    bucket: text("bucket"),
                    prefix: text("prefix"),
                    region: record.get_text("region").unwrap_or("us-east-1").to_owned(),
                    credentials,
                    part_size,
                };
                if provider == "s3" {
                    Self::S3(settings)
                } else {
                    Self::Minio(settings)
                }
            }
            Some("gcs") => Self::Gcs {
                bucket: text("bucket"),
                prefix: text("prefix"),
                credentials,
            },
            Some("azblob") => Self::Azblob {
                account: text("account"),
                container: text("bucket"),
                prefix: text("prefix"),
                credentials,
            },
            Some("r2") => Self::R2(R2Settings {
                account: text("account"),
                jurisdiction: text("jurisdiction"),
                bucket: text("bucket"),
                prefix: text("prefix"),
                credentials,
                part_size,
            }),
            _ => return Err(refused("Failed", "a bucket record names no known provider")),
        };
        Ok(provider)
    }
}

/// Parse provider-specific record fields from the requested bucket URL.
pub fn record_of_url(request: &BucketConnect) -> Result<SdkValue, SdkRefusal> {
    let (name, url) = (request.name.as_str(), request.url.as_str());
    let key = SdkValue::text(&request.access_key);
    if let Some(rest) = url.strip_prefix("r2://") {
        return r2::url::record(name, rest, key);
    }
    for (scheme, provider) in [("s3://", "s3"), ("gs://", "gcs"), ("azblob://", "azblob")] {
        if let Some(rest) = url.strip_prefix(scheme) {
            return crate::backup::providers::cloud::record(request, provider, rest);
        }
    }
    let scheme = if url.starts_with("http://") {
        "http://"
    } else if url.starts_with("https://") {
        "https://"
    } else {
        return Err(refused(
            "InvalidInput",
            "expected a bucket URL with http, https, r2, s3, gs or azblob scheme",
        ));
    };
    s3::url::record(name, scheme, &url[scheme.len()..], key)
}

/// `(bucket, prefix)` of a bucket URL's path.
pub(crate) fn bucket_path(path: &str) -> Result<(String, String), SdkRefusal> {
    let path = path.trim_matches('/');
    let (bucket, prefix) = path.split_once('/').unwrap_or((path, ""));
    if bucket.is_empty() {
        return Err(refused("InvalidInput", "the URL names no bucket"));
    }
    Ok((bucket.to_owned(), prefix.trim_end_matches('/').to_owned()))
}
