//! `backup.doctor`: one bucket answers a signed request with its saved
//! credentials (layerfs-project#227 §2.3). It writes nothing: the write
//! test that `--full` made is `backup test-write` (§5), and `--full` is
//! refused as an unknown option, with no alias.
use crate::dispatch::table::Kind::Name;
use crate::dispatch::table::{a, call, Call};
use crate::dispatch::Context;
use crate::doctor::{self, BUCKET};
use layerfs_home::reply::outcome::Outcome;
use layerfs_inspect::doctor::probe::Options;
use layerfs_inspect::node::kind::{Id, Kind};
use layerfs_protocol::sdk::SdkValue;

/// Its table entry.
pub(crate) const CALL: Call = call(
    "backup",
    "doctor",
    &[a("bucket", Name)],
    &[],
    "check a bucket: it answers a signed request with its saved key",
    run,
)
.unopened()
.form(&BUCKET)
.read_only();

fn run(context: &mut Context<'_>, args: &SdkValue) -> Outcome {
    let bucket = args.get_text("bucket").unwrap_or("");
    let id = Id::new(Kind::Bucket, bucket);
    doctor::run(context, id, Options::default())
}
