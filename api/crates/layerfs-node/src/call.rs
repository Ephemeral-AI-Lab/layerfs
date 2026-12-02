//! The binding's exported functions.
pub use crate::run::Cancellation;
use napi::{Env, JsFunction, JsObject};
use napi_derive::napi;

/// The call table as JSON text.
#[napi]
pub fn table() -> String {
    layerfs_api::table_json()
}

/// Runs the call `name` once with JSON `args` on its own OS thread, in the
/// home found in the LayerFS root `root` (else the library's default) and
/// under `scope` (JSON `{ project, folder, branch? }`), each event sent to
/// `on_event` as JSON text. Resolves to JSON text `{ events, answer }`:
/// `events` counts the events queued to `on_event`, which arrive on their
/// own handle and may come after the resolve, so the package waits for that
/// many before it settles. `on_event` must not throw: the package catches
/// every error of its handlers.
#[napi]
pub fn call(
    env: Env,
    name: String,
    args: String,
    root: Option<String>,
    scope: Option<String>,
    on_event: Option<JsFunction>,
    cancellation: Option<&Cancellation>,
) -> napi::Result<JsObject> {
    crate::run::call(
        env,
        layerfs_api::families(),
        name,
        args,
        root,
        scope,
        on_event,
        cancellation,
    )
}

/// Closes every Store this process holds open with no call running, which
/// releases its leases (outside the call table), and ends its idle Sandbox
/// daemon sessions inside a short bound (layerfs-project#181): what a
/// process calls before it exits. A later call opens its Store and its
/// daemon connection again. Answers how many Stores it closed.
#[napi]
pub fn close() -> u32 {
    u32::try_from(layerfs_api::close()).unwrap_or(u32::MAX)
}
