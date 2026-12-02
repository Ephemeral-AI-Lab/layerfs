//! The library's one call with JSON text on both sides, for the front ends
//! that cross a language boundary (the Node binding): arguments,
//! scope, events and the answer are JSON, bytes as `{ "base64": … }`. The
//! answer is always text: `{ value }` or `{ refused }`, the refusal as
//! every front end answers it (`{ error, message, fix }` and the fields the
//! next call needs; `detail` when the call asked for the long form).
//! A panic is caught here (layerfs-project#210): a read-only call that has
//! sent no event answers `Failed`, and any other answers `Unknown`.
//! Nothing is retried here.
use super::call::{asks_detail, call_scoped_controlled, refuse_early, Client};
use crate::dispatch::{json, table, Family, Scope};
use layerfs_home::reply::outcome::{refused, Outcome};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::Path;
use std::sync::{atomic::AtomicBool, Arc};

/// The most of a call's name a panic refusal keeps.
const NAME_BOUND: usize = 300;

fn one_line(text: &str) -> String {
    (text.chars().take(NAME_BOUND))
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn run(
    families: &'static [Family],
    home: Option<&Path>,
    scope: Option<&str>,
    name: &str,
    args: &str,
    events: &mut dyn FnMut(String),
    (client, cancel): (Client, Option<Arc<AtomicBool>>),
    detail: &mut bool,
    sent: &mut bool,
) -> Outcome {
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
        Err(refusal) => return refuse_early(families, home, name, client, refusal),
    };
    *detail = asks_detail(&args);
    let mut send = |event: SdkValue| {
        *sent = true;
        events(json::print(&event));
    };
    call_scoped_controlled(
        families,
        home,
        scope.as_ref(),
        name,
        args,
        &mut send,
        (client, cancel),
    )
}

/// Runs the call `name` of `families` once with JSON `args`, in the home found in `root` (else the default)
/// and under JSON `scope` (`{ folder, branch? }`); each event goes to
/// `events` as JSON text, the call logged as made by `client`. Returns the
/// answer as JSON text. A panic is caught and answered as `Failed` for a
/// read-only call that sent no event, else `Unknown`.
pub fn call_json(
    families: &'static [Family],
    home: Option<&Path>,
    scope: Option<&str>,
    name: &str,
    args: &str,
    events: &mut dyn FnMut(String),
    client: Client,
) -> String {
    call_json_controlled(families, home, scope, name, args, events, (client, None))
}

/// [`call_json`] with a caller-owned cancellation flag, for the Node binding.
#[doc(hidden)]
pub fn call_json_controlled(
    families: &'static [Family],
    home: Option<&Path>,
    scope: Option<&str>,
    name: &str,
    args: &str,
    events: &mut dyn FnMut(String),
    (client, cancel): (Client, Option<Arc<AtomicBool>>),
) -> String {
    let mut detail = false;
    let mut sent = false;
    let outcome = match catch_unwind(AssertUnwindSafe(|| {
        run(
            families,
            home,
            scope,
            name,
            args,
            events,
            (client, cancel),
            &mut detail,
            &mut sent,
        )
    })) {
        Ok(outcome) => outcome,
        Err(_) => {
            let _ = layerfs_home::log::trace::steps_take();
            let read_only = !sent && table::find(families, name).is_some_and(|spec| spec.read_only);
            let call = one_line(name);
            let refusal = if read_only {
                refused("Failed", format!("{call} panicked and changed nothing"))
            } else {
                refused(
                    "Unknown",
                    format!("{call} panicked; it may have run, and was not retried"),
                )
            };
            let _ = catch_unwind(AssertUnwindSafe(|| {
                let _ = refuse_early(families, home, &call, client, refusal.clone());
            }));
            Err(refusal)
        }
    };
    let answer = match outcome {
        Ok(value) => SdkValue::map([("value", value)]),
        Err(refusal) => SdkValue::map([(
            "refused",
            crate::dispatch::answer::refusal::value(&refusal, detail),
        )]),
    };
    json::print(&answer)
}
