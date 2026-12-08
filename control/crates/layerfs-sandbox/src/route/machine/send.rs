//! The route of a Sandbox host operation (#535 §6.4): run in this process, or
//! sent to its machine's worker with the records it needs, and run there
//! (`in_worker`); the typed host request both sides build ([`Host`],
//! layerfs-project#108), and spooled output streamed back as events.
use crate::deploy::{self, Side};
use crate::record::SandboxRecord;
use crate::route::machine::{Call, Deploy, Host, Message, Op, Sent, StoreUrl};
use layerfs_home::disk;
use layerfs_home::disk::paths;
use layerfs_home::reply::events::Events;
use layerfs_home::reply::outcome::{failed, refused, Outcome};
use layerfs_machine::route::Unreached;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_store::admin::open::args::PgSelection;
use layerfs_store::admin::record::store::{StoreKind, StoreRecord};
use layerfs_store::admin::route::executor::{self, Executor};
use layerfs_store::admin::route::resolve;
use layerfs_store::backend::postgresql::connect::dialled;
use layerfs_store::data::project::record::project::ProjectRecord;
use std::path::{Path, PathBuf};

type Result<T> = std::result::Result<T, SdkRefusal>;

/// The host Sandbox operations' request for project `<store>/<project>`
/// (records layout 4: none for a create, whose Sandbox is bound to no
/// project; every other names the Store it runs on, `record`), naming
/// Sandbox `sandbox` with `message`, run with the deploy `settings`
/// [`deploy::resolve`] gave; a PostgreSQL Store's `postgresql` is the one
/// the caller resolved and reached ([`reached`]). `root` says whether the
/// request makes its side's run root: one that only asks the daemon
/// ([`Op::asks_daemon_only`]) names it and changes nothing.
fn host_args(
    home: &Path,
    (store, project, record): (&str, &str, Option<&StoreRecord>),
    postgresql: Option<PgSelection>,
    settings: Deploy,
    (sandbox, message): (Option<String>, Message),
    root: RunRoot,
) -> Result<Host> {
    let id = layerfs_home::disk::opened(home)?.id;
    // the host environment (host mode) runs this user's processes on
    // every OS; a Sandbox on Linux runs in namespaces
    let host_mode = sandbox.as_deref() == Some(layerfs_home::names::HOST_ENVIRONMENT);
    let backend = if cfg!(target_os = "macos") || host_mode {
        "process"
    } else {
        "namespaces"
    };
    // the local runtime's root: this user's, traversable (0755), as
    // the runtime requires; one directory per Sandbox beside the
    // image cache it shares
    let local = paths::run_root(home);
    if root == RunRoot::Made {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o755)
            .create(&local)
            .map_err(failed)?;
        std::fs::set_permissions(&local, std::fs::Permissions::from_mode(0o755)).map_err(failed)?;
        // namespaces commands run as another identity: the home's folders
        // above the root must let them pass (a macOS native command does not)
        if backend == "namespaces" {
            disk::traversable(home, &local)?;
        }
    }
    let deploy = Deploy {
        sandbox: Some(backend.to_owned()),
        local_dir: Some(local.display().to_string()),
        container_prefix: Some(layerfs_home::names::provider_prefix(&id)),
        ..settings
    };
    let store_path = match record {
        Some(record) => {
            let kind = record.kind()?;
            Some(store_path(home, store, record, kind).display().to_string())
        }
        None => None,
    };
    Ok(Host {
        home: home.to_path_buf(),
        store: store.to_owned(),
        project: project.to_owned(),
        sandbox,
        store_record: record.cloned(),
        store_path,
        deploy: Some(deploy),
        // a PostgreSQL Store's URL with its password, never written (H §7.4)
        postgresql,
        message,
        started: None,
        reach_hint: None,
        others: Vec::new(),
    })
}

/// The Store `store` a Sandbox's daemon serves, as a target with no
/// project (records layout 4).
fn store_target(home: &Path, store: &str) -> Result<resolve::Target> {
    let record = StoreRecord::read(home, store)?
        .ok_or_else(|| refused("NoSuchStore", format!("no Store named {store}")))?;
    Ok(resolve::Target {
        store: store.to_owned(),
        project: String::new(),
        store_ref: record.store_ref()?.clone(),
        record,
    })
}

/// Whether a host request makes its side's run root ([`host_args`]).
#[derive(Clone, Copy, PartialEq, Eq)]
enum RunRoot {
    /// Made, with its modes set, before the operation runs.
    Made,
    /// Named as it is found: nothing is created or changed.
    AsFound,
}

