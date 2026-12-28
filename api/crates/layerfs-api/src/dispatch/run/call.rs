//! The one entry of the library: `call(root, name, args, events)`. Every
//! front end (the `layerfs` binary and Node) makes exactly this
//! call, so results and errors are the same by construction. A machine's
//! worker serves its requests through `worker_server` (`ops::run`), not here, so
//! one call is dispatched, and logged, once.
//!
//! A call runs once. Its arguments are checked against the table before any
//! effect, then its family's function runs with a [`Context`]: the home and
//! the call's one event stream (O22), which carries `workspace.exec`'s
//! output and the progress of `project.init`, `project.export`, `store.move`,
//! `store.compact`, `backup.create` and `backup.restore`. Result keys are
//! snake_case in every front end. When it ends, one line goes to the home's
//! call log (#659), except for a call its table entry marks `quiet`, and
//! with `LAYERFS_LOGS=0`.
//!
//! Four arguments belong to no table entry and are taken out before the
//! check: `log_tag`, and the global options of the call surface (2.0),
//! `detail` (the long form), `with` (the sections to add) and `caller`
//! (who makes the call, #1104). Every call needs a caller: the `caller`
//! argument, else `LAYERFS_CALLER`; a call without one is refused
//! `InvalidInput` before any effect. Once the arguments are checked it goes
//! back into them as `caller`, so every Commit the call makes records it. A migrated
//! call's result is shaped by [`shape`](crate::dispatch::answer::shape) into the form asked;
//! a refusal leaves with one of the fourteen public codes
//! ([`refusal`](crate::dispatch::answer::refusal)). A panic in a call ends
//! at the dispatcher: the call is refused `Unknown`, as what it changed is
//! not known, and logged like any refusal (layerfs-project#210).
use super::call_log;
use crate::dispatch::answer::form::Asked;
use crate::dispatch::answer::{refusal, shape};
use crate::dispatch::guard::arguments;
use crate::dispatch::table::Call;
use crate::dispatch::{table, table::Family, Context, Scope};
use layerfs_home::reply::events::Stop;
use layerfs_home::reply::outcome::{refused, stopped, Outcome};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::time::Instant;

/// Which front end made a call, as its call log line names it (#659 L8).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Client {
    /// The `layerfs` command.
    Cli,
    /// The Node binding.
    Node,
    /// A direct library call (`layerfs_api::call`, tests, embedders).
    Rust,
}

impl Client {
    /// Its name in a log line: `cli`, `node` or `rust`.
    pub fn name(self) -> &'static str {
        match self {
            Client::Cli => "cli",
            Client::Node => "node",
            Client::Rust => "rust",
        }
    }
}

/// The argument that tags one call's log line; no table entry declares it.
const LOG_TAG: &str = "log_tag";
/// The global option that asks for the long form; no table entry declares it.
pub const DETAIL: &str = "detail";
/// The global option that names the sections to add; no table entry
/// declares it. The shell takes `--with a,b`, Node `with: ["a", "b"]`.
pub const WITH: &str = "with";
/// The global option that names who makes the call (#1104); no table entry
/// declares it. The shell takes `--caller <name>`, Node `caller: "<name>"`;
/// `LAYERFS_CALLER` gives it when the call does not.
pub const CALLER: &str = "caller";

/// The home a call uses, found in its LayerFS root: `root` when given,
/// else `LAYERFS_ROOT`, else `~/.layerfs` (O28); the root itself while it
/// holds `layerfs.json`, else `<root>/home`
/// ([`layerfs_home::disk::root`]). The root must be an absolute path.
pub fn home(root: Option<&Path>) -> Result<PathBuf, layerfs_protocol::sdk::SdkRefusal> {
    layerfs_home::disk::root::home(root)
}

/// Runs the call `name` (`family.call`) of `families` once with named
/// `args`, as a direct library call.
pub fn call(
    families: &'static [Family],
    home_path: Option<&Path>,
    name: &str,
    args: SdkValue,
    events: &mut dyn FnMut(SdkValue),
) -> Outcome {
    call_scoped(families, home_path, None, name, args, events, Client::Rust)
}

/// Runs [`call`] with a per-call cooperative stop request `stop`.
pub fn call_with_stop(
    families: &'static [Family],
    home_path: Option<&Path>,
    name: &str,
    args: SdkValue,
    events: &mut dyn FnMut(SdkValue),
    stop: &Stop,
) -> Outcome {
    call_scoped_with_stop(
        families,
        home_path,
        None,
        name,
        args,
        events,
        Client::Rust,
        stop,
    )
}

