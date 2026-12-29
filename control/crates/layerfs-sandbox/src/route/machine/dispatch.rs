//! The host Sandbox operations `sandbox::family` runs on the Sandbox's
//! machine, here or in its worker (`sandbox.host`): the Sandbox operations
//! (`call`). The Workspace operations and the Workspace status read are
//! `workspace::dispatch`, which passes every other operation here
//! (layerfs-project#106). Both match on the one table of host operations
//! (`host::Call`, R1).
//! The 1.1 `runtime.*` and `backend.*` tables are gone (#536 step 2).
use crate::lifecycle::registry;
use crate::route::machine::{Call, Host, Message};
use layerfs_home::reply::outcome::{refused, Outcome};
use layerfs_protocol::sdk::SdkValue;

/// How long a read here (a Workspace list, the capacity model) waits for a
/// daemon to admit it: a daemon that refuses every control connection is
/// reported with its exact refusal in this time. Operations keep the
/// ordinary admission wait, `pool::ADMISSION_WAIT`.
const READ: std::time::Duration = crate::status::capacity::WAIT;

/// Runs one Sandbox operation once; a Commit `message` is checked for every
/// operation. A forced close unmounts each Workspace with `drain`.
pub fn call(
    host: Host,
    call: Call,
    drain: &dyn crate::lifecycle::serve::WorkspaceDrain,
) -> Outcome {
    checked(&host.message)?;
    match call {
        Call::ListWorkspaces { .. } => {
            let directory = crate::record::discovery::sandbox_dir(&host)?;
            listed(every_daemon(&host, &call, &directory)?, &directory)
        }
        // the operator view of control admission and retained failures
        // (#540): a bounded read model, never a product operation
        Call::Capacity => capacity(&host),
        Call::Create { platform, place } => {
            crate::lifecycle::serve::create(&host, platform.as_deref(), place.as_ref())
        }
        Call::CloseClaim(_) => {
            let directory = crate::record::discovery::sandbox_dir(&host)?;
            let turn = crate::record::discovery::guard(&directory)?;
            unclosing_held(host, call, &turn)
        }
        Call::Close { force, held } => {
            crate::lifecycle::serve::close(&host, force, held.as_deref().unwrap_or_default(), drain)
        }
        _ => Err(refused(
            "UnknownMethod",
            format!("no operation {}", call.op().name()),
        )),
    }
}

/// [`call`] for the Sandbox's own calls that never close it (its start, its
/// reads and a cancel), as a [`crate::route::machine::send::Local`]: a Close through it is
/// refused, since only the control-layer workspace crate's dispatch, which
/// drains the Sandbox's Workspaces, may run one.
pub fn unclosing(host: Host, call: Call) -> Outcome {
    if let Call::Close { .. } = call {
        return Err(refused(
            "UnknownMethod",
            "a Sandbox close runs through the Workspace dispatch",
        ));
    }
    self::call(host, call, &Unclosing)
}

/// [`unclosing`] for a native create whose caller already owns `turn`.
#[doc(hidden)]
pub fn unclosing_held(
    host: Host,
    call: Call,
    turn: &layerfs_store::data::project::record::discovery::Guard,
) -> Outcome {
    checked(&host.message)?;
    match call {
        Call::Create { platform, place } => {
            let directory = crate::record::discovery::sandbox_dir(&host)?;
            crate::lifecycle::serve::create_held(
                &host,
                platform.as_deref(),
                place.as_ref(),
                &directory,
                turn,
            )
        }
        Call::CloseClaim(generation) => {
            let directory = crate::record::discovery::sandbox_dir(&host)?;
            if let Some(old) = crate::record::SandboxRecord::read_in(&directory, host.sandbox()?)? {
                if generation.is_empty()
                    || old.generation() != Some(generation.as_str())
                    || !old.current()
                    || old.retired()
                    || old.id().is_some()
                    || old
                        .daemon()
                        .and_then(crate::record::reopen::unread)
                        .is_some()
                {
                    return Err(refused(
                        "Busy",
                        "the previous Sandbox runtime cannot be identified",
                    ));
                }
            }
            match crate::lifecycle::serve::close_held(
                &host,
                false,
                &[],
                &Unclosing,
                &directory,
                turn,
            ) {
                // A daemon lookup can also say NoSuchSandbox. Only absence
                // of the Sandbox folder under this turn proves it is gone.
                Err(why) if why.code == "NoSuchSandbox" => {
                    if directory
                        .try_exists()
                        .map_err(layerfs_home::reply::outcome::failed)?
                    {
                        return Err(refused(
                            "Busy",
                            format!("the previous runtime may still be running: {}", why.message),
                        ));
                    }
                    Ok(layerfs_home::disk::with_field(
                        why.detail,
                        "kind",
                        SdkValue::text("Closed"),
                    ))
                }
                result => result,
            }
        }
        Call::Close {
            force: true,
            held: None,
        } => {
            let directory = crate::record::discovery::sandbox_dir(&host)?;
            crate::lifecycle::force_remove::close_held(&host, &[], &directory, turn)
        }
        _ => unclosing(host, call),
    }
}

