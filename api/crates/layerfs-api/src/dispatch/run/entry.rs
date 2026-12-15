//! The public entry points that run one call of the table, one per front
//! end, re-exported at the crate root: the Rust library ([`call`],
//! [`call_scoped`]), the `layerfs` command ([`call_cli`]) and the Node
//! binding ([`call_json`]), each also with a per-call stop request or a
//! caller-owned cancellation flag. Each hands the call to the one
//! dispatcher (`call.rs`, `call_json.rs` beside it) with the call table
//! (`families()`), the only functions of `dispatch/` that name it.
use crate::dispatch as machinery;
use crate::families::families;
use crate::{CliInput, Client, Scope, Stop};
use layerfs_home::reply::outcome::Outcome;
use layerfs_protocol::sdk::SdkValue;
use std::path::Path;

/// Runs the call `name` (`family.call`) once with named `args`, in the
/// home found in the LayerFS root `root` ([`home`](crate::home())), logged
/// as a direct library call (`client` `rust`); see [`machinery::call`].
pub fn call(
    root: Option<&Path>,
    name: &str,
    args: SdkValue,
    events: &mut dyn FnMut(SdkValue),
) -> Outcome {
    machinery::call(families(), root, name, args, events)
}

/// [`call`] with a per-call cooperative stop request `stop`.
pub fn call_with_stop(
    root: Option<&Path>,
    name: &str,
    args: SdkValue,
    events: &mut dyn FnMut(SdkValue),
    stop: &Stop,
) -> Outcome {
    machinery::call_with_stop(families(), root, name, args, events, stop)
}

/// [`call`] for a front end (`client`) with a folder scope (O32).
pub fn call_scoped(
    root: Option<&Path>,
    scope: Option<&Scope>,
    name: &str,
    args: SdkValue,
    events: &mut dyn FnMut(SdkValue),
    client: Client,
) -> Outcome {
    machinery::call_scoped(families(), root, scope, name, args, events, client)
}

/// [`call_scoped`] with a per-call cooperative stop request `stop`.
#[allow(clippy::too_many_arguments)]
pub fn call_scoped_with_stop(
    root: Option<&Path>,
    scope: Option<&Scope>,
    name: &str,
    args: SdkValue,
    events: &mut dyn FnMut(SdkValue),
    client: Client,
    stop: &Stop,
) -> Outcome {
    machinery::call_scoped_with_stop(families(), root, scope, name, args, events, client, stop)
}

/// Runs the CLI executable's checked call on its selected Store route.
#[doc(hidden)]
pub fn call_cli(
    scope: Option<&Scope>,
    name: &str,
    args: SdkValue,
    input: Option<CliInput>,
    events: &mut dyn FnMut(SdkValue),
) -> Outcome {
    machinery::call_cli(families(), scope, name, args, input, events)
}

/// [`call_cli`] with a per-call cooperative stop request `stop`.
#[doc(hidden)]
pub fn call_cli_with_stop(
    scope: Option<&Scope>,
    name: &str,
    args: SdkValue,
    input: Option<CliInput>,
    events: &mut dyn FnMut(SdkValue),
    stop: &Stop,
) -> Outcome {
    machinery::call_cli_with_stop(families(), scope, name, args, input, events, stop)
}

/// [`call`] with JSON text on both sides, for the Node binding.
pub fn call_json(
    root: Option<&Path>,
    scope: Option<&str>,
    name: &str,
    args: &str,
    events: &mut dyn FnMut(String),
    client: Client,
) -> String {
    machinery::call_json(families(), root, scope, name, args, events, client)
}

/// [`call_json`] with a per-call cooperative stop request `stop`.
#[allow(clippy::too_many_arguments)]
pub fn call_json_with_stop(
    root: Option<&Path>,
    scope: Option<&str>,
    name: &str,
    args: &str,
    events: &mut dyn FnMut(String),
    client: Client,
    stop: &Stop,
) -> String {
    machinery::call_json_with_stop(families(), root, scope, name, args, events, client, stop)
}

/// Runs one call with a caller-owned cancellation flag. Doctors return the
/// partial report and bucket write tests keep custody of any attempted PUT.
pub fn call_scoped_cancellable(
    root: Option<&Path>,
    scope: Option<&Scope>,
    name: &str,
    args: SdkValue,
    events: &mut dyn FnMut(SdkValue),
    client: Client,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> Outcome {
    let stop = Stop::from_flag(cancel);
    machinery::call_scoped_with_stop(families(), root, scope, name, args, events, client, &stop)
}

/// The Node binding's JSON call with a cancellation flag.
#[doc(hidden)]
pub fn call_json_cancellable(
    root: Option<&Path>,
    scope: Option<&str>,
    name: &str,
    args: &str,
    events: &mut dyn FnMut(String),
    client: Client,
    cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
) -> String {
    let stop = cancel.map(Stop::from_flag).unwrap_or_default();
    machinery::call_json_with_stop(families(), root, scope, name, args, events, client, &stop)
}
