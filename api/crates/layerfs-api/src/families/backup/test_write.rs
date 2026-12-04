//! `backup.test_write <bucket>` (layerfs-project#227 §5): writes one small
//! object to the bucket, reads it back and deletes it, so it changes the
//! bucket (a versioned bucket keeps the object's versions). It is what
//! `backup doctor --full` did; the doctor itself writes nothing. One
//! attempt: a write whose outcome is not known is reported, never resent.
use crate::dispatch::table::Kind::Name;
use crate::dispatch::table::{a, call, Call};
use crate::dispatch::{Context, Form};
use layerfs_home::reply::outcome::Outcome;
use layerfs_protocol::sdk::SdkValue;

/// Returns the attempted steps and the key and version of any retained object.
const FORM: Form = Form::of(
    &[],
    &["ok", "steps", "retained"],
    &["ok", "steps", "retained"],
)
.made();

/// Its table entry.
pub(crate) const CALL: Call = call(
    "backup",
    "test_write",
    &[a("bucket", Name)],
    &[],
    "write one small object to a bucket, read it back and delete it; changes the bucket",
    run,
)
.form(&FORM);

fn run(context: &mut Context<'_>, args: &SdkValue) -> Outcome {
    let bucket = args.get_text("bucket").unwrap_or("");
    let result = layerfs_store::backup::bucket::write_test::write_test_cancellable(
        &context.home,
        bucket,
        None,
        &|| layerfs_home::cancel::requested() || context.cancelled(),
    )?;
    Ok(result.to_sdk())
}