/// No Workspace can reach this drain. Claim cleanup refuses active mounts.
struct Unclosing;

impl crate::lifecycle::serve::WorkspaceDrain for Unclosing {
    fn drain(
        &self,
        _host: &Host,
        _path: &str,
        _turn: &layerfs_store::data::project::record::discovery::Guard,
    ) {
    }
}

/// `sandbox.list_workspaces`: the daemons' read model without its history
/// half, `{ kind, version, workspaces, daemons }` ([`every_daemon`]); the
/// SDK pages and shapes them.
/// Each Workspace gains its `path` (the daemon's `directory`), and the
/// `name` and `created` (when it was mounted) its record in Sandbox folder
/// `directory` gives it, or null; the
/// commands `running` in it, from the exec records of that folder (null
/// when they cannot be read); and its `overlay_bytes`, read by path where
/// this side has the Sandbox's run folder, else null (`crate::status::run_folder`;
/// layerfs-project#178); and its cgroup's `usage` with `usage_reason`,
/// read with them. None asks the daemon, takes a lock or writes.
fn listed(answer: SdkValue, directory: &std::path::Path) -> Outcome {
    let SdkValue::Map(fields) = answer else {
        return Err(refused(
            "Failed",
            "the daemon's Workspace list is not a record",
        ));
    };
    let records = crate::record::discovery::workspaces(directory)?;
    let record_at = |path: Option<&str>| {
        (records.iter())
            .find(|(_, r)| path.is_some() && r.path() == path)
            .map(|(_, r)| r)
    };
    let commands = crate::record::exec::running(directory);
    let running_in = |workspace: Option<&str>| match &commands {
        None => SdkValue::Null,
        Some(commands) => SdkValue::List(
            (commands.iter())
                .filter(|command| Some(command.workspace.as_str()) == workspace)
                .map(|command| command.shown())
                .collect(),
        ),
    };
    let named = |item: SdkValue| {
        let path = item.get("directory").cloned().unwrap_or_default();
        let record = record_at(item.get_text("directory"));
        let name = SdkValue::opt_text(record.and_then(|r| r.name()).map(str::to_owned));
        let created = (record.and_then(|r| r.created())).map_or(SdkValue::Null, SdkValue::Int);
        let running = running_in(item.get_text("workspace"));
        let item = layerfs_home::disk::with_field(item, "path", path);
        let item = layerfs_home::disk::with_field(item, "name", name);
        let item = layerfs_home::disk::with_field(item, "created", created);
        layerfs_home::disk::with_field(item, "running", running)
    };
    let listed = SdkValue::Map(
        fields
            .into_iter()
            .filter(|(name, _)| {
                matches!(name.as_str(), "kind" | "version" | "workspaces" | "daemons")
            })
            .map(|(field, value)| match (field.as_str(), value) {
                ("workspaces", SdkValue::List(items)) => (
                    field,
                    SdkValue::List(items.into_iter().map(named).collect()),
                ),
                (_, value) => (field, value),
            })
            .collect(),
    );
    let read = crate::status::run_folder::read(directory, &listed);
    Ok(crate::status::run_folder::merged(listed, read.as_ref()))
}

