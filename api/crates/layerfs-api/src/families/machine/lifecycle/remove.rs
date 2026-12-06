//! `machine.remove`: delete a VM machine and its disk; of a machine of a
//! platform removed in 2.0 only the record goes.
use crate::dispatch::table::Kind::Name;
use crate::dispatch::table::{a, call, phase, Call, PROGRESS};
#[cfg(feature = "machine")]
use crate::dispatch::Context;
use crate::dispatch::Form;
#[cfg(feature = "machine")]
use layerfs_home::names::MachineName;
#[cfg(feature = "machine")]
use layerfs_home::reply::outcome::Outcome;
#[cfg(feature = "machine")]
use layerfs_protocol::sdk::SdkValue;

/// Its answer: `ok`; `message` says when only the record went.
const FORM: Form = Form::of(&[], &["ok"], &["ok", "outcome", "machine", "message"]);

/// Its table entry.
pub(crate) const CALL: Call = call(
    "machine",
    "remove",
    &[a("machine", Name)],
    &[PROGRESS],
    "delete a VM machine and its disk",
    run,
)
.form(&FORM)
.phases(&[phase("check"), phase("delete").commit()]);

/// Runs `machine.remove`: `{ phase, done, total }` events, phases `check`
/// and `delete`. The machine's own PostgreSQL addresses go with it.
#[cfg(feature = "machine")]
fn run(context: &mut Context<'_>, args: &SdkValue) -> Outcome {
    let machine = MachineName::parse(args.get_text("machine").unwrap_or(""))?;
    let (home, events) = context.parts();
    layerfs_machine::with_users::remove(home, events, &machine, &layerfs_sandbox::users::MACHINE)
}

// without the `machine` feature (the guest worker's build) it is
// refused before any effect
crate::dispatch::guard::host_only::host_only!("remove");