/// [`call`] for a client with a folder scope (O32): the scope guards and
/// rewrites the checked arguments before any effect. With
/// `LAYERFS_TRACE_STEP` set, its steps are traced (`trace::stepped`). A
/// top-level `log_tag` argument is taken out before checking and tags the
/// call's log line, else `LAYERFS_LOGS_TAG` does; `detail` and `with` are
/// taken out the same way and say which form answers.
pub fn call_scoped(
    families: &'static [Family],
    home_path: Option<&Path>,
    scope: Option<&Scope>,
    name: &str,
    args: SdkValue,
    events: &mut dyn FnMut(SdkValue),
    client: Client,
) -> Outcome {
    call_scoped_with_stop(
        families,
        home_path,
        scope,
        name,
        args,
        events,
        client,
        &Stop::new(),
    )
}

/// [`call_scoped`] with a per-call cooperative stop request `stop`.
#[allow(clippy::too_many_arguments)]
pub fn call_scoped_with_stop(
    families: &'static [Family],
    home_path: Option<&Path>,
    scope: Option<&Scope>,
    name: &str,
    args: SdkValue,
    events: &mut dyn FnMut(SdkValue),
    client: Client,
    stop: &Stop,
) -> Outcome {
    call_from(
        families,
        home_path,
        scope,
        name,
        args,
        events,
        FrontEnd::Library(client),
        stop,
    )
}

/// The CLI executable's checked call, eligible for the host worker route,
/// with the input of a write the CLI deferred.
pub fn call_cli(
    families: &'static [Family],
    scope: Option<&Scope>,
    name: &str,
    args: SdkValue,
    input: Option<layerfs_store::admin::input::Input>,
    events: &mut dyn FnMut(SdkValue),
) -> Outcome {
    call_cli_with_stop(families, scope, name, args, input, events, &Stop::new())
}

/// [`call_cli`] with a per-call cooperative stop request `stop`.
pub fn call_cli_with_stop(
    families: &'static [Family],
    scope: Option<&Scope>,
    name: &str,
    args: SdkValue,
    input: Option<layerfs_store::admin::input::Input>,
    events: &mut dyn FnMut(SdkValue),
    stop: &Stop,
) -> Outcome {
    let front = FrontEnd::Cli;
    layerfs_store::admin::input::with_input(input, || {
        call_from(families, None, scope, name, args, events, front, stop)
    })
}

#[cfg(unix)]
/// Whether the CLI defers the input of write `name` to `project`: true only
/// for a host-machine sqlite Store whose worker endpoint fits (the call's
/// route is still chosen at its boundary; a deferred input it does not
/// stream is read whole there).
pub fn cli_defers(name: &str, project: &str) -> bool {
    cfg!(all(
        feature = "machine",
        any(target_os = "macos", target_os = "linux")
    )) && matches!(name, "file.write" | "file.apply")
        && home(None)
            .is_ok_and(|home| layerfs_store::admin::host_worker::write::likely(&home, project))
}

/// A Windows host has no Unix Store worker to consume deferred input.
#[cfg(windows)]
pub fn cli_defers(_name: &str, _project: &str) -> bool {
    false
}

enum FrontEnd {
    Cli,
    Library(Client),
}

/// The CLI calls that may take the host worker route.
const HOST_ROUTE: [&str; 26] = [
    "file.read",
    "file.stat",
    "file.list",
    "file.glob",
    "file.grep",
    "file.history",
    "file.blame",
    "file.write",
    "file.edit",
    "file.mkdir",
    "file.rm",
    "file.cp",
    "file.mv",
    "file.apply",
    "commit.get",
    "commit.list",
    "commit.diff",
    "branch.get",
    "branch.list",
    "branch.fork",
    "branch.remove",
    "branch.merge",
    "branch.publish",
    "project.stats",
    "project.hide_path",
    "store.get",
];