/// The Workspace list of every daemon the Sandbox runs (records layout 4),
/// one answer: `kind` `ok`, each daemon's Workspaces in Store order (each
/// with its daemon's `store`), the
/// lists' versions joined (`<store>/<project>=<version>,...`) and
/// `daemons`, one entry per daemon asked: `{ store, workspaces, mounted }`
/// (`workspaces` the K its record names, `mounted` how many Workspaces it
/// listed), for one that did not answer `{ store, workspaces, code,
/// message }` with its refusal, and for a host daemon that ended itself
/// idle (`built_ins::ended`) `{ store, workspaces, ended: true }`, not
/// asked. A daemon lists the Workspaces of one
/// project per request (the request names it), so each daemon is asked
/// once for each project its Workspace records here name; one with none is
/// asked for its capacity model, which names no project, so every daemon
/// is asked. A call naming a Workspace asks only its daemon, for its
/// project. A refusing daemon fails the list only when every daemon asked
/// refused (its first refusal is the answer); a Sandbox with no daemon yet
/// lists none.
fn every_daemon(host: &Host, call: &Call, directory: &std::path::Path) -> Outcome {
    let recorded = crate::record::discovery::workspaces(directory)?;
    let named = |record: &crate::record::WorkspaceRecord| {
        Some((record.store()?.to_owned(), record.project()?.to_owned()))
    };
    let mut asked: std::collections::BTreeMap<String, Vec<String>> = Default::default();
    match call.path() {
        Some(path) => {
            let at = crate::record::discovery::workspace_at(directory, path)?;
            if let Some((store, project)) = at.as_ref().and_then(named) {
                asked.entry(store).or_default().push(project);
            }
        }
        None => {
            for store in crate::record::discovery::daemon_stores(directory)? {
                let mut projects: Vec<String> = (recorded.iter())
                    .filter_map(|(_, record)| named(record))
                    .filter(|(of, _)| *of == store)
                    .map(|(_, project)| project)
                    .collect();
                projects.sort();
                projects.dedup();
                asked.insert(store, projects);
            }
        }
    }
    let mut workspaces = Vec::new();
    let mut versions = Vec::new();
    let mut daemons = Vec::new();
    let mut first_refusal = None;
    let host_environment = crate::record::built_ins::is_host(host.sandbox().unwrap_or(""));
    for (store, projects) in asked {
        let k = (crate::record::discovery::daemon_record(directory, &store)?)
            .and_then(|daemon| daemon.workspaces())
            .map_or(SdkValue::Null, |k| SdkValue::Int(i64::from(k)));
        let mut entry = vec![
            ("store".to_owned(), SdkValue::text(&store)),
            ("workspaces".to_owned(), k),
        ];
        if host_environment && crate::record::built_ins::ended(directory, &store) {
            // a host daemon that ended itself idle: nothing to ask
            entry.push(("ended".to_owned(), SdkValue::Bool(true)));
            daemons.push(SdkValue::Map(entry));
            continue;
        }
        let mut mounted = 0;
        let answered =
            match projects.is_empty() {
                // no record names a project of it: its capacity model, which
                // names none, says whether it answers
                true => registry::daemon_live_within(host, &store, READ)
                    .and_then(|state| crate::status::capacity::lent(&state.controls))
                    .map(drop),
                false => projects.into_iter().try_for_each(|project| {
                    let host = Host {
                        project: project.clone(),
                        ..host.clone()
                    };
                    let answer = daemon_backend(&host, &store, call)?;
                    if let Some(SdkValue::List(items)) = answer.get("workspaces") {
                        mounted += items.len();
                        // each named by its daemon's Store: two daemons number
                        // their namespaces apart
                        let store = SdkValue::text(&store);
                        workspaces.extend((items.iter().cloned()).map(|item| {
                            layerfs_home::disk::with_field(item, "store", store.clone())
                        }));
                    }
                    versions.push(format!(
                        "{store}/{project}={}",
                        answer.get_text("version").unwrap_or("")
                    ));
                    Ok(())
                }),
            };
        match answered {
            Ok(()) => entry.push(("mounted".to_owned(), SdkValue::Int(mounted as i64))),
            Err(refusal) => {
                entry.push(("code".to_owned(), SdkValue::text(&refusal.code)));
                entry.push(("message".to_owned(), SdkValue::text(&refusal.message)));
                first_refusal.get_or_insert(refusal);
            }
        }
        daemons.push(SdkValue::Map(entry));
    }
    let refused_all = (daemons.iter())
        .filter(|daemon| daemon.get("ended").is_none())
        .all(|daemon| daemon.get("code").is_some());
    if let (true, Some(refusal)) = (refused_all, first_refusal) {
        return Err(refusal);
    }
    Ok(SdkValue::map([
        ("kind", SdkValue::text("ok")),
        ("version", SdkValue::text(versions.join(","))),
        ("workspaces", SdkValue::List(workspaces)),
        ("daemons", SdkValue::List(daemons)),
    ]))
}

