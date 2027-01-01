//! `backup test-write <bucket>` (layerfs-project#227 §5; from
//! `layerfs-inspect` `home/bucket.rs`, the `--full` write test that left
//! the doctor): writes, reads and deletes one small object, and so changes
//! the bucket.
//!
//! Nothing is written unless the bucket reports enabled object versioning.
//! The object is a version-owned probe under the reserved
//! `_layerfs_doctor/` prefix, created with `If-None-Match: *`, read back by
//! its version and deleted by its version only. Every request is sent
//! once: a lost create is reconciled by reading that exact key, never
//! resent; a delete that is refused, lost or out of time leaves the
//! object, which [`WriteTest::retained`] names (key and version) so a
//! person can remove exactly it.
use super::probe::{client, evidence};
use super::RemoteError;
use crate::backup::s3_api::S3Client;
use layerfs_home::reply::outcome::refused;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::path::Path;
use std::time::{Duration, Instant};

/// The longest one create may take.
pub const PUT_WINDOW: Duration = Duration::from_secs(30);
/// The longest any other step may take. `LAYERFS_TEST_BUCKET_STEP_MS`
/// (hidden, for tests only) shortens it.
pub const STEP_WINDOW: Duration = Duration::from_secs(10);

/// One step: `versioning`, `put`, `reconcile`, `get` or `delete`.
#[derive(Clone, Debug)]
pub struct Step {
    /// Its word.
    pub step: &'static str,
    /// What it found.
    pub outcome: Result<(), RemoteError>,
}

/// An object the test may have left in the bucket.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Retained {
    /// Its full key.
    pub key: String,
    /// The version the test owns, when one was established.
    pub version: Option<String>,
}

/// What one write test found, in the order its steps ran.
#[derive(Clone, Debug)]
pub struct WriteTest {
    /// The steps that ran.
    pub steps: Vec<Step>,
    /// The object it may have left, when its delete did not succeed.
    pub retained: Option<Retained>,
}

impl WriteTest {
    /// Whether every step succeeded and nothing was left.
    pub fn ok(&self) -> bool {
        self.retained.is_none()
            && self.steps.iter().all(|step| step.outcome.is_ok())
            && self.steps.iter().any(|step| step.step == "delete")
    }

    /// The step `step`, when it ran.
    pub fn step(&self, step: &str) -> Option<&Step> {
        self.steps.iter().find(|found| found.step == step)
    }

    /// `{ ok, steps: [{ step, outcome, evidence }], retained: { key,
    /// version } | null }`: `outcome` is `ok`, `refused`, `uncertain`,
    /// `unsupported`, `integrity`, `unavailable`, `cancelled` or `failed`; `evidence`
    /// is [`super::probe::evidence`] for a failed step. No secret.
    pub fn to_sdk(&self) -> SdkValue {
        let steps = self.steps.iter().map(|step| {
            let (word, evidence) = match &step.outcome {
                Ok(()) => ("ok", SdkValue::Null),
                Err(error) => (outcome(error), evidence(error)),
            };
            SdkValue::map([
                ("step", SdkValue::text(step.step)),
                ("outcome", SdkValue::text(word)),
                ("evidence", evidence),
            ])
        });
        let retained = self.retained.as_ref().map_or(SdkValue::Null, |left| {
            SdkValue::map([
                ("key", SdkValue::text(&left.key)),
                ("version", SdkValue::opt_text(left.version.clone())),
            ])
        });
        SdkValue::map([
            ("ok", SdkValue::Bool(self.ok())),
            ("steps", SdkValue::List(steps.collect())),
            ("retained", retained),
        ])
    }
}

/// The word of a failed step.
fn outcome(error: &RemoteError) -> &'static str {
    match error {
        RemoteError::Refused { .. } => "refused",
        RemoteError::Uncertain(_) => "uncertain",
        RemoteError::Unsupported(_) => "unsupported",
        RemoteError::Integrity(_) => "integrity",
        RemoteError::Unavailable(_) => "unavailable",
        RemoteError::Cancelled => "cancelled",
        _ => "failed",
    }
}