#[allow(clippy::too_many_arguments)]
fn call_from(
    families: &'static [Family],
    home_path: Option<&Path>,
    scope: Option<&Scope>,
    name: &str,
    mut args: SdkValue,
    events: &mut dyn FnMut(SdkValue),
    origin: FrontEnd,
    stop: &Stop,
) -> Outcome {
    let client = match origin {
        FrontEnd::Cli => Client::Cli,
        FrontEnd::Library(client) => client,
    };
    let mut log = Log::start(families, name, client, take_tag(&mut args));
    log.host_reads = matches!(origin, FrontEnd::Cli)
        && cfg!(all(
            feature = "machine",
            any(target_os = "macos", target_os = "linux")
        ))
        && HOST_ROUTE.contains(&name);
    let outcome = layerfs_home::log::trace::stepped(name, || {
        // caught inside the step trace, so the trace and the log line
        // complete as for any refusal; a panic's own message went to stderr
        catch_unwind(AssertUnwindSafe(|| {
            scoped(
                families, home_path, scope, name, args, events, &mut log, stop,
            )
        }))
        .unwrap_or_else(|_| {
            Err(refused(
                "Unknown",
                format!("{name} panicked; whether it changed anything is not known"),
            ))
        })
    });
    // a call refused for a nameless machine names the chain of what is on
    // it, read on the refusal path alone (UI2-8); a build without the
    // machine calls (a worker) has no machines
    #[cfg(all(feature = "machine", unix))]
    let outcome = outcome.map_err(|refusal| match home(home_path) {
        Ok(home) => layerfs_machine::with_users::nameless_chain(
            &home,
            refusal,
            &layerfs_sandbox::users::MACHINE,
        ),
        Err(_) => refusal,
    });
    // the log keeps the refusing code as it was raised; the caller gets its
    // public one
    log.finish(home_path, &outcome);
    outcome.map_err(refusal::public)
}

/// Logs `refusal` for a call refused before its arguments could be read
/// (a front end's bad input), as dispatch would have.
pub fn refuse_early(
    families: &'static [Family],
    home_path: Option<&Path>,
    name: &str,
    client: Client,
    refusal: SdkRefusal,
) -> Outcome {
    let outcome = Err(refusal);
    Log::start(families, name, client, None).finish(home_path, &outcome);
    outcome.map_err(refusal::public)
}

fn take(args: &mut SdkValue, name: &str) -> Option<SdkValue> {
    let SdkValue::Map(fields) = args else {
        return None;
    };
    let at = fields.iter().position(|(held, _)| held == name)?;
    Some(fields.remove(at).1)
}

/// The `log_tag` argument, taken out of `args`; given but unusable, the
/// call has no tag.
fn take_tag(args: &mut SdkValue) -> Option<Option<String>> {
    Some(match take(args, LOG_TAG)? {
        SdkValue::Text(tag) => layerfs_home::log::calls::tag(&tag),
        _ => None,
    })
}

/// The global option `caller` (#1104), taken out of `args`, else
/// `LAYERFS_CALLER`: 1 to [`layerfs_protocol::daemon::MAXIMUM_CALLER_BYTES`] bytes
/// with no control character. A call without one is refused.
fn take_caller(spec: &Call, args: &mut SdkValue) -> Result<String, SdkRefusal> {
    let invalid = |why: String| refused("InvalidInput", format!("{}: {why}", spec.name()));
    let caller = match take(args, CALLER) {
        None | Some(SdkValue::Null) => std::env::var("LAYERFS_CALLER").ok(),
        Some(SdkValue::Text(caller)) => Some(caller),
        Some(_) => return Err(invalid("`caller` must be text".to_owned())),
    };
    let Some(caller) = caller else {
        return Err(invalid(
            "every call needs a caller: pass --caller <name> or set LAYERFS_CALLER".to_owned(),
        ));
    };
    if !layerfs_protocol::daemon::caller_is_valid(&caller) {
        return Err(invalid(format!(
            "`caller` must be 1 to {} bytes with no control character",
            layerfs_protocol::daemon::MAXIMUM_CALLER_BYTES
        )));
    }
    Ok(caller)
}

/// Whether `args` asks for the long form (`detail: true`), without taking
/// it out: what a front end reads to print a refusal in the form asked.
pub fn asks_detail(args: &SdkValue) -> bool {
    args.get(DETAIL) == Some(&SdkValue::Bool(true))
}

/// The global options `detail` and `with`, taken out of `args` and checked
/// against the entry: `detail` is true or false; `with` is a list of
/// section names (or one text, names joined by `,`), each one the call
/// declares.
fn take_asked(spec: &Call, args: &mut SdkValue) -> Result<Asked, SdkRefusal> {
    let invalid = |why: String| refused("InvalidInput", format!("{}: {why}", spec.name()));
    let detail = match take(args, DETAIL) {
        None | Some(SdkValue::Null) => false,
        Some(SdkValue::Bool(detail)) => detail,
        Some(_) => return Err(invalid("`detail` must be true or false".to_owned())),
    };
    let named = |text: &str| -> Vec<String> {
        let names = text.split(',').map(str::trim);
        names.filter(|n| !n.is_empty()).map(str::to_owned).collect()
    };
    let mut with: Vec<String> = Vec::new();
    match take(args, WITH) {
        None | Some(SdkValue::Null) => {}
        Some(SdkValue::Text(text)) => with = named(&text),
        Some(SdkValue::List(items)) => {
            for item in items {
                match item {
                    SdkValue::Text(text) => with.extend(named(&text)),
                    _ => return Err(invalid("`with` must be a list of section names".to_owned())),
                }
            }
        }
        Some(_) => return Err(invalid("`with` must be a list of section names".to_owned())),
    }
    with.dedup();
    if let Some(unknown) = with.iter().find(|name| spec.section(name).is_none()) {
        let takes: Vec<&str> = spec.with.iter().map(|section| section.name).collect();
        return Err(invalid(match takes.is_empty() {
            true => format!("`with` names `{unknown}`, and this call takes no section"),
            false => format!(
                "`with` names `{unknown}`; this call takes {}",
                takes.join(", ")
            ),
        }));
    }
    Ok(Asked { detail, with })
}

