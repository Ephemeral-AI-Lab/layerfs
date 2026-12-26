//! The SDK's public surface: the call table, one file per call under its
//! family (`families/<family>/<call>.rs`: the call's entry and the function
//! that runs it, one call of a control crate), each family's calls listed in
//! its `mod.rs`, and the call machinery in `dispatch/` (argument checks,
//! folder scope, the one dispatcher, and the forms of an answer and a
//! refusal; layerfs-project#107, call surface 2.0). Only this crate speaks
//! the SDK; the control crates' public paths the front ends use are
//! re-exported here. The `branch`, `commit` and `file`
//! calls reach the Store engine's SDK facade (layerfs-store-service
//! `methods/`) in the caller's process, the only route for Store calls
//! (#352 F-020). The seven doctors (`home`, `machine`, `store`, `sandbox`,
//! `workspace`, `project`, `backup doctor`) and the three trees (`machine`,
//! `sandbox`, `store tree`) are table calls of their families that never
//! open the home; the doctors share one answer (`dispatch/answer/doctor.rs`),
//! which is no family.
#![forbid(unsafe_code)]
#![deny(missing_docs)]

#[cfg(unix)]
pub mod dispatch;
#[cfg(unix)]
mod families;
#[cfg(unix)]
pub mod worker;

#[cfg(unix)]
use dispatch as machinery;
// the doctors' shared answer (`dispatch/answer/doctor.rs`), which each
// family's doctor entry names
#[cfg(unix)]
use dispatch::answer::doctor;

#[cfg(unix)]
pub use dispatch::answer::{keys, refusal, shape};
#[cfg(unix)]
pub use dispatch::run::entry::{
    call, call_cli, call_cli_with_stop, call_json, call_json_cancellable, call_json_with_stop,
    call_scoped, call_scoped_cancellable, call_scoped_with_stop, call_with_stop,
};
#[cfg(unix)]
pub use dispatch::{
    asks_detail, close, guide, home, json, size, Arg, Asked, Call, CallRef, Calls, Client, Context,
    Families, Family, Form, Kind, Paging, Part, Phase, Place, Policy, Profile, Redact, Run, Scope,
    Section, CALLER, DETAIL, WITH,
};
#[cfg(unix)]
pub use families::families;
#[cfg(unix)]
pub use layerfs_home::names;
/// The home (`layerfs-home`) and the Store leases, for the front ends and
/// their tests.
#[cfg(unix)]
pub mod home {
    pub use layerfs_home::disk::*;
    pub use layerfs_home::lock::{entity as entity_lock, flock, home as lock};
    pub use layerfs_home::record::process;
    pub use layerfs_home::secret::saved as secrets;
    pub use layerfs_store::admin::open::lease;
}
/// The worker of machine `name`, started if it does not answer; `None`
/// when its calls run in this process.
#[cfg(feature = "machine")]
#[doc(hidden)]
#[cfg(unix)]
pub fn running(
    home: &std::path::Path,
    name: &str,
) -> Result<Option<layerfs_machine::route::Endpoint>, layerfs_protocol::sdk::SdkRefusal> {
    layerfs_machine::with_users::running(home, name, &layerfs_sandbox::users::MACHINE)
}
/// A per-call cooperative stop request passed beside `events`.
#[cfg(unix)]
pub use layerfs_home::reply::events::Stop;
/// A doctor's statuses and `--fail-on` (layerfs-project#227 §3.2), and the
/// node kinds whose lists nest its answer, for the front ends.
#[cfg(unix)]
pub use layerfs_inspect::doctor::answer::FailOn;
#[cfg(unix)]
pub use layerfs_inspect::doctor::verdict::Status;
#[cfg(unix)]
pub use layerfs_inspect::node::kind::Kind as NodeKind;

/// A remedy step's shell words, derived from the call table as `layerfs
/// help` prints the call; None when the shell cannot say it.
#[cfg(unix)]
pub fn argv(step: &layerfs_inspect::doctor::remedy::Step) -> Option<Vec<String>> {
    dispatch::answer::argv::argv(families(), step)
}
#[cfg(unix)]
pub use layerfs_store::admin::with_users::close_idle;
/// The Store formats this build writes, per engine, as `layerfs --version
/// --json` shows them (#804).
#[cfg(unix)]
pub use layerfs_store::upgrade::FORMATS;

/// Every call, in table order.
#[cfg(unix)]
pub fn calls() -> Vec<CallRef> {
    machinery::table::calls(families()).collect()
}

/// The call named `family.call`.
#[cfg(unix)]
pub fn find(name: &str) -> Option<CallRef> {
    machinery::find(families(), name)
}

/// The whole table as JSON text, for front ends that build their functions
/// from it.
#[cfg(unix)]
pub fn table_json() -> String {
    machinery::table_json(families())
}

/// Whether call `name` (`family.call`) honors a cooperative stop request at checkpoints.
#[doc(hidden)]
#[cfg(unix)]
pub fn is_stoppable(name: &str) -> bool {
    machinery::is_stoppable(name)
}

/// Whether call `name` (`family.call`) honors a cancellation flag with its own partial/custody answer.
#[doc(hidden)]
#[cfg(unix)]
pub fn is_cancellable(name: &str) -> bool {
    machinery::is_cancellable(name)
}

/// Whether the last CLI call's deferred `file apply` input was not JSON.
#[doc(hidden)]
#[cfg(unix)]
pub use layerfs_store::admin::host_worker::write::take_input_not_json;
/// A write input the CLI has not read yet.
#[doc(hidden)]
#[cfg(unix)]
pub use layerfs_store::admin::host_worker::write::{Input as CliInput, InputKind as CliInputKind};

/// Whether the CLI defers the input of write `name` to `project`.
#[doc(hidden)]
#[cfg(unix)]
pub fn cli_defers(name: &str, project: &str) -> bool {
    machinery::cli_defers(name, project)
}

#[cfg(windows)]
pub use layerfs_windows as windows;
