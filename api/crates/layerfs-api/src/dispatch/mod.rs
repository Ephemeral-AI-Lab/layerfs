//! The call machinery under the call table (#533 step 2, H §7.10): the
//! table's shape, the guards that refuse a call before any effect
//! (`guard/`: argument checks, folder scope, platform policy, host-only
//! calls), what a call answers (`answer/`: result keys, the forms an entry
//! declares, the one place that makes the short and the long form, the
//! refusal every front end answers and the doctors' shared answer) and the
//! one dispatcher with its call log line (`run/`, #659); moved back from
//! `layerfs-control` by layerfs-project#107, laid out by #828.
//! The 83 entries in ten families live beside it (`families/`), one folder
//! per family and one file per call; each function here that needs them
//! takes that list, except the public entry points (`run/entry.rs`), which
//! bind it for the front ends.
pub mod answer;
mod context;
pub mod guard;
#[cfg_attr(windows, path = "windows_guide.rs")]
pub mod guide;
pub(crate) mod run;
pub mod table;

pub use answer::form::{Asked, Form, Paging, Part, Place, Profile, Section, THING};
pub use context::Context;
pub use guard::arguments::size;
pub use guard::platform_policy::Policy;
pub use guard::scope::Scope;
pub use layerfs_home::json;
pub use layerfs_home::reply::events::Stop;
pub use run::call::{
    asks_detail, call, call_scoped, call_scoped_with_stop, call_with_stop, close, home, Client,
    CALLER, DETAIL, WITH,
};
pub(crate) use run::call::{
    call_cli, call_cli_with_stop, cli_defers, is_cancellable, is_stoppable,
};
pub use run::call_json::{call_json, call_json_with_stop, not_run};
pub use table::{
    find, phase, table_json, Arg, Call, CallRef, Calls, Families, Family, Kind, Phase, Redact, Run,
};