/// One call's log line in the making: started when the call starts.
struct Log<'n> {
    name: &'n str,
    client: Client,
    tag: Option<String>,
    /// The call as the caller asked it, once its arguments were checked.
    argv: Option<Vec<SdkValue>>,
    /// The word and saved version its full result named.
    saved: Vec<(String, SdkValue)>,
    at: i64,
    started: Instant,
    on: bool,
    host_reads: bool,
}

impl<'n> Log<'n> {
    /// A call named `name` writes its line unless the log is off or its
    /// entry in `families` is `quiet`.
    fn start(
        families: &'static [Family],
        name: &'n str,
        client: Client,
        tag: Option<Option<String>>,
    ) -> Self {
        // facts a route noted outside a logged call must not ride into this one
        let _ = layerfs_home::log::calls::take_call_facts();
        let quiet = table::find(families, name).is_some_and(|call| call.quiet);
        let on = layerfs_home::log::calls::enabled() && !quiet;
        let tag = tag.unwrap_or_else(|| {
            std::env::var("LAYERFS_LOGS_TAG")
                .ok()
                .and_then(|tag| layerfs_home::log::calls::tag(&tag))
        });
        Log {
            name,
            client,
            tag,
            argv: None,
            saved: Vec::new(),
            at: layerfs_home::disk::now_ms(),
            started: Instant::now(),
            on,
            host_reads: false,
        }
    }

    /// Appends the line once the call has its outcome; its `argv` is none
    /// for a call refused before its arguments were checked. The facts the
    /// call's route noted are taken either way, so nothing of one call
    /// leaks into the next on this thread.
    fn finish(self, home_path: Option<&Path>, outcome: &Outcome) {
        let facts = layerfs_home::log::calls::take_call_facts();
        if !self.on {
            return;
        }
        let Ok(home) = home(home_path) else {
            return;
        };
        let ms = i64::try_from(self.started.elapsed().as_millis()).unwrap_or(i64::MAX);
        let argv = (self.argv).unwrap_or_else(|| call_log::bare(self.name));
        let line = call_log::line(
            self.at,
            ms,
            self.client.name(),
            argv,
            outcome,
            call_log::Extras {
                saved: self.saved,
                facts: &facts,
                tag: self.tag.as_deref(),
            },
        );
        layerfs_home::log::calls::append(&home, &line);
    }
}

const STOPPABLE: [&str; 7] = [
    "store.move",
    "store.compact",
    "store.upgrade",
    "backup.create",
    "backup.restore",
    "project.init",
    "project.export",
];

const CANCELLABLE: [&str; 10] = [
    "home.doctor",
    "machine.doctor",
    "store.doctor",
    "sandbox.doctor",
    "project.doctor",
    "backup.doctor",
    "workspace.doctor",
    "store.verify",
    "project.verify",
    "backup.test_write",
];

/// Whether call `name` (`family.call`) honors a cooperative stop request at checkpoints.
pub fn is_stoppable(name: &str) -> bool {
    STOPPABLE.contains(&name)
}

/// Whether call `name` (`family.call`) honors a cancellation flag with its own partial/custody answer.
pub fn is_cancellable(name: &str) -> bool {
    CANCELLABLE.contains(&name)
}