/// A PostgreSQL Store's `postgresql` argument for a Sandbox on `machine`
/// (#535 §7.4): the record's URL with its login, resolved here in the
/// caller and dialled as it is: a
/// loopback host the machine does not share is refused, nothing is
/// rewritten and no machine is asked (`layerfs_machine::platform::reach`).
/// It travels only in the one request that runs the call and is never
/// written to a record.
/// With it, what a dial from that machine that made no connection adds
/// when the machine does not share this host's loopback and the URL names
/// a host by name (`layerfs_machine::platform::loopback_hint`): a name
/// resolving to a loopback address there fails its one dial, never
/// resolved here to be refused up front. `store.attach` and
/// `store.doctor` build their check's argument here too.
pub fn reached(
    home: &Path,
    machine: &str,
    record: &StoreRecord,
) -> Result<(PgSelection, Option<String>)> {
    dialled(
        home,
        machine,
        record,
        layerfs_store::admin::record::store::url(record)?,
    )?
}

/// The reach check of a PostgreSQL Sandbox's create (#535 §7.4 step 4), on
/// the side that launches it: one session to the server it will dial (this
/// process's held host session for the Store at `key`, #65) reads the
/// LayerFS schema's binding, which must be the Store record's, and finds
/// `project` there. It proves the server is reached and is the same Store;
/// a failure names the machine and the hosts it tried, never the URL, and
/// adds `hint` when no connection was made (not when the server answered,
/// a refused login say). A build without the PostgreSQL engine says so,
/// not that it cannot reach. A project the schema does not hold is
/// `NoSuchProject`.
fn reach_check(
    who: &str,
    (store, key, project): (&StoreRecord, &Path, &str),
    postgresql: &PgSelection,
    hint: Option<&str>,
) -> Result<()> {
    let url = postgresql.url.as_deref().unwrap_or("");
    let host = layerfs_machine::table::postgresql_url::url_hosts(url)
        .map(|hosts| hosts.join(","))
        .unwrap_or_default();
    let reached =
        layerfs_store::backend::postgresql::reader::reach(key, store, postgresql, project)
            .map_err(|refusal| {
                let name = store.name();
                let message = match (refusal.code.as_str(), hint) {
                    ("Unsupported", _) => {
                        return refused(
                            "Unsupported",
                            format!(
                                "{who} cannot check PostgreSQL Store {name}'s server: {}",
                                refusal.message
                            ),
                        )
                    }
                    (_, Some(hint))
                        if layerfs_store::backend::postgresql::open::not_connected(
                            &refusal.message,
                        ) =>
                    {
                        format!("{}; {hint}", refusal.message)
                    }
                    _ => refusal.message,
                };
                refused(
                    "Unavailable",
                    format!(
                        "{who} cannot reach PostgreSQL Store {name}'s server at {host}: {message}"
                    ),
                )
            })?;
    match reached {
        Ok(true) => Ok(()),
        Ok(false) => Err(refused(
            "NoSuchProject",
            format!(
                "no project {project} in the PostgreSQL Store's schema {}",
                postgresql.schema.as_deref().unwrap_or("")
            ),
        )),
        Err(layerfs_store::backend::postgresql::reader::OtherStore) => Err(refused(
            "Unavailable",
            format!(
                "the PostgreSQL server {who} reaches at {host} holds another Store than {}",
                store.name()
            ),
        )),
    }
}

/// The path the open-Store cache keys `store` by: its file, or for a
/// PostgreSQL Store the path [`route`] keys it by, which no file has.
fn store_path(home: &Path, store: &str, record: &StoreRecord, kind: StoreKind) -> PathBuf {
    match kind {
        StoreKind::Postgresql => record.postgresql_key(home, store),
        StoreKind::Sqlite => paths::store_file(home, store),
    }
}

/// How the side that runs a host operation runs it in its own process:
/// `sandbox::dispatch::call` for the Sandbox calls, `workspace::dispatch::call`
/// for the Workspace calls and a worker's requests (layerfs-project#106).
pub type Local = fn(Host, Call) -> Outcome;

