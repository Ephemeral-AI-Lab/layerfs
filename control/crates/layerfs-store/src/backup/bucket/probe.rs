//! One authenticated listing under the saved prefix within an absolute deadline.
#[cfg(feature = "s3")]
use super::record::BucketRecord;
use super::RemoteError;
#[cfg(feature = "s3")]
use crate::backup::opendal::OpenDalDriver;
use layerfs_home::reply::outcome::refused;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::path::Path;
use std::time::Instant;

/// Why no request was sent.
#[derive(Clone, Debug)]
pub enum Unsent {
    /// The bucket's record cannot make a request: `cause` is a word
    /// (`record_missing`, `record_unreadable`, `version`, `identity`,
    /// `unsupported_provider`, `client_not_validated`).
    Record {
        /// The cause word.
        cause: &'static str,
        /// One line; never a secret.
        message: String,
    },
    /// The bucket's key cannot be read from the home: the refusal, whose
    /// detail may carry the line that connects the bucket again.
    Key(SdkRefusal),
}

impl Unsent {
    /// The cause word: the record's cause, or the key refusal's code.
    pub fn cause(&self) -> &str {
        match self {
            Unsent::Record { cause, .. } => cause,
            Unsent::Key(refusal) => &refusal.code,
        }
    }

    /// One line.
    pub fn message(&self) -> &str {
        match self {
            Unsent::Record { message, .. } => message,
            Unsent::Key(refusal) => &refusal.message,
        }
    }

    /// As a refusal: `Failed` for a record, the key's own refusal (with its
    /// fix) for a key.
    pub fn refusal(self) -> SdkRefusal {
        match self {
            Unsent::Record { message, .. } => refused("Failed", message),
            Unsent::Key(refusal) => refusal,
        }
    }
}

/// What one probe of a bucket found.
#[derive(Clone, Debug)]
pub enum Reach {
    /// The bucket answered one signed listing page.
    Answered,
    /// No request was sent.
    Unsent(Unsent),
    /// The request was sent, or tried, and failed.
    Failed(RemoteError),
}

fn record_fault(cause: &'static str, message: &str) -> Unsent {
    Unsent::Record {
        cause,
        message: message.to_owned(),
    }
}

/// Bucket `name`'s diagnostic client, from its saved record and the key
/// the home keeps; sends nothing.
#[cfg(feature = "s3")]
pub(super) fn client(home: &Path, name: &str) -> Result<OpenDalDriver, Unsent> {
    let record = match BucketRecord::of(home, name) {
        Ok(record) => record,
        Err(refusal) if refusal.code == "NotFound" => {
            return Err(record_fault(
                "record_missing",
                "no bucket is saved under this name",
            ))
        }
        Err(_) => {
            return Err(record_fault(
                "record_unreadable",
                "the bucket's record is unreadable or invalid",
            ))
        }
    };
    let fields = record.to_record();
    if fields.get_int("v") != Some(layerfs_home::disk::RECORD_VERSION) {
        return Err(record_fault(
            "version",
            "the bucket's record is not of this build's record version",
        ));
    }
    if fields.get_text("name") != Some(name) {
        return Err(record_fault(
            "identity",
            "the bucket's record names another bucket",
        ));
    }
    if !matches!(
        fields.get_text("provider"),
        Some("r2" | "minio" | "s3" | "azblob" | "gcs")
    ) {
        return Err(unsupported());
    }
    let credentials = record.credentials(home).map_err(Unsent::Key)?;
    let provider =
        super::registry::Provider::from_record(fields, credentials).map_err(|_| unsupported())?;
    provider.open().map_err(|err| match err {
        RemoteError::Unsupported(_) => unsupported(),
        _ => record_fault(
            "client_not_validated",
            "the bucket's saved settings or key could not be validated",
        ),
    })
}

pub(super) fn unsupported() -> Unsent {
    record_fault(
        "unsupported_provider",
        "this build does not support the saved bucket provider",
    )
}

/// One probe of bucket `name`: its client, then one signed listing page
/// within `until`. Sent once; a lost answer is [`RemoteError::Uncertain`],
/// never resent.
pub fn probe(home: &Path, name: &str, until: Instant) -> Reach {
    #[cfg(not(feature = "s3"))]
    {
        let _ = (home, name, until);
        Reach::Unsent(unsupported())
    }
    #[cfg(feature = "s3")]
    {
        let client = match client(home, name) {
            Ok(client) => client,
            Err(unsent) => return Reach::Unsent(unsent),
        };
        match client.diagnostic_list(until) {
            Ok(()) => Reach::Answered,
            Err(error) => Reach::Failed(error),
        }
    }
}

/// Whether `error` is the bucket refusing the key: HTTP 401 or 403.
pub fn credentials_refused(error: &RemoteError) -> bool {
    matches!(
        error,
        RemoteError::Refused {
            status: 401 | 403,
            ..
        }
    )
}

/// The S3 error codes shown as evidence; any other is left out, so a
/// provider's error body is never echoed.
pub(crate) const KNOWN: [&str; 14] = [
    "AccessDenied",
    "SignatureDoesNotMatch",
    "InvalidAccessKeyId",
    "AuthorizationHeaderMalformed",
    "PermanentRedirect",
    "NoSuchBucket",
    "PreconditionFailed",
    "ConditionalRequestConflict",
    "InvalidRequest",
    "NotImplemented",
    "RequestTimeTooSkewed",
    "ExpiredToken",
    "InvalidToken",
    "SlowDown",
];

/// The evidence of a failed request: `{ cause, http_status, phase,
/// s3_code }`, words and numbers only (no message, body or secret).
pub fn evidence(error: &RemoteError) -> SdkValue {
    let (cause, status) = match error {
        RemoteError::Missing => ("missing", SdkValue::Int(404)),
        RemoteError::Refused { status, .. } => ("refused", SdkValue::Int(i64::from(*status))),
        RemoteError::Unavailable(_) => ("unavailable_before_send", SdkValue::Null),
        RemoteError::Cancelled => ("cancelled", SdkValue::Null),
        RemoteError::Uncertain(_) => ("uncertain_after_send", SdkValue::Null),
        RemoteError::Unsupported(_) => ("unsupported", SdkValue::Null),
        RemoteError::Integrity(_) => ("integrity", SdkValue::Null),
        _ => ("invalid_or_local", SdkValue::Null),
    };
    let phase = match error {
        RemoteError::Missing => "http_response",
        RemoteError::Unavailable(_) => "connection_before_send",
        RemoteError::Uncertain(_) => "exchange_after_send",
        RemoteError::Cancelled => "before_send",
        RemoteError::Refused { .. } => "http_response",
        _ => "local_or_validation",
    };
    let code = match error {
        RemoteError::Refused { code, .. } if KNOWN.contains(&code.as_str()) => SdkValue::text(code),
        _ => SdkValue::Null,
    };
    SdkValue::map([
        ("cause", SdkValue::text(cause)),
        ("http_status", status),
        ("phase", SdkValue::text(phase)),
        ("s3_code", code),
    ])
}
