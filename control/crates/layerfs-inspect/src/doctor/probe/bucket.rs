//! The bucket probe (layerfs-project#227 §2.3): adapts
//! [`layerfs_store::backup::bucket::probe`], one signed listing request
//! within 5 s, sent once.
//!
//! - `bucket.credentials` (error): the home keeps no usable key for it, or
//!   the bucket refuses the key (HTTP 401 or 403);
//! - `bucket.reach` (error): its record cannot make a request, or the
//!   bucket does not answer, or answers with any other failure.
//!
//! Evidence is words and numbers (cause, HTTP status, phase, a known S3
//! error code): never the key, the provider's error body or a URL with a
//! secret. The write test left the doctor: `backup test-write <bucket>`
//! ([`layerfs_store::backup::bucket::write_test`]).
use super::Probe;
use crate::doctor::verdict::{Reason, Status, Verdict};
use layerfs_protocol::sdk::SdkValue;
use layerfs_store::backup::bucket::probe::{credentials_refused, evidence, probe as reach};
use layerfs_store::backup::bucket::probe::{Reach, Unsent};
use std::time::{Duration, Instant};

/// The reach check.
pub const REACH: &str = "bucket.reach";
/// The credentials check.
pub const CREDENTIALS: &str = "bucket.credentials";

/// The longest the one request may take.
pub const WAIT: Duration = Duration::from_secs(5);

/// Why no call repairs a key.
const KEY: &str = "no proven remedy (D6): `backup connect <bucket> <url> --access-key <key> --key-stdin` saves the key again and keeps the Stores' links, and no proof test covers it yet";

/// The probe.
pub fn probe(probe: &Probe<'_>) -> Verdict {
    let name = probe.node.id.name.as_str();
    let wait = probe.limit(WAIT);
    if wait.is_zero() {
        return Verdict::unchecked(Reason::Timeout, Some(REACH));
    }
    let with = |fields: SdkValue| {
        let mut all = vec![("bucket".to_owned(), SdkValue::text(name))];
        if let SdkValue::Map(fields) = fields {
            all.extend(fields);
        }
        SdkValue::Map(all)
    };
    match reach(probe.home, name, Instant::now() + wait) {
        Reach::Answered => Verdict::ok(),
        Reach::Unsent(unsent @ Unsent::Record { .. }) => {
            let evidence = with(SdkValue::map([("cause", SdkValue::text(unsent.cause()))]));
            let reason = "no remedy: its record is repaired by hand, or the bucket connected again under a new name";
            let verdict = Verdict::found(Status::Error, REACH, unsent.message());
            verdict.evidence(evidence).no_fix(reason)
        }
        Reach::Unsent(unsent @ Unsent::Key(_)) => {
            let evidence = with(SdkValue::map([("cause", SdkValue::text(unsent.cause()))]));
            let verdict = Verdict::found(Status::Error, CREDENTIALS, unsent.message());
            verdict.evidence(evidence).no_fix(KEY)
        }
        Reach::Failed(error) if credentials_refused(&error) => {
            let message = "the bucket refuses its key: a signed request was refused";
            let verdict = Verdict::found(Status::Error, CREDENTIALS, message);
            verdict.evidence(with(evidence(&error))).no_fix(KEY)
        }
        Reach::Failed(error) => {
            let message = format!(
                "the bucket does not answer a signed request: {}",
                said(&error)
            );
            let reason = "no remedy: the cause is the network, the endpoint or the bucket, not a LayerFS call";
            let verdict = Verdict::found(Status::Error, REACH, message);
            verdict.evidence(with(evidence(&error))).no_fix(reason)
        }
    }
}

/// What a failed request said, in words that hold no secret.
fn said(error: &layerfs_store::backup::bucket::RemoteError) -> String {
    use layerfs_store::backup::bucket::RemoteError;
    match error {
        RemoteError::Refused { status, .. } => format!("refused with HTTP {status}"),
        RemoteError::Unavailable(_) => "no connection was made; nothing was sent".to_owned(),
        RemoteError::Missing => "the bucket or prefix was not found (HTTP 404)".to_owned(),
        RemoteError::Uncertain(_) => "the request outcome is unknown".to_owned(),
        RemoteError::Integrity(_) => "its answer is not a listing of the saved prefix".to_owned(),
        RemoteError::Unsupported(_) => "the request is not supported".to_owned(),
        _ => "the request could not be made".to_owned(),
    }
}