/// One host operation as its caller asks it: the operation with its
/// fields, its Commit message, and the image a `sandbox.create` names.
pub struct Asked {
    /// The operation and its fields.
    pub call: Call,
    /// Its Commit message (exec and Commit send one).
    pub message: Message,
    /// The image `sandbox.create` names (a digest, Docker Id or Docker
    /// reference); every other call runs the Sandbox's own.
    pub image: Option<String>,
    /// `sandbox.create`'s `start` progress event, `(done, total)`: sent once
    /// the image is on the machine, just before the Sandbox starts, so the
    /// image phases come first (V19-8).
    pub start: Option<(i64, i64)>,
    /// The project a mount names, `<store>/<project>` (records layout 4):
    /// the Store it runs on. Every other call runs on its Sandbox's
    /// daemons' Stores.
    pub project: Option<String>,
    /// The project a folder-scoped Workspace call's Workspace must be of,
    /// `<store>/<project>` (records layout 4, D4): a worker, which keeps
    /// that Workspace's record, checks it before any effect ([`in_worker`]).
    pub scope: Option<String>,
}

impl From<Call> for Asked {
    fn from(call: Call) -> Self {
        Self {
            call,
            message: Message::Absent,
            image: None,
            start: None,
            project: None,
            scope: None,
        }
    }
}

/// Runs host Sandbox operation `asked` for Sandbox `record` on its machine,
/// refused `Unavailable` naming `layerfs machine start` when it is down.
pub fn on_machine(
    home: &Path,
    events: &mut Events<'_>,
    record: &SandboxRecord,
    asked: impl Into<Asked>,
    local: Local,
) -> Outcome {
    reach(home, events, record, asked, local).unwrap_or_else(|Unreached(refusal)| Err(refusal))
}

/// [`on_machine`], answering [`Unreached`] when the machine's worker was
/// not reached and nothing was sent (nothing starts it, #535 D11).
pub fn reach(
    home: &Path,
    events: &mut Events<'_>,
    record: &SandboxRecord,
    asked: impl Into<Asked>,
    local: Local,
) -> std::result::Result<Outcome, Unreached> {
    let mut unreached = None;
    let asked = asked.into();
    let op = asked.call.op();
    // a mount that may start a PostgreSQL Store's daemon proves the machine
    // reached its Store once it is answered (records layout 4)
    let started_store = match &asked.call {
        Call::Mount { .. } => asked
            .project
            .as_deref()
            .and_then(|p| p.split_once('/'))
            .map(|(s, _)| s.to_owned()),
        _ => None,
    };
    let create = started_store.is_some();
    let outcome = host_op(home, events, record, asked, local, &mut unreached);
    // the mount intents a close's side could not end for want of a
    // PostgreSQL Store URL it can dial are ended here, where PostgreSQL
    // Store calls run, with this process's own URL
    let outcome = match (op, outcome) {
        (Op::SandboxClose, Ok(answer)) => Ok(crate::lifecycle::mount_intents::end_handed(
            home, record, answer,
        )),
        (_, outcome) => outcome,
    };
    // a PostgreSQL Sandbox made on a machine proves the machine reached its
    // Store (spec v23 V23-2): recorded here, after the reply, best effort;
    // a sqlite Store's record is left alone
    if let (true, Ok(_), Some(store)) = (create, &outcome, started_store.as_deref()) {
        let reached = layerfs_store::admin::status::observed::Reach::reached();
        layerfs_store::admin::status::observed::record(
            home,
            store,
            Some(record.machine()),
            &reached,
        );
    }
    match unreached {
        Some(unreached) => Err(unreached),
        None => Ok(outcome),
    }
}

