//! `store.attach`: let a machine run Sandboxes of a PostgreSQL Store,
//! dialling the URL and login this computer saved; checked from it first.
//! `--dry-run` makes the check alone and records nothing.
use crate::dispatch::table::Kind::{Bool, Name};
use crate::dispatch::table::{a, call, opt, Call};
use crate::dispatch::{Context, Form};
use layerfs_home::names::{MachineName, StoreName};
use layerfs_home::reply::outcome::Outcome;
use layerfs_protocol::sdk::SdkValue;

/// Its answer: the outcome (`attached`, `checked` for an attached machine
/// checked again, or `tested` for a dry run) with what the check measured;
/// `ok` is news only as the whole answer, so the shaper drops it whenever
/// the outcome is there.
const FORM: Form = Form::of(
    &["outcome"],
    &["ok", "latency_ms"],
    &[
        "ok",
        "outcome",
        "store",
        "machine",
        "latency_ms",
        "server_version",
    ],
);

/// Its table entry.
pub(crate) const CALL: Call = call(
    "store",
    "attach",
    &[a("store", Name)],
    &[opt("machine", Name).required(), opt("dry_run", Bool)],
    "let a machine run Sandboxes of a PostgreSQL Store, checked from that machine first",
    run,
)
.form(&FORM);

/// Runs `store.attach`.
fn run(context: &mut Context<'_>, args: &SdkValue) -> Outcome {
    let store = StoreName::parse(args.get_text("store").unwrap_or(""))?;
    let machine = MachineName::parse(args.get_text("machine").unwrap_or(""))?;
    let (home, events) = context.parts();
    let dry_run = args.get_bool("dry_run");
    layerfs_store::admin::with_users::attach(
        home,
        events,
        &store,
        &machine,
        dry_run,
        &layerfs_sandbox::users::STORE,
    )
}
