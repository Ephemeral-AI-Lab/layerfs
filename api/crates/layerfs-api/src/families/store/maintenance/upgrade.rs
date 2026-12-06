//! `store.upgrade`: bring an older-format Store to the latest format, in
//! place and in one transaction (#804). It runs where the Store lives, as
//! every Store call does; the `layerfs` command turns its first SIGINT or
//! SIGTERM into the process-wide cancel request, read until `commit`.
use crate::dispatch::table::Kind::Name;
use crate::dispatch::table::{a, call, phase, Call, PROGRESS};
use crate::dispatch::{Context, Form};
use layerfs_home::names::StoreName;
use layerfs_home::reply::outcome::Outcome;
use layerfs_protocol::sdk::SdkValue;

/// Its answer: the outcome (`upgraded` or `current`), and in the long
/// form the formats before and after, the steps applied and what went
/// wrong after COMMIT.
const FORM: Form = Form::of(
    &["outcome"],
    &[],
    &[
        "outcome",
        "store",
        "engine",
        "format_before",
        "format_after",
        "steps",
        "warnings",
    ],
);

/// Its table entry.
pub(crate) const CALL: Call = call(
    "store",
    "upgrade",
    &[a("store", Name)],
    &[PROGRESS],
    "bring an older Store to the latest format, in place",
    run,
)
.form(&FORM)
.phases(&[
    phase("check"),
    phase("convert"),
    phase("verify"),
    phase("commit").commit(),
]);

/// Runs `store.upgrade`.
fn run(context: &mut Context<'_>, args: &SdkValue) -> Outcome {
    let store = StoreName::parse(args.get_text("store").unwrap_or(""))?;
    let (home, events) = context.parts();
    layerfs_store::admin::with_users::upgrade(home, events, &store, &layerfs_sandbox::users::STORE)
}