/// [`reach`]'s operation; a request that was not sent leaves its
/// [`Unreached`] in `unreached`.
fn host_op(
    home: &Path,
    events: &mut Events<'_>,
    record: &SandboxRecord,
    asked: Asked,
    local: Local,
    unreached: &mut Option<Unreached>,
) -> Outcome {
    let home = home.to_path_buf();
    let machine = record.machine();
    if let Some(machine) = layerfs_machine::record::machine::MachineRecord::read(&home, machine)? {
        machine.not_held()?;
    }
    let Asked {
        call,
        message,
        image,
        start,
        project,
        scope,
    } = asked;
    // the Store it runs on (records layout 4): a mount's project's; a
    // create's none; every other the first of the Sandbox's daemons', the
    // others carried beside it ([`Host::select`] picks a Workspace's)
    let stores = record.stores();
    let target = match (&call, project.as_deref()) {
        (Call::Mount { .. }, Some(project)) => {
            let target = resolve::target(&home, project)?;
            if matches!(
                layerfs_store::data::project::record::settle::settle_project(
                    &home,
                    &target.store,
                    &target.project,
                )?,
                layerfs_store::data::project::record::settle::SettleOutcome::RemovedEntry
            ) {
                return Err(refused(
                    "NoSuchProject",
                    format!("no project {}/{}", target.store, target.project),
                ));
            }
            Some(target)
        }
        (Call::Create { .. }, _) => None,
        _ => stores
            .first()
            .map(|store| store_target(&home, store))
            .transpose()?,
    };
    let op = call.op();
    // the Sandbox's name is its identity on every machine
    let sandbox = Some(record.name().to_owned());
    // the call's image (sandbox.create) else the Sandbox's own travels in
    // the deploy settings, never as a top-level argument. A native host
    // Sandbox records `local`, which is a runtime marker, not an image.
    let image = match image {
        Some(text) => Some(text),
        _ => record
            .image()
            .filter(|image| op != Op::SandboxCreate && crate::image::cache::digest(image))
            .map(str::to_owned),
    };
    // a PostgreSQL Store's URL is resolved (and a URL the machine cannot
    // dial refused) only for an operation that dials it. A close runs
    // without a URL the machine cannot dial, so such a Sandbox can still
    // be read and removed: its side hands back the mount intents it then
    // cannot end, and `reach` ends them here. Any other reason the URL
    // cannot be made (a missing saved login, say) refuses the close, a
    // forced one too
    let resolved = |target: &resolve::Target| -> Result<(Option<PgSelection>, Option<String>)> {
        Ok(match (target.store_ref.kind(), op.store_url()) {
            (StoreKind::Postgresql, StoreUrl::Dialled) => {
                let (value, hint) = reached(&home, machine, &target.record)?;
                (Some(value), hint)
            }
            (StoreKind::Postgresql, StoreUrl::Cleanup) => {
                let url = layerfs_store::admin::record::store::url(&target.record)?;
                match dialled(&home, machine, &target.record, url)? {
                    Ok((value, hint)) => (Some(value), hint),
                    Err(_cannot_dial) => (None, None),
                }
            }
            _ => (None, None),
        })
    };
    let (postgresql, hint) = match &target {
        Some(target) => resolved(target)?,
        None => (None, None),
    };
    // the Sandbox's other daemons' Stores, each with its server when the
    // operation dials it (D3)
    let mut others = Vec::new();
    for store in &stores {
        if target.as_ref().is_some_and(|target| &target.store == store) {
            continue;
        }
        let other = store_target(&home, store)?;
        let (postgresql, _) = resolved(&other)?;
        others.push((other.store, other.record, postgresql));
    }
    // a mount whose Store's daemon has not started yet starts it: a
    // PostgreSQL Store's is checked to reach its server first
    let starts = matches!(call, Call::Mount { .. })
        && target.as_ref().is_some_and(|target| {
            record
                .daemon_of(&target.store)
                .is_none_or(|entry| entry.is_starting())
        });
    // a Sandbox's host operations run where its machine runs them, for
    // either Store kind (#535 §7.4)
    let mut executor = executor::on_machine(&home, machine)?;
    // the image a create names: none on macOS native (R0), else resolved
    // and copied to the machine when it does not hold it yet (R1). A copy's
    // lock is held until this call returns, by when the Sandbox is built on
    // the image (its recorded lower layer), so a `machine prune --unused`
    // in between leaves the image it just copied
    let (image, _copied) = match (op, image) {
        (Op::SandboxCreate, Some(_)) if crate::image::list::host_mode(&executor) => {
            return Err(crate::image::list::host_only(machine))
        }
        (Op::SandboxCreate, Some(named)) => {
            let archive = deploy::choose(&home, machine, None)?.archive;
            let docker = crate::image::copy::docker::Docker::of(&home)?;
            let mut target = match &mut executor {
                Executor::Local => crate::image::copy::load::Target::local(&home, machine),
                Executor::Worker(worker) => {
                    crate::image::copy::load::Target::worker(&home, machine, worker)
                }
            };
            let (loaded, lock) = crate::image::copy::load::load_held(
                &docker,
                events,
                &mut target,
                archive.as_deref(),
                &named,
            )?;
            (Some(loaded.id), lock)
        }
        (_, image) => (image, None),
    };
    if let Some((done, total)) = start {
        events.phase("start", Some(done), Some(total), Vec::new());
    }
    if op == Op::SandboxCreate && events.stopped() {
        return Err(layerfs_home::reply::outcome::stopped(
            Some("start"),
            false,
            Some(machine),
        ));
    }
    // what the machine's record chooses; the side that runs the call
    // resolves the rest
    let choice = deploy::choose(&home, machine, image.as_deref())?;
    match executor {
        Executor::Local => {
            // before a daemon starts on `native`, what earlier starts and
            // removals left in its run root goes (spec v20)
            if op == Op::SandboxCreate {
                crate::record::sweep::run_root(&home);
            }
            if let (Some(target), Some(postgresql), true) = (&target, &postgresql, starts) {
                let key = store_path(
                    &home,
                    &target.store,
                    &target.record,
                    target.store_ref.kind(),
                );
                reach_check(
                    &format!("machine {machine}"),
                    (&target.record, &key, &target.project),
                    postgresql,
                    hint.as_deref(),
                )?;
            }
            let how = deploy::resolve(&Side::Home(&home), &choice)?;
            let named = |target: &Option<resolve::Target>| match target {
                Some(target) => (target.store.clone(), target.project.clone()),
                None => (String::new(), String::new()),
            };
            let (store, project) = named(&target);
            let others = (others.into_iter())
                .filter_map(|(store, _, postgresql)| Some((store, postgresql?)))
                .collect();
            // `sandbox.get`'s reads ask only the Sandbox's daemon
            // (layerfs-project#181): no run root is made, no Store lease
            // taken and no Store opened, so a polled get never holds the
            // Store; the daemon needs no PostgreSQL selection for them
            if op.asks_daemon_only() {
                let host = host_args(
                    &home,
                    (&store, &project, target.as_ref().map(|t| &t.record)),
                    None,
                    how,
                    (sandbox, message),
                    RunRoot::AsFound,
                )?;
                return local(Host { others, ..host }, call);
            }
            let host = Host {
                reach_hint: hint,
                others,
                ..host_args(
                    &home,
                    (&store, &project, target.as_ref().map(|t| &t.record)),
                    postgresql,
                    how,
                    (sandbox, message),
                    RunRoot::Made,
                )?
            };
            // the host code reads the project's Branches through its open
            // Store, which this process leases. A PostgreSQL Store opens no
            // Store service (#65): the lease covers this call, and a read
            // (a mount's reach check, a status's head) runs on the
            // process's one held read session, opened when one is needed;
            // exec, Commit, unmount and close open nothing. A create runs
            // on no Store. A sqlite Store of an older format, which this
            // build does not open, does not stop an unmount ([`opened_for`]):
            // the lease alone covers it then. A close here keeps the
            // refusal, with its forced fix (a worker's close goes on).
            let (_lease, opened) = match &target {
                None => (None, None),
                Some(target) => {
                    let lease = layerfs_store::admin::open::lease::hold(&home, &target.store)?;
                    match target.store_ref.kind() == StoreKind::Postgresql {
                        true => (Some(lease), None),
                        false => {
                            let held = layerfs_store::admin::open::cache::hold(
                                &host.open_args(),
                                Some(lease),
                            );
                            let opened = match op {
                                Op::Unmount => opened_for(op, held)?,
                                _ => Some(held?),
                            };
                            match opened {
                                Some(path) => (None, Some(path)),
                                None => (
                                    Some(layerfs_store::admin::open::lease::hold(
                                        &home,
                                        &target.store,
                                    )?),
                                    None,
                                ),
                            }
                        }
                    }
                }
            };
            if op == Op::Status {
                return local(host, call);
            }
            let out = match op {
                Op::SandboxCreate => events.run_alive("start", || local(host, call))??,
                Op::SandboxClose => events.run_alive("stop", || local(host, call))??,
                _ => local(host, call)?,
            };
            let out = drain(out, &mut |event| events.event(event));
            closed(op, opened.as_deref(), &out);
            if let (Op::SandboxCreate, Ok(out)) = (op, &out) {
                touched(&Side::Home(&home), &choice, out);
            }
            out
        }
        Executor::Worker(mut worker) => {
            // the guest runs the same call on its own native machine, with
            // the records it needs sent along
            let (store, project, store_record) = match &target {
                Some(target) => (
                    target.store.clone(),
                    target.project.clone(),
                    target.record.clone(),
                ),
                None => (
                    String::new(),
                    String::new(),
                    StoreRecord::from_record("", SdkValue::Null),
                ),
            };
            let project_record = match project.is_empty() {
                true => None,
                false => ProjectRecord::read(&home, &store, &project)?,
            }
            .unwrap_or_else(|| ProjectRecord::from_record(&store, &project, SdkValue::Null));
            let sent = Sent {
                call,
                message,
                sandbox,
                store,
                project,
                store_record,
                project_record,
                choice,
                machine: postgresql.as_ref().map(|_| machine.to_owned()),
                reach_hint: postgresql.as_ref().and(hint),
                postgresql,
                others,
                scope,
            };
            let request = crate::route::machine::encode(&sent)?;
            let attempt = match op {
                Op::SandboxCreate | Op::SandboxClose => {
                    let phase = if op == Op::SandboxCreate {
                        "start"
                    } else {
                        "stop"
                    };
                    events
                        .run_phased(Some(phase), |sender| {
                            worker.attempt("sandbox.host", request, &mut |event| {
                                let _ = sender
                                    .send(layerfs_home::reply::events::PhaseUpdate::Event(event));
                            })
                        })
                        .unwrap_or_else(|refusal| Err(Unreached(refusal)))
                }
                _ => worker.attempt("sandbox.host", request, &mut |event| events.event(event)),
            };
            match attempt {
                Ok(outcome) => outcome,
                Err(Unreached(refusal)) => {
                    *unreached = Some(Unreached(refusal.clone()));
                    Err(refusal)
                }
            }
        }
    }
}

