//! The library's one call with JSON text on both sides, for the front ends
//! that cross a language boundary (the Node binding): arguments,
//! scope, events and the answer are JSON, bytes as `{ "base64": … }`. The
//! answer is always text: `{ value }` or `{ refused }`, the refusal as
//! every front end answers it (`{ error, message, fix }` and the fields the
//! next call needs; `detail` when the call asked for the long form).
//! Nothing is retried here.
use super::call::{asks_detail, refuse_early, Client};
use crate::dispatch::{call_scoped_with_stop, json, Family, Scope};
use layerfs_home::reply::events::Stop;
use layerfs_home::reply::outcome::{refused, Outcome};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};

/// One call's outcome, and whether it asked for the long form.
type Ran = (Outcome, bool);
use std::path::Path;

#[allow(clippy::too_many_arguments)]
fn run(
    families: &'static [Family],
    home: Option<&Path>,
    scope: Option<&str>,
    name: &str,
    args: &str,
    events: &mut dyn FnMut(String),
    client: Client,
    stop: &Stop,
) -> Ran {
    let parse = |text: &str| json::parse(text).map_err(|why| refused("InvalidInput", why.0));
    let read = || -> Result<_, SdkRefusal> {
        let args = parse(args)?;
        let scope = match scope {
            Some(text) => Some(Scope::parse(&parse(text)?)?),
            None => None,
        };
        Ok((args, scope))
    };
    let (args, scope) = match read() {
        Ok(read) => read,
        Err(refusal) => return (refuse_early(families, home, name, client, refusal), false),
    };
    let detail = asks_detail(&args);
    let mut send = |event: SdkValue| events(json::print(&event));
    let outcome = call_scoped_with_stop(
        families,
        home,
        scope.as_ref(),
        name,
        args,
        &mut send,
        client,
        stop,
    );
    (outcome, detail)
}

/// Runs the call `name` of `families` once with JSON `args`, in the home found in `root` (else the default)
/// and under JSON `scope` (`{ folder, branch? }`); each event goes to
/// `events` as JSON text, the call logged as made by `client`. Returns the
/// answer as JSON text.
pub fn call_json(
    families: &'static [Family],
    home: Option<&Path>,
    scope: Option<&str>,
    name: &str,
    args: &str,
    events: &mut dyn FnMut(String),
    client: Client,
) -> String {
    call_json_with_stop(
        families,
        home,
        scope,
        name,
        args,
        events,
        client,
        &Stop::new(),
    )
}

/// [`call_json`] with a per-call cooperative stop request `stop`.
#[allow(clippy::too_many_arguments)]
pub fn call_json_with_stop(
    families: &'static [Family],
    home: Option<&Path>,
    scope: Option<&str>,
    name: &str,
    args: &str,
    events: &mut dyn FnMut(String),
    client: Client,
    stop: &Stop,
) -> String {
    let answer = match run(families, home, scope, name, args, events, client, stop) {
        (Ok(value), _) => SdkValue::map([("value", value)]),
        (Err(refusal), detail) => SdkValue::map([(
            "refused",
            crate::dispatch::answer::refusal::value(&refusal, detail),
        )]),
    };
    json::print(&answer)
}

/// [`call_json`]'s answer for a call that never ran: refused with `code`
/// and `message`, in the form `detail` asks. For a front end whose own
/// machinery stopped the call before the library saw it (the Node binding,
/// with no thread for it); nothing is logged, as no call was made.
pub fn not_run(code: &str, message: &str, detail: bool) -> String {
    let refusal = refused(code, message);
    json::print(&SdkValue::map([(
        "refused",
        crate::dispatch::answer::refusal::value(&refusal, detail),
    )]))
}
