//! `sandbox.create`: start a named Sandbox on a machine (records layout 4:
//! an environment bound to no project; each mount starts its Store's daemon
//! there).
use super::get::facts;
use crate::dispatch::table::Kind::{Image, Int, Name};
use crate::dispatch::table::{a, call, opt, phase, Call, PROGRESS};
use crate::dispatch::{Context, Form, Policy};
use layerfs_home::reply::outcome::Outcome;
use layerfs_protocol::sdk::SdkValue;
use layerfs_sandbox::family::{create, CreateRequest};

/// Its answer: `ok`.
const FORM: Form = Form::of(
    &[],
    &["ok", "unchanged"],
    &[
        "ok",
        "unchanged",
        "outcome",
        "sandbox",
        "machine",
        "platform",
        "image",
        "backend",
        "route",
        "state",
        "created_at",
        "workspaces",
    ],
);

/// Its table entry.
pub(crate) const CALL: Call = call(
    "sandbox",
    "create",
    &[a("name", Name)],
    &[
        opt("machine", Name),
        opt("image", Image),
        opt("workspaces", Int),
        PROGRESS,
    ],
    "start a named Sandbox on a machine; mounts start each project's Store daemon in it",
    run,
)
.form(&FORM)
.phases(&[
    phase("inspect"),
    phase("lock"),
    phase("export"),
    phase("send").bytes(),
    phase("unpack"),
    phase("start").commit(),
])
.agent()
.policy(Policy::NewSandbox);

/// Runs `sandbox.create`. A start that fails on `native` with a daemon of
/// another build says so, with a fix that records this build's daemon
/// ([`layerfs_inspect::home::get::native_start`]). With no `machine` the
/// Sandbox runs on this host's machine. `workspaces` (K, 1 to
/// `MAX_WORKSPACES`) is the Workspaces each of its daemons holds at most;
/// with none, its machine's, else 16. Progress events are the image copy's
/// phases, then `start`.
fn run(context: &mut Context<'_>, args: &SdkValue) -> Outcome {
    let text = |name: &str| args.get_text(name).map(str::to_owned);
    let workspaces = match args.get_int("workspaces") {
        Some(k) => Some(layerfs_sandbox::lifecycle::workspaces_bound(k)?),
        None => None,
    };
    let request = CreateRequest {
        name: text("name").unwrap_or_default(),
        machine: text("machine"),
        image: text("image"),
        workspaces,
    };
    let (home, events) = context.parts();
    // a native start that failed with a daemon of another build says so
    let created = create(home, events, &request).map_err(|refusal| {
        layerfs_inspect::home::get::native_start(home, crate::families::home::build(), refusal)
    })?;
    let outcome = if created.unchanged {
        "unchanged"
    } else {
        "created"
    };
    let mut fields = vec![
        ("unchanged", SdkValue::Bool(created.unchanged)),
        ("outcome", SdkValue::text(outcome)),
        ("state", SdkValue::text("ready")),
        (
            "workspaces",
            workspaces.map_or(SdkValue::Null, |k| SdkValue::Int(i64::from(k))),
        ),
    ];
    // a new Sandbox serves no Store yet: its answer names none
    fields.extend(
        facts(&created.record)
            .into_iter()
            .filter(|(name, _)| *name != "stores"),
    );
    Ok(SdkValue::Map(
        (fields.into_iter())
            .map(|(name, value)| (name.to_owned(), value))
            .collect(),
    ))
}