/// Whether the Workspace `call` names in Sandbox `sandbox` under `root` is
/// of project `scope` (`<store>/<project>`), as its record says: refused
/// `out of scope: workspace` otherwise, a Workspace with no record here
/// included.
fn in_scope(root: &Path, sandbox: Option<&str>, call: &Call, scope: &str) -> Result<()> {
    let out = || refused("InvalidInput", "out of scope: workspace");
    let (Some(sandbox), Some(path)) = (sandbox, call.path()) else {
        return Err(out());
    };
    let name = layerfs_home::names::SandboxName::parse(sandbox)?;
    let directory = paths::sandbox_dir(root, &name);
    match crate::record::discovery::workspace_at(&directory, path)? {
        Some(found) if found.qualified().as_deref() == Some(scope) => Ok(()),
        _ => Err(out()),
    }
}

/// Runs a Sandbox host operation in a worker for its caller (`sandbox.host`,
/// decoded by [`crate::route::machine::decode`]): the caller sends the Store's and
/// project's records; the worker keeps a thin record of the Store (#536 §6)
/// and the project's record under its root, with the Store on this
/// machine's own `native`. An operation that only asks the daemon
/// ([`Op::asks_daemon_only`]) returns before the records and the Store open.
pub fn in_worker(
    root: &Path,
    sent: Sent,
    events: &mut dyn FnMut(SdkValue),
    runner: Local,
) -> Outcome {
    let Sent {
        call,
        message,
        sandbox,
        store,
        project,
        store_record,
        project_record,
        choice,
        postgresql,
        machine,
        reach_hint,
        others,
        scope,
    } = sent;
    // a folder-scoped call's Workspace is checked here, where its record
    // is, before anything is written or asked (D4)
    if let Some(scope) = scope.as_deref() {
        in_scope(root, sandbox.as_deref(), &call, scope)?;
    }
    let op = call.op();
    let (store, project) = (store.as_str(), project.as_str());
    // records layout 4: a create runs on no Store, and a call on a Sandbox
    // with no daemon yet on none
    let named = !store.is_empty();
    if named {
        layerfs_home::names::StoreName::parse(store)?;
    }
    if !project.is_empty() {
        layerfs_home::names::ProjectName::parse(project)?;
    }
    let on_host = |record: StoreRecord| {
        record.with("machine", SdkValue::text(layerfs_home::names::HOST_MACHINE))
    };
    let record = named.then(|| on_host(store_record));
    let kind = record.as_ref().map(StoreRecord::kind).transpose()?;
    let selections = (others.iter())
        .filter_map(|(store, _, postgresql)| Some((store.clone(), postgresql.clone()?)))
        .collect::<Vec<_>>();
    // `sandbox.get`'s reads ask only the Sandbox's daemon
    // (layerfs-project#181): this side writes neither record, makes no run
    // root and opens no Store for them; the records a create wrote stay as
    // they are
    if op.asks_daemon_only() {
        let how = deploy::resolve(&Side::Worker(root), &choice)?;
        let host = host_args(
            root,
            (store, project, record.as_ref()),
            None,
            how,
            (sandbox, message),
            RunRoot::AsFound,
        )?;
        layerfs_home::log::trace::step("host_args");
        return runner(
            Host {
                others: selections,
                ..host
            },
            call,
        );
    }
    // before a Sandbox starts on this machine, what earlier starts and
    // removals left in its run root goes (spec v20)
    if op == Op::SandboxCreate {
        crate::record::sweep::run_root(root);
    }
    // each Store's thin record, written only when it changed (#535 R5):
    // most calls find it as it is
    let thin_records = (record
        .iter()
        .map(|record| (store.to_owned(), record.clone())))
    .chain(
        others
            .into_iter()
            .map(|(store, record, _)| (store, on_host(record))),
    );
    for (name, sent) in thin_records {
        layerfs_home::names::StoreName::parse(&name)?;
        let thin = StoreRecord::from_record(
            &name,
            SdkValue::map([
                ("v", SdkValue::Int(1)),
                ("name", SdkValue::text(&name)),
                ("kind", SdkValue::text(sent.kind()?.as_str())),
            ]),
        );
        let local = StoreRecord::read(root, &name)?;
        if local.as_ref().map(StoreRecord::to_record) != Some(thin.to_record()) {
            thin.write(root)?;
        }
    }
    // the caller's record replaces one left by a project of the same name
    // that was removed and made again (its `created` differs); one this
    // side's own Init wrote (its manifest, no `created`: Init through the
    // worker, H11a) takes the caller's fields and keeps its manifest
    if named && !project.is_empty() {
        let sent = project_record;
        match ProjectRecord::read(root, store, project)? {
            None => sent.write(root)?,
            Some(local) if sent.created().is_none() || local.created() == sent.created() => {}
            Some(local) if local.created().is_none() => local.with_fields_of(&sent).write(root)?,
            Some(_) => sent.write(root)?,
        }
    }
    layerfs_home::log::trace::step("records");
    let how = deploy::resolve(&Side::Worker(root), &choice)?;
    let pg = kind == Some(StoreKind::Postgresql);
    // the operations that dial a PostgreSQL Store's URL carry it; the
    // others carry none, or one for a close's cleanup ([`Op::store_url`])
    if pg && op.store_url() == StoreUrl::Dialled && postgresql.is_none() {
        return Err(refused(
            "InvalidInput",
            "a PostgreSQL Sandbox call carries its server's resolved postgresql value",
        ));
    }
    let postgresql = postgresql.filter(|_| pg);
    // a mount that starts its Store's daemon here checks it reaches its
    // server first
    if let (Some(record), Some(postgresql), Op::Mount) = (&record, &postgresql, op) {
        let folder = paths::sandbox_dir(root, sandbox.as_deref().unwrap_or_default());
        if crate::record::discovery::daemon_record(&folder, store)?.is_none() {
            let who = match &machine {
                Some(machine) => format!("machine {machine}"),
                None => "the worker's machine".to_owned(),
            };
            let key = store_path(root, store, record, StoreKind::Postgresql);
            reach_check(
                &who,
                (record, &key, project),
                postgresql,
                reach_hint.as_deref(),
            )?;
        }
    }
    let held = pg || !named;
    let host = Host {
        reach_hint,
        others: selections,
        ..host_args(
            root,
            (store, project, record.as_ref()),
            postgresql,
            how,
            (sandbox, message),
            RunRoot::Made,
        )?
    };
    layerfs_home::log::trace::step("host_args");
    // a PostgreSQL Store opens no Store service here (#65); its reads run
    // on the held read session
    let opened = match held {
        true => None,
        false => opened_for(
            op,
            layerfs_store::admin::open::cache::hold(&host.open_args(), None),
        )?,
    };
    layerfs_home::log::trace::step("store_open");
    if op == Op::Status {
        return runner(host, call);
    }
    let out = match &call {
        // a command whose record its caller keeps: its start goes back to
        // that caller as an event while it runs
        Call::Exec {
            workspace: Some(_), ..
        } => reporting(host, call, runner, events),
        _ => runner(host, call),
    };
    let out = drain(out?, events);
    closed(op, opened.as_deref(), &out);
    let out = out?;
    if op == Op::SandboxCreate {
        touched(&Side::Worker(root), &choice, &out);
    }
    Ok(out)
}