/// Writes, reads and deletes one object in bucket `name` (its record and
/// key from `home`), every step within its own window and all before
/// `until` when given. `Err` when no request can be made: the bucket's
/// record or key (the key's refusal carries the line that connects it
/// again), or no random token for the object. Changes the bucket.
pub fn write_test(
    home: &Path,
    name: &str,
    until: Option<Instant>,
) -> Result<WriteTest, SdkRefusal> {
    write_test_cancellable(home, name, until, &|| false)
}

/// Runs the write test with cooperative cancellation. Once a PUT is
/// attempted, reconciliation and version-specific cleanup keep their budgets.
pub fn write_test_cancellable(
    home: &Path,
    name: &str,
    until: Option<Instant>,
    cancelled: &dyn Fn() -> bool,
) -> Result<WriteTest, SdkRefusal> {
    let client = client(home, name).map_err(|unsent| unsent.refusal())?;
    run_cancellable(&client, until, cancelled)
}

/// [`write_test`] with `client`.
pub fn run(client: &S3Client, until: Option<Instant>) -> Result<WriteTest, SdkRefusal> {
    run_cancellable(client, until, &|| false)
}

fn run_cancellable(
    client: &S3Client,
    until: Option<Instant>,
    cancelled: &dyn Fn() -> bool,
) -> Result<WriteTest, SdkRefusal> {
    // the token first: a test that cannot name its object sends nothing
    let token = layerfs_home::record::token::random()
        .map(|bytes| layerfs_protocol::sdk::hex(&bytes))
        .map_err(|_| refused("Failed", "no random token could be made; nothing was sent"))?;
    let key = client
        .diagnostic_key(&token)
        .map_err(|error| refused("Failed", error.to_string()))?;
    let step = layerfs_machine::test_wait("LAYERFS_TEST_BUCKET_STEP_MS", STEP_WINDOW);
    let mut steps = Vec::new();
    let mut record = |step, outcome: &Result<(), RemoteError>| {
        steps.push(Step {
            step,
            outcome: outcome.clone(),
        })
    };
    let versioning = if cancelled() {
        Err(RemoteError::Cancelled)
    } else {
        client.diagnostic_versioning(window(until, step))
    };
    record("versioning", &versioning);
    if versioning.is_err() {
        return Ok(WriteTest {
            steps,
            retained: None,
        });
    }
    let put = if cancelled() {
        Err(RemoteError::Cancelled)
    } else {
        client.diagnostic_create(&token, window(until, PUT_WINDOW))
    };
    let object = match put {
        Ok(object) => {
            record("put", &Ok(()));
            object
        }
        Err(error @ RemoteError::Uncertain(_)) => {
            record("put", &Err(error));
            match client.diagnostic_reconcile(&token, window(until, step)) {
                Ok(object) => {
                    record("reconcile", &Ok(()));
                    object
                }
                Err(error) => {
                    record("reconcile", &Err(error));
                    let retained = Some(Retained { key, version: None });
                    return Ok(WriteTest { steps, retained });
                }
            }
        }
        Err(error) => {
            record("put", &Err(error));
            return Ok(WriteTest {
                steps,
                retained: None,
            });
        }
    };
    let read = if cancelled() {
        Err(RemoteError::Cancelled)
    } else {
        client.diagnostic_read(&object, window(until, step))
    };
    record("get", &read);
    let delete = client.diagnostic_delete(&object, window(until, step));
    record("delete", &delete);
    let retained = delete.is_err().then(|| Retained {
        key,
        version: Some(object.version().to_owned()),
    });
    Ok(WriteTest { steps, retained })
}

/// The deadline of one step: a fresh window of `maximum`, never past
/// `until`.
pub fn window(until: Option<Instant>, maximum: Duration) -> Instant {
    let fresh = Instant::now() + maximum;
    until.map_or(fresh, |until| fresh.min(until))
}