/// A daemon backend call through the daemon of Store `store` in the named
/// Sandbox: its Workspaces and the read model that lists them. `deploy`
/// only selects how this process dials the daemon, so it is not sent on.
fn daemon_backend(host: &Host, store: &str, call: &Call) -> Outcome {
    // a read: a daemon that refuses connections is reported within the
    // read's bound, not after the ordinary 60 s admission wait (`READ`)
    let state = registry::daemon_live_within(host, store, READ)?;
    if let Some(path) = call.path() {
        crate::record::unmount_guard::check(&state, path)?;
    }
    let op = call.op().name();
    // the daemon's own request (its protocol, `Request::Sdk`) is the host
    // request's one args map. `history: false` asks for its Workspaces
    // alone (layerfs-project#181): `listed` keeps nothing else, so the
    // daemon reads no Branch page, Layer or Commit for it. A daemon from
    // before the option ignores it and answers the whole model.
    let args = match host.to_args(call) {
        SdkValue::Map(fields) => SdkValue::Map(
            fields
                .into_iter()
                .filter(|(name, _)| !matches!(name.as_str(), "sandbox" | "deploy"))
                .chain([("history".to_owned(), SdkValue::Bool(false))])
                .collect(),
        ),
        other => other,
    };
    let answer = crate::route::daemon::channel::operator::call(
        &mut *state.controls.lend_read(READ)?,
        op,
        args,
    );
    answer.map_err(crate::route::daemon::refusal::sdk_error)
}

/// The `backend.daemon.connection_failures` read model (#540) of the
/// Sandbox's first daemon (records layout 4: by Store name): the
/// connection the Workspace list lent from that daemon's pool, under one
/// bound for admission and the exchange (#543). Nothing starts: the caller
/// asks only a daemon this process still reaches; a Sandbox with none is
/// `NotMounted`.
fn capacity(host: &Host) -> Outcome {
    let directory = crate::record::discovery::sandbox_dir(host)?;
    let store = (crate::record::discovery::daemon_stores(&directory)?
        .into_iter()
        .next())
    .ok_or_else(|| {
        refused(
            "NotMounted",
            format!(
                "Sandbox {} runs no daemon yet",
                host.sandbox().unwrap_or("")
            ),
        )
    })?;
    let state = registry::daemon_live_within(host, &store, READ)?;
    crate::status::capacity::lent(&state.controls)
}

/// Refuses an invalid Commit `message` before any effect.
pub fn checked(message: &Message) -> Result<(), layerfs_protocol::sdk::SdkRefusal> {
    match message {
        Message::Absent | Message::Null => Ok(()),
        Message::NotText => Err(refused("InvalidInput", "message must be text")),
        Message::Text(message) => {
            let mut meta = layerfs_history::CommitMeta::new(layerfs_history::CommitVia::Files);
            meta.message = Some(message.clone());
            meta.check()
                .map_err(|error| refused("InvalidInput", error.to_string()))
        }
    }
}