/// Marks the image a Sandbox was just created from as used (its sidecar's
/// `last_used`). A sidecar that cannot be written does not fail the create.
fn touched(side: &Side<'_>, choice: &deploy::Choice, out: &SdkValue) {
    if let Some(image) = out.get_text("image") {
        let _ = crate::image::cache::touch(side, choice.archive.as_deref(), image);
    }
}

/// Runs `call` (an exec whose record its caller keeps) with `runner` on a
/// thread of its own, passing each event its exec sends through `started`
/// to `events` as it comes, until it returns. The wait for events ends when
/// the runner does: nothing here times it.
fn reporting(
    mut host: Host,
    call: Call,
    runner: Local,
    events: &mut dyn FnMut(SdkValue),
) -> Outcome {
    let (sender, received) = std::sync::mpsc::channel();
    host.started = Some(sender.clone());
    // the runner serves the same request: it keeps the home id the request
    // carried (`disk::guest`), which is this thread's
    let home_id = layerfs_home::disk::guest::current_id();
    std::thread::scope(|scope| {
        let ran = std::thread::Builder::new()
            .name("layerfs-exec-report".into())
            .spawn_scoped(scope, move || {
                let _home = layerfs_home::disk::guest::sent(home_id.as_deref());
                // its end is told even when the runner panics
                let _ended = Ended(sender);
                runner(host, call)
            })
            // both senders went with the closure, so nothing is received
            // and the runner never ran
            .map_err(|error| {
                refused(
                    "Unavailable",
                    format!("the exec could not start: its thread did not start ({error})"),
                )
            })?;
        while let Ok(event) = received.recv() {
            if event == SdkValue::Null {
                break;
            }
            events(event);
        }
        ran.join()
            .unwrap_or_else(|_| Err(refused("Failed", "the exec stopped before it answered")))
    })
}

