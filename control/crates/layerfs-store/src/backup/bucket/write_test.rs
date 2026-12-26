//! Conditional creation, verification and cleanup of a random diagnostic object.
#[cfg(feature = "s3")]
use super::probe::client;
use super::probe::evidence;
use super::RemoteError;
#[cfg(feature = "s3")]
use crate::backup::opendal::OpenDalDriver;
#[cfg(feature = "s3")]
use layerfs_home::reply::outcome::refused;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::path::Path;
use std::time::{Duration, Instant};

/// The longest one create may take.
pub const PUT_WINDOW: Duration = Duration::from_secs(30);
/// The longest any other step may take.
pub const STEP_WINDOW: Duration = Duration::from_secs(10);

/// One step: `put`, `reconcile`, `get` or `delete`.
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
/// attempted, reconciliation and cleanup keep their budgets.
pub fn write_test_cancellable(
    home: &Path,
    name: &str,
    until: Option<Instant>,
    cancelled: &dyn Fn() -> bool,
) -> Result<WriteTest, SdkRefusal> {
    #[cfg(not(feature = "s3"))]
    {
        let _ = (home, name, until, cancelled);
        Err(super::probe::unsupported().refusal())
    }
    #[cfg(feature = "s3")]
    {
        let client = client(home, name).map_err(|unsent| unsent.refusal())?;
        run_cancellable(&client, until, cancelled)
    }
}

#[cfg(feature = "s3")]
fn run_cancellable(
    client: &OpenDalDriver,
    until: Option<Instant>,
    cancelled: &dyn Fn() -> bool,
) -> Result<WriteTest, SdkRefusal> {
    let token = layerfs_home::record::token::random()
        .map(|bytes| layerfs_protocol::sdk::hex(&bytes))
        .map_err(|_| refused("Failed", "no random token could be made; nothing was sent"))?;
    let name = format!("_layerfs_doctor/{token}");
    let key = client.full_key(&name);
    let mut report = WriteTest {
        steps: Vec::new(),
        retained: None,
    };
    let put = if cancelled() {
        Err(RemoteError::Cancelled)
    } else {
        client.create_probe(&name, &token, window(until, PUT_WINDOW))
    };
    report.steps.push(Step {
        step: "put",
        outcome: put.as_ref().map(|_| ()).map_err(Clone::clone),
    });
    let (mut version, reconcile) = match put {
        Ok(version) => (version, false),
        Err(RemoteError::Uncertain(_)) => (None, true),
        Err(_) => return Ok(report),
    };
    let read = if !reconcile && cancelled() {
        Err(RemoteError::Cancelled)
    } else {
        client.verify_probe(
            &name,
            &token,
            version.as_deref(),
            window(until, STEP_WINDOW),
        )
    };
    let verified = read.is_ok();
    if let Ok(found) = &read {
        version = version.or_else(|| found.clone());
    }
    report.steps.push(Step {
        step: if reconcile { "reconcile" } else { "get" },
        outcome: read.map(|_| ()),
    });

    // A known version belongs to this PUT even after a failed read. With
    // only a key, require the token and bytes before removing anything.
    if verified || version.is_some() {
        let outcome = client.delete_probe(&name, version.as_deref(), window(until, STEP_WINDOW));
        let deleted = outcome.is_ok();
        report.steps.push(Step {
            step: "delete",
            outcome,
        });
        if deleted {
            return Ok(report);
        }
    }
    report.retained = Some(Retained { key, version });
    Ok(report)
}

/// The deadline of one step: a fresh window of `maximum`, never past
/// `until`.
pub fn window(until: Option<Instant>, maximum: Duration) -> Instant {
    let fresh = Instant::now() + maximum;
    until.map_or(fresh, |until| fresh.min(until))
}
