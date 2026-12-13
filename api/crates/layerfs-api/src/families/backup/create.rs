//! `backup.create`: back up a sqlite Store to a bucket.
use crate::dispatch::table::Kind::Name;
use crate::dispatch::table::{a, call, opt, phase, Call, PROGRESS};
use crate::dispatch::{Context, Form, Policy};
use layerfs_home::reply::outcome::Outcome;
use layerfs_protocol::sdk::SdkValue;
use layerfs_store::backup::bucket::connect::{create_with, BackupCreate};

/// Its answer: the file and its size; `unchanged` when nothing was sent
/// (#1240).
const FORM: Form = Form::of(
    &["file", "size"],
    &["unchanged"],
    &[
        "file",
        "size",
        "unchanged",
        "outcome",
        "store",
        "bucket",
        "object",
        "sha256",
        "heads_sha256",
    ],
);

/// Its table entry.
pub(crate) const CALL: Call = call(
    "backup",
    "create",
    &[a("store", Name), a("bucket", Name)],
    &[opt("file", Name), PROGRESS],
    "back up a sqlite Store to a bucket",
    run,
)
.policy(Policy::Store("store"))
.form(&FORM)
.phases(&[
    phase("check"),
    phase("snapshot"),
    phase("send").bytes(),
    phase("hash").bytes(),
    phase("upload").commit().bytes(),
]);

/// Runs `backup.create`: `{ phase, done, total }` events, phases `check`,
/// `snapshot`, `send`, `hash` and `upload`.
fn run(context: &mut Context<'_>, args: &SdkValue) -> Outcome {
    let text = |name: &str| args.get_text(name).map(str::to_owned);
    let request = BackupCreate {
        store: text("store").unwrap_or_default(),
        bucket: text("bucket").unwrap_or_default(),
        file: text("file"),
    };
    let (home, events) = context.parts();
    let related = layerfs_store::StoreUsers::related(&layerfs_sandbox::users::STORE);
    create_with(home, events, &request, related)
}