/// Tells [`reporting`] that its runner ended, when dropped.
struct Ended(std::sync::mpsc::Sender<SdkValue>);

impl Drop for Ended {
    fn drop(&mut self) {
        let _ = self.0.send(SdkValue::Null);
    }
}

/// A closed Sandbox's sqlite Store, held open here at `opened`: its log is
/// checkpointed and truncated before the close is answered (#86).
/// The Store a call holds open while it runs, from its attempted open
/// `held`. A close and an unmount need none: a Store of an older schema
/// version (#776), which this build does not open, does not stop them. A
/// worker's close names each mount intent it cannot end there in its
/// `left`; an unmount asks only the Workspace's daemon, and one whose
/// daemon is gone is forgotten from records alone
/// (`discovery::forget_orphan`), so `store upgrade` is not needed first.
/// Every other call keeps the refusal. The home side asks this for an
/// unmount alone: a close there keeps `OldStore`, with its forced fix.
pub fn opened_for(op: Op, held: Result<PathBuf>) -> Result<Option<PathBuf>> {
    match held {
        Ok(path) => Ok(Some(path)),
        Err(refusal)
            if matches!(op, Op::SandboxClose | Op::Unmount)
                && layerfs_store::admin::status::state::outdated_status(&refusal).is_some() =>
        {
            Ok(None)
        }
        Err(refusal) => Err(refusal),
    }
}