#[allow(clippy::too_many_arguments)]
fn scoped(
    families: &'static [Family],
    home_path: Option<&Path>,
    scope: Option<&Scope>,
    name: &str,
    args: SdkValue,
    events: &mut dyn FnMut(SdkValue),
    log: &mut Log<'_>,
    stop: &Stop,
) -> Outcome {
    let spec = table::find(families, name)
        .ok_or_else(|| refused("InvalidInput", format!("no call named `{name}`")))?;
    let mut args = args;
    let asked = take_asked(spec, &mut args)?;
    let caller = take_caller(spec, &mut args)?;
    layerfs_home::log::calls::note_caller(&caller);
    let mut args = SdkValue::Map(arguments::check(spec, args)?);
    // the Workspace and Sandbox the call names, for its log line; the
    // Workspace's id is noted by the route that resolves the handle
    if let Some(workspace) = args.get_text("workspace") {
        // A pasted UNC share is a bearer credential. Keep malformed handles
        // out of both the Workspace field and the reconstructed command line.
        #[cfg(windows)]
        if !workspace
            .strip_prefix("host:")
            .is_some_and(layerfs_home::names::is_workspace_id)
        {
            return Err(refused(
                "InvalidInput",
                "use the host:<id> returned by the Windows mount",
            ));
        }
        layerfs_home::log::calls::note_workspace(workspace);
        if let Some((sandbox, _)) = workspace.split_once(':') {
            layerfs_home::log::calls::note_sandbox(sandbox);
        }
    }
    if spec.name() == "workspace.mount" {
        let sandbox = match args.get_bool("host") {
            true => Some("host"),
            false => args.get_text("sandbox"),
        };
        if let Some(sandbox) = sandbox {
            layerfs_home::log::calls::note_sandbox(sandbox);
        }
    }
    if spec.name().starts_with("sandbox.") {
        if let Some(sandbox) = args.get_text("sandbox") {
            layerfs_home::log::calls::note_sandbox(sandbox);
        }
    }
    // logged as the caller asked, before the scope rewrites the arguments
    log.argv = Some(call_log::argv(spec, &args, &asked, scope));
    if let Some(scope) = scope {
        args = scope.apply(spec, args)?;
    }
    if let SdkValue::Map(fields) = &mut args {
        fields.push((CALLER.to_owned(), SdkValue::Text(caller)));
    }
    let home = home(home_path)?;
    crate::dispatch::guard::platform_policy::check(&home, spec.policy, &args)?;
    if spec.opens {
        let id = layerfs_home::disk::open(&home)?.id;
        // the host machine's folder and `machine/docker/` exist from the
        // first call; checked once per process for each home (R6)
        #[cfg(feature = "machine")]
        layerfs_machine::ensure_built_ins(&home, &id)?;
        #[cfg(not(feature = "machine"))]
        let _ = id;
    }
    if let Some(scope) = scope {
        scope.owns(&home, spec, &args)?;
    }
    layerfs_home::log::trace::step("dispatch");
    if stop.requested() && !STOPPABLE.contains(&name) && !CANCELLABLE.contains(&name) {
        return Err(stopped(None, false, None));
    }
    let mut context =
        Context::with_stop(home, log.tag.clone(), asked.clone(), events, stop.clone());
    #[cfg(windows)]
    let value = (spec.run)(&mut context, &args)?;
    #[cfg(unix)]
    let value =
        layerfs_store::admin::open::cache::with_one_shot(log.client == Client::Cli, || {
            layerfs_store::admin::host_worker::read::with_cli(log.host_reads, || {
                (spec.run)(&mut context, &args)
            })
        })?;
    let value = match scope {
        Some(scope) => scope.answer(spec, value),
        None => value,
    };
    let value = crate::dispatch::answer::keys::snake(value);
    // the line names what the full result said, before a form leaves it out
    log.saved = call_log::saved(spec, &value);
    Ok(match spec.form {
        Some(form) => shape::shape(&spec.name(), form, spec.with, value, &asked),
        None => value,
    })
}

#[cfg(unix)]
/// What a process calls before it exits: closes every Store it holds open
/// with no call running (`close_idle`), so a sqlite Store leaves no
/// write-ahead log behind, and ends its idle Sandbox daemon sessions inside
/// a short bound (layerfs-project#181), so its exit is not a dropped
/// connection in a daemon's log. Answers how many Stores it closed. With
/// `LAYERFS_TRACE_STEP` set its steps are traced as op `close`: `stores`
/// and `sessions`.
pub fn close() -> usize {
    layerfs_home::log::trace::stepped("close", || {
        let closed = layerfs_store::admin::with_users::close_idle(std::time::Duration::ZERO);
        layerfs_home::log::trace::step("stores");
        layerfs_sandbox::lifecycle::registry::end_idle_sessions(
            layerfs_sandbox::lifecycle::registry::SESSION_END,
        );
        layerfs_home::log::trace::step("sessions");
        closed
    })
}

/// This build keeps no Store cache or pooled Unix daemon session.
#[cfg(windows)]
pub fn close() -> usize {
    0
}