fn closed(op: Op, opened: Option<&Path>, out: &Outcome) {
    if let (Some(path), Op::SandboxClose, true) = (opened, op, out.is_ok()) {
        let _ = layerfs_store::admin::open::checkpoint::released(path);
    }
}

/// An exec result whose output the host spooled (a stream over 1 MiB):
/// each spooled stream goes to the caller as output events (`{ stream,
/// bytes }`), one page at a time and in order, then the spool is closed.
/// The reply keeps the stream null with its byte count and says
/// `streamed`; the CLI's `--stream` and the front ends' sinks receive it.
/// Any other result passes through.
fn drain(out: SdkValue, emit: &mut dyn FnMut(SdkValue)) -> Outcome {
    let Some(id) = out.get_text("output").map(str::to_owned) else {
        return Ok(out);
    };
    let mut buffer = vec![0u8; crate::exec::output::INLINE];
    let sent = (|| {
        for (stream, size) in [("stdout", "stdoutBytes"), ("stderr", "stderrBytes")] {
            if !matches!(out.get(stream), Some(SdkValue::Null)) || out.get_int(size) == Some(0) {
                continue;
            }
            let mut offset = 0u64;
            loop {
                let (length, end) = crate::exec::output::page(&id, stream, offset, &mut buffer)?;
                if length > 0 {
                    emit(SdkValue::map([
                        ("stream", SdkValue::text(stream)),
                        ("bytes", SdkValue::Bytes(buffer[..length].to_vec())),
                    ]));
                }
                offset += length as u64;
                if end || length == 0 {
                    break;
                }
            }
        }
        Ok::<(), SdkRefusal>(())
    })();
    crate::exec::output::release(&id)?;
    sent?;
    let out = match out {
        SdkValue::Map(fields) => {
            SdkValue::Map(fields.into_iter().filter(|(n, _)| n != "output").collect())
        }
        other => other,
    };
    Ok(disk::with_field(out, "streamed", SdkValue::Bool(true)))
}
