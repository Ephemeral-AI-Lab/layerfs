//! Workspace calls (#373), records layout 4.
//! `workspace.mount(project, branch, { sandbox })` mounts the new Workspace
//! in the running Sandbox the call names, and nowhere else: a mount never
//! starts a Sandbox; it starts the daemon of its project's Store there when
//! none runs (`route::place`, D3), and `sandbox.create` is the only start
//! of a Sandbox. A Workspace is `{ sandbox, path }` and names its project
//! and Store; status, Commit and unmount go to its Store's daemon in its
//! Sandbox ([`on_workspace`]). Nothing is retried: a refused or failed step
//! is the call's answer. Each Workspace is recorded in its Sandbox's
//! folder, `workspace/<id>.json`, with the name its mount gave it, if any
//! (unique in the Sandbox across its daemons; the other calls take it in
//! place of the path, [`by_name`]).
use super::values;
use layerfs_history::WorkspaceId;
use layerfs_home::names::WorkspaceName;
use layerfs_home::record::token::random;
use layerfs_home::reply::outcome::shell_word;
use layerfs_home::reply::outcome::{failed, with_next, Outcome};
use layerfs_home::reply::values::required;
use layerfs_protocol::daemon::CommitControl;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_sandbox::internal::workspace;
use layerfs_sandbox::lifecycle::mount_intents::Bound;
use layerfs_sandbox::lifecycle::registry::sandbox;
use layerfs_sandbox::lifecycle::serve::WORKSPACES;
use layerfs_sandbox::record::{discovery, DaemonRecord, WorkspaceRecord};
use layerfs_sandbox::route::daemon::refusal;
use layerfs_sandbox::route::machine::Host;
use layerfs_sandbox::route::place::PLACED;
use layerfs_sandbox::OperationCause;
pub use unmount::unmount;
pub(crate) use unmount::unmount_held;

#[path = "unmount.rs"]
mod unmount;

/// A mount's `NoSuchSandbox`: `refusal` (its detail kept) with the next
/// step in its message, which agents read.
fn no_sandbox(mut refusal: SdkRefusal) -> SdkRefusal {
    refusal.message.push_str(
        ". Create a Sandbox with `layerfs sandbox create <sandbox>` and mount there: `layerfs workspace mount <project> <branch> --sandbox <sandbox>`",
    );
    refusal
}

/// The request on the Store and project of the Workspace whose record is
/// `record`, in the Sandbox `host` names (records layout 4: each
/// Workspace's calls go to its Store's daemon): `host` itself when no
/// Workspace record there names it, so the call's own refusal answers.
pub fn on_workspace(host: &Host, record: Option<&WorkspaceRecord>) -> Result<Host, SdkRefusal> {
    match record {
        Some(record) => host.select(
            record.store().unwrap_or(&host.store),
            record.project().unwrap_or_default(),
        ),
        None => Ok(host.clone()),
    }
}

/// The request on the daemon of the Workspace at `path`, and its `record`
/// there: `NotMounted` with none. Its Store is only named, neither read nor
/// needed ([`own_store`]).
pub fn on_daemon<'a>(
    host: &Host,
    path: Option<&str>,
    record: Option<&'a WorkspaceRecord>,
) -> Result<(Host, &'a WorkspaceRecord), SdkRefusal> {
    let path = required(path, "path")?;
    let Some(record) = record else {
        // a Sandbox that is gone says so first
        layerfs_sandbox::lifecycle::registry::environment(host)?;
        return Err(layerfs_home::reply::outcome::refused(
            "NotMounted",
            format!("{}:{path} is not mounted", host.sandbox()?),
        ));
    };
    let mut host = host.clone();
    host.store = required(record.store(), "store")?.to_owned();
    host.project = record.project().unwrap_or_default().to_owned();
    Ok((host, record))
}

/// What opens the one Store `host` names, for the two reads made here: a
/// status's Branch head and a Commit id prefix. Its record, and the server
/// of a PostgreSQL one, are the ones sent along, else this side's own.
fn own_store(host: &Host) -> Result<layerfs_store::admin::open::args::OpenArgs, SdkRefusal> {
    // this host names the Store alone: read what its record says
    let unread = Host {
        store: String::new(),
        ..host.clone()
    };
    let mut own = unread.select(&host.store, &host.project)?;
    let record = own
        .store_record
        .as_ref()
        .filter(|record| matches!(record.kind(), Ok(layerfs_protocol::StoreKind::Postgresql)));
    if let (None, Some(record)) = (&own.postgresql, record) {
        let machine = layerfs_home::names::HOST_MACHINE;
        let reached = layerfs_sandbox::route::machine::send::reached(&own.home, machine, record)?;
        own.postgresql = Some(reached.0);
    }
    Ok(own.open_args())
}

/// A refusal of a mount after its placement: its detail says a daemon of
/// its Store runs in the Sandbox (`daemon: true`), which the caller records
/// as started (D6), and that it dials what this mount carried ([`PLACED`]).
fn placed(refusal: SdkRefusal) -> SdkRefusal {
    use layerfs_home::disk::with_field;
    let detail = with_field(refusal.detail, "daemon", SdkValue::Bool(true));
    SdkRefusal {
        detail: with_field(detail, PLACED, SdkValue::Bool(true)),
        ..refusal
    }
}

/// `workspace.mount(project, branch, { sandbox, name, writeback, force })`: a new
/// Workspace of `branch` of the call's project (`host.project` in
/// `host.store`) in Sandbox `sandbox`, which must be running; its
/// `sandbox`, `path`, `name`, `image`, `platform` and `runtime`. The daemon
/// of the project's Store in that Sandbox is placed first
/// (`layerfs_sandbox::route::place`: started there, holding at most
/// `workspaces` (K, default [`WORKSPACES`]), when none runs). Refused
/// `NoSuchSandbox` (no such Sandbox, or it ended), `Exists` (a Workspace of
/// that name is mounted in the Sandbox, by any daemon) and `Capacity` (the
/// Store's daemon holds K), each naming the calls to make instead. Only the
/// Sandbox's own guard is taken; its record and count are checked under it.
/// The daemon finds the Branch by its project's name on its own Store
/// reader (#64): this process reads no Store, and a missing project or
/// Branch is the daemon's `NoSuchProject` or `NoSuchBranch`. `writeback`
/// asks the daemon for the kernel's writeback cache, and `allow_other`
/// (#1207) for a host mount other identities enter; its `Unsupported`
/// refusal of either is the call's answer. The daemon undoes a mount it
/// definitely refuses before it answers. One it could not undo, or whose
/// outcome is not known, keeps its record, and the refusal names that
/// Workspace (`mount_failure`). `force` lets the placement end a daemon
/// that gave no answer in time (one-root §3.4a), one started with another
/// address or login of its PostgreSQL Store (#1277), or a host daemon of
/// another build that serves Workspaces, closing them (§3.4). A refusal
/// after the placement says a daemon runs (`daemon: true`) and that it
/// dials what this mount carried (`placed: true`). A host mount's `target` (`--path`) is the
/// existing empty folder its caller checked: the daemon mounts there
/// instead of in the environment's mount home, and the Workspace's record
/// keeps that path.
///
/// What a gone daemon of another Store left in that Store goes back to the
/// caller ([`HANDED`](layerfs_sandbox::lifecycle::mount_intents::HANDED)),
/// with the answer or the refusal: this side holds no URL of that Store.
pub fn mount(
    host: &Host,
    branch: Option<&str>,
    name: Option<&str>,
    options: MountOptions<'_>,
    caller: Option<&str>,
) -> Outcome {
    use layerfs_sandbox::lifecycle::mount_intents::HANDED;
    let mut ending = None;
    let answer = mount_placed(host, (branch, name), options, caller, &mut ending);
    match ending {
        Some(ending) => layerfs_home::reply::outcome::on_either(answer, |shown| {
            layerfs_home::disk::with_field(shown, HANDED, ending)
        }),
        None => answer,
    }
}

/// [`mount`]'s `(writeback, allow_other)`, `force`, `workspaces` and `target`.
type MountOptions<'a> = ((bool, bool), bool, Option<u32>, Option<&'a str>);

fn mount_placed(
    host: &Host,
    (branch, name): (Option<&str>, Option<&str>),
    ((writeback, allow_other), force, workspaces, target): MountOptions<'_>,
    caller: Option<&str>,
    ending: &mut Option<SdkValue>,
) -> Outcome {
    let branch = required(branch, "branch")?;
    let sandbox = match host.sandbox.as_deref() {
        Some(id) if !id.is_empty() => id,
        _ => {
            return Err(layerfs_home::reply::outcome::refused(
                "InvalidInput",
                "workspace.mount names its Sandbox: `layerfs workspace mount <project> <branch> --sandbox <sandbox>`, with a Sandbox from `layerfs sandbox create` or `layerfs sandbox list`",
            ))
        }
    };
    if branch == "main" {
        // main is the project's line of Layers, not a Branch (#535 terminal pass)
        return Err(layerfs_home::reply::outcome::refused(
            "InvalidInput",
            "main is the project's published line, not a Branch, and is not mounted: fork a Branch from it with `layerfs branch fork <project> <name>` and mount that",
        ));
    }
    let directory = layerfs_sandbox::record::discovery::sandbox_dir(host)?;
    let missing = || {
        no_sandbox(layerfs_home::reply::outcome::refused(
            "NoSuchSandbox",
            format!("no Sandbox {sandbox} runs on this machine"),
        ))
    };
    if layerfs_sandbox::record::discovery::started(&directory)?.is_none() {
        return Err(missing());
    }
    let name = match name {
        Some(text) => Some(WorkspaceName::parse(text)?),
        None => None,
    };
    let _guard = super::turn::turn(host, &directory)?;
    // under the Sandbox's guard: a close may have removed it, or mounts filled it
    let Some(saved) = layerfs_sandbox::record::discovery::started(&directory)? else {
        return Err(missing());
    };
    let mut workspaces_now = discovery::workspaces(&directory)?;
    let named = |records: &[(std::path::PathBuf, WorkspaceRecord)]| {
        let name = name.as_ref()?.as_str();
        let mut records = records.iter().map(|(_, record)| record);
        records.find(|record| record.name() == Some(name)).cloned()
    };
    // a name held by a Workspace whose daemon is definitively gone is freed
    // first: that daemon's Workspaces are closed as placement closes them
    // (one-root §3.4a), so the same name mounts again
    if let Some(holder) = named(&workspaces_now) {
        if let Some((store, handed)) = reclaim_if_gone(host, &directory, &holder)? {
            *ending = layerfs_sandbox::lifecycle::mount_intents::handed_reclaimed(&store, &handed);
            workspaces_now = discovery::workspaces(&directory)?;
        }
    }
    if let (Some(name), Some(_)) = (&name, named(&workspaces_now)) {
        return Err(layerfs_home::reply::outcome::refused(
            "Exists",
            format!("Sandbox {sandbox} already has a Workspace named {name}: pick another name, or unmount `{sandbox}:{name}` first"),
        ));
    }
    let k = workspaces.unwrap_or(WORKSPACES);
    let (state, fresh) =
        layerfs_sandbox::route::place::place(host, k, force).map_err(|refusal| {
            match refusal.code.as_str() {
                "NoSuchSandbox" => no_sandbox(refusal),
                _ => refusal,
            }
        })?;
    layerfs_sandbox::record::unmount_guard::prune(&state).map_err(placed)?;
    // a daemon started here ended the one before with its Workspaces
    if fresh {
        workspaces_now = discovery::workspaces(&directory)?;
    }
    // a lost answer may have mounted there: two records of one folder would
    // each take calls meant for the other
    let unanswered = target.and_then(|target| {
        let mut records = workspaces_now.iter().map(|(_, record)| record);
        records.find(|record| record.path() == Some(target) && record.namespace().is_none())
    });
    if let Some(record) = unanswered {
        let handle = record.name().or(record.id()).unwrap_or_default();
        let refusal = layerfs_home::reply::outcome::refused(
            "Busy",
            format!(
                "Workspace {sandbox}:{handle} may be mounted at {}, for its mount gave no answer: \
                 {}",
                record.path().unwrap_or_default(),
                super::mount_failure::remedy(
                    &directory,
                    sandbox,
                    record.store().unwrap_or_default()
                )
            ),
        );
        let workspace = shell_word(&format!("{sandbox}:{handle}")).to_string();
        let fix = format!("layerfs workspace unmount {workspace}");
        return Err(placed(layerfs_home::reply::outcome::with_fix(refusal, fix)));
    }
    let held = (workspaces_now.iter())
        .filter(|(_, record)| record.store() == Some(state.store.as_str()))
        .count();
    if held >= state.workspaces as usize && layerfs_sandbox::record::built_ins::is_host(sandbox) {
        let (k, machine) = (state.workspaces, layerfs_home::names::HOST_MACHINE);
        let refusal = layerfs_home::reply::outcome::refused(
            "Capacity",
            format!(
                "this host's daemon of Store {store} already holds {k} Workspaces: unmount the ones you are done with (`layerfs workspace list --sandbox host`), or raise the host's limit with `layerfs machine update {machine} --workspaces <k>`, which the next daemon started reads",
                store = state.store
            ),
        );
        let fix = format!(
            "layerfs machine update {machine} --workspaces {}",
            k.saturating_mul(2)
                .min(layerfs_sandbox::lifecycle::serve::MAX_WORKSPACES)
        );
        return Err(placed(layerfs_home::reply::outcome::with_fix(refusal, fix)));
    }
    if held >= state.workspaces as usize {
        let k = state.workspaces;
        let refusal = layerfs_home::reply::outcome::refused(
            "Capacity",
            format!(
                "Sandbox {sandbox}'s daemon of Store {store} already holds {k} Workspaces. Create a new Sandbox with `layerfs sandbox create` and mount there, or list this one's Workspaces with `layerfs workspace list --sandbox {sandbox}` and unmount the ones you are done with (`layerfs workspace unmount <workspace>`)",
                store = state.store
            ),
        );
        let fix = format!(
            "layerfs workspace list --sandbox {sandbox}",
            sandbox = shell_word(sandbox)
        );
        return Err(placed(layerfs_home::reply::outcome::with_fix(refusal, fix)));
    }
    let project = host.project.as_str();
    let id = WorkspaceId::from_authority(random()?).map_err(failed)?;
    let hex = layerfs_protocol::sdk::hex(&id.to_bytes());
    let name = name.as_ref().map(WorkspaceName::as_str);
    // one with no name mounts in a folder its record names before the daemon
    // answers: the start of its id
    let folder = name.unwrap_or(&hex[..16]);
    let path = match target {
        Some(target) => target.to_owned(),
        None => {
            use layerfs_sandbox::backend::select;
            let namespaces = select::runtime_name(&saved) == select::NAMESPACES;
            let home = select::mount_home(&directory, namespaces);
            home.join(folder).display().to_string()
        }
    };
    let mut control = state.controls.lend().map_err(placed)?;
    // The place the mount records, from the records under the same home
    // the Store uses: this Sandbox's machine and generation and that
    // machine's current incarnation. The daemon that binds the mount
    // registers them beside its Workspace, so a later machine
    // incarnation or the Sandbox tombstone can prove the mount dead.
    let home = layerfs_store::data::project::record::discovery::home_of(Some(&host.home))?;
    let place = layerfs_sandbox::record::mount_place(&home, &directory, sandbox)?;
    let save = |path: &str, namespace| {
        let of = (project, branch);
        discovery::save_workspace(&state, id, of, (name, path), namespace, caller).map_err(placed)
    };
    // Recorded before the request is sent, so a lost answer still leaves a
    // record `workspace unmount` finds and clears.
    save(&path, None)?;
    let mounted = workspace(&mut control)
        .placed(place)
        .with_writeback(writeback)
        .with_allow_other(allow_other)
        .at_target(target.map(str::to_owned))
        .mount_named(id, (project, branch), Some(folder))
        .map_err(|failure| {
            if super::mount_failure::nothing_kept(&failure) {
                if let Ok(Some((json, _))) = discovery::workspace_by_id(&directory, &hex) {
                    // one that cannot be forgotten now is at its unmount
                    let _ = discovery::close(host, &directory, &json);
                }
            }
            let place = (sandbox, host.store.as_str());
            placed(super::mount_failure::answer(
                &directory, place, &hex, failure,
            ))
        })?;
    drop(control);
    let mut value = values::mounted(&mounted, branch);
    if let SdkValue::Map(fields) = &mut value {
        fields.push(("sandbox".to_owned(), SdkValue::text(state.id.as_str())));
        fields.push(("container".to_owned(), SdkValue::text(state.name.as_str())));
        fields.push((
            "project".to_owned(),
            SdkValue::text(format!("{}/{project}", state.store)),
        ));
        // its environment's record says which image it runs
        fields.push((
            "image".to_owned(),
            SdkValue::text(saved.image().unwrap_or_default()),
        ));
        // what its record names (#529)
        fields.push(("platform".to_owned(), platform_of(&saved)));
        fields.push((
            "runtime".to_owned(),
            SdkValue::text(layerfs_sandbox::backend::select::runtime_name(&saved)),
        ));
    }
    if let SdkValue::Map(fields) = &mut value {
        fields.push(("name".to_owned(), SdkValue::opt_text(name)));
    }
    let namespace = mounted.bound.token.namespace;
    save(&mounted.ready.directory, Some(namespace))?;
    Ok(value)
}

pub use super::mount_failure::still_bound;

/// When the exact recorded process of the daemon of the Store of Workspace
/// `record` is proven gone, its Workspaces are closed now, as
/// placement closes them (`serve::reclaim_daemon`: their mounts detached,
/// records removed, overlays discarded), returning the reclaimed Store and any
/// handed mount intents when it did. Any process not proven gone is left as it
/// is. Under the Sandbox folder's guard, which
/// the caller holds.
fn reclaim_if_gone(
    host: &Host,
    directory: &std::path::Path,
    record: &WorkspaceRecord,
) -> Result<Option<(String, Vec<Bound>)>, SdkRefusal> {
    let Some(store) = record.store() else {
        return Ok(None);
    };
    use layerfs_sandbox::route::place::ProcessState;
    match layerfs_sandbox::route::place::look(directory, store)?.0 {
        Some(ProcessState::Gone) => {
            let handed = layerfs_sandbox::lifecycle::serve::reclaim_daemon_handed(host, store)?;
            Ok(Some((store.to_owned(), handed)))
        }
        _ => Ok(None),
    }
}

/// The Workspace `path` names, by its name when it is not absolute (the
/// `<sandbox>:<name>` form, #536 C3) or by its record's id (`<sandbox>:<id>`,
/// the handle of a record without a name): the path of the Workspace
/// record in the Sandbox's folder that carries the name or the id. Refused
/// `NotMounted` when none does.
pub fn by_name(host: &Host, path: Option<&str>) -> Result<Option<String>, SdkRefusal> {
    match path {
        Some(name) if !name.starts_with('/') => Ok(Some(recorded(host, name)?.0)),
        _ => Ok(path.map(str::to_owned)),
    }
}

/// The path of the Workspace `path` names ([`by_name`]) and its record, read
/// once for the whole call: none where an absolute `path` has none.
pub fn recorded(host: &Host, path: &str) -> Result<(String, Option<WorkspaceRecord>), SdkRefusal> {
    let directory = layerfs_sandbox::record::discovery::sandbox_dir(host)?;
    if path.starts_with('/') {
        let record = layerfs_sandbox::record::discovery::workspace_at(&directory, path)?;
        return Ok((path.to_owned(), record));
    }
    let id = layerfs_home::names::is_workspace_id(path);
    let name = match id {
        true => WorkspaceName::listed(path.to_owned()),
        false => WorkspaceName::parse(path)?,
    };
    let records = layerfs_sandbox::record::discovery::workspaces(&directory)?;
    let found = records.into_iter().find(|(_, record)| match id {
        true => record.id() == Some(name.as_str()),
        false => record.name() == Some(name.as_str()),
    });
    let Some((_, record)) = found else {
        let sandbox = host.sandbox.as_deref().unwrap_or("");
        return Err(layerfs_home::reply::outcome::refused(
            "NotMounted",
            format!("{sandbox}:{name} is not mounted"),
        ));
    };
    let path = required(record.path(), "path")?.to_owned();
    if let Some(id) = record.id() {
        layerfs_home::log::calls::note_workspace_id(id);
    }
    Ok((path, Some(record)))
}

/// A record's `platform` (#529), or null for a record from before it, which
/// the agent reads as the platform its runtime and home imply.
fn platform_of(record: &DaemonRecord) -> SdkValue {
    SdkValue::opt_text(record.platform().map(str::to_owned))
}

/// Which changes a status lists: those at or below folder `under`, and,
/// given `after` (an earlier status's `next`) or `limit`, one page of them.
#[derive(Clone, Copy, Debug, Default)]
pub struct Listing<'a> {
    pub under: Option<&'a str>,
    pub after: Option<&'a str>,
    pub limit: Option<i64>,
}

/// The changes of the Workspace at `path` as `listing` asks, from the
/// daemon's one bounded overlay read: `{ entries: [{ path, change, type
/// }], partial, next }`.
pub fn changed(
    control: &mut layerfs_sandbox::internal::Control,
    path: &str,
    listing: Listing<'_>,
) -> Outcome {
    let mut args = vec![("path".to_owned(), SdkValue::text(path))];
    let text =
        |name: &str, value: Option<&str>| value.map(|v| (name.to_owned(), SdkValue::text(v)));
    args.extend(text("under", listing.under));
    args.extend(text("after", listing.after));
    args.extend(
        listing
            .limit
            .map(|limit| ("limit".to_owned(), SdkValue::Int(limit))),
    );
    let method = layerfs_sandbox::route::daemon::channel::operator::CHANGED;
    layerfs_sandbox::route::daemon::channel::operator::call(control, method, SdkValue::Map(args))
        .map_err(refusal::sdk_error)
}

/// `backend.daemon.workspace.status(ws)` of the Workspace of `record`: for a
/// writeback Workspace, or one served over NFS, a daemon Drain first (a
/// refused one is `drain`, its message), then the
/// daemon's Status, which reads no Store, its changes at or below `under`
/// from one bounded overlay read ([`changed`]), and the Branch head from
/// one newest-first History read of its own Store in this process: not known
/// (`headMovedSinceMount: null`) when that Store cannot be read.
pub fn status(host: &Host, record: &WorkspaceRecord, listing: Listing<'_>) -> Outcome {
    let state = sandbox(host)?;
    let path = required(record.path(), "path")?;
    let token = state.token_of(record)?;
    let mut control = state.controls.lend()?;
    // a writeback Workspace (its Ready receipt's bit 16) and one served over
    // NFS are drained first,
    // so its changes are what a Commit would take; a refused drain is shown
    // as `drain`, not the call's refusal
    let observed = workspace(&mut control)
        .observe(token)
        .map_err(|failure| state.refusal(path, failure))?;
    let status = observed.status;
    let changes = changed(&mut control, path, listing)?;
    drop(control);
    let branch = record
        .branch()
        .unwrap_or(status.binding.branch.name.as_str());
    let head = own_store(host)
        .and_then(|open| layerfs_store::data::branch::head(&open, status.binding.branch.id));
    let unread = (head.as_ref().err())
        .map(|refusal| format!("branch_moved was not checked: {}", refusal.message));
    let mut value = values::status(&status, head.ok());
    if let SdkValue::Map(fields) = &mut value {
        fields.push(("headUnread".to_owned(), SdkValue::opt_text(unread)));
        fields.push(("branch".to_owned(), SdkValue::text(branch)));
        let drain = observed.drain.map(|refusal| refusal.message);
        fields.push(("drain".to_owned(), SdkValue::opt_text(drain)));
        fields.extend(changes_of(&status, changes));
    }
    Ok(value)
}

/// A status's `changes`, `partial`, `next` and its activity's phase and start, from
/// the daemon's changed-path read (`found`). The phase and start are kept
/// only while the activity that read observed is the Status record's.
fn changes_of(
    status: &layerfs_protocol::daemon::WorkspaceStatus,
    mut found: SdkValue,
) -> Vec<(String, SdkValue)> {
    let same = found.get_text("activity") == Some(format!("{:?}", status.activity).as_str());
    let mut held = |name: &str| match &mut found {
        SdkValue::Map(items) => items
            .iter_mut()
            .find(|(key, _)| key == name)
            .map(|(_, value)| std::mem::take(value))
            .unwrap_or_default(),
        _ => SdkValue::Null,
    };
    let mut fields = vec![
        ("changes".to_owned(), held("entries")),
        ("partial".to_owned(), held("partial")),
        ("next".to_owned(), held("next")),
        ("pendingMerge".to_owned(), held("pendingMerge")),
    ];
    if same {
        fields.push(("activityPhase".to_owned(), held("activityPhase")));
        fields.push(("activitySinceMs".to_owned(), held("activitySinceMs")));
    }
    fields
}

/// The daemon's `HeadMoved` for a Commit sent with `--expected`: the head
/// moved after the check above, and the publication refused it with nothing
/// committed. Answered as the check answers a head that is not the expected
/// one: `Conflict`, naming the head as `commit`.
fn moved_from_expected(
    expected: Option<layerfs_history::NodeId>,
    failure: &layerfs_sandbox::OperationFailure,
) -> Option<SdkRefusal> {
    let OperationCause::Remote(refused) = &failure.cause else {
        return None;
    };
    let moved = match (expected, refused.code, &refused.moved) {
        (Some(_), layerfs_protocol::daemon::ControlCode::HeadMoved, Some(moved)) => moved,
        _ => return None,
    };
    let head = layerfs_protocol::sdk::node_text(moved.actual_head.map_or(
        layerfs_history::NodeId::Layer(moved.actual_base),
        layerfs_history::NodeId::Commit,
    ));
    let refusal = layerfs_home::reply::outcome::refused(
        "Conflict",
        format!(
            "the Branch's head moved to {head} after --expected was checked; nothing was committed"
        ),
    );
    let refusal = with_next(refusal, "commit", SdkValue::text(head));
    Some(with_next(refusal, "conflicts", SdkValue::List(Vec::new())))
}

/// The node `--expected` names: a full id as it is, with no Store read (the
/// daemon's merge and publication check it), else the Commit of `host`'s own
/// Store (`commit.get`'s resolver) whose id starts with it. A
/// prefix more than one Commit starts with is refused `InvalidInput` with
/// `matches` beside it; one no Commit has, `NoSuchCommit`.
fn expected_node(host: &Host, text: &str) -> Result<layerfs_history::NodeId, SdkRefusal> {
    if let Some(node) = layerfs_protocol::sdk::node(text) {
        return Ok(node);
    }
    let args = SdkValue::map([
        ("project", SdkValue::text(&host.project)),
        ("commit", SdkValue::text(text)),
    ]);
    let found = own_store(host)
        .and_then(|open| layerfs_store::admin::open::service::read("commit.get", &open, args));
    let found = found.map_err(|refusal| {
        match (
            refusal.code == "InvalidInput",
            refusal.detail.get("matches"),
        ) {
            (true, Some(matches)) => {
                let matches = matches.clone();
                with_next(refusal, "matches", matches)
            }
            _ => refusal,
        }
    })?;
    (found
        .get_text("commit")
        .and_then(layerfs_protocol::sdk::node))
    .ok_or_else(|| {
        layerfs_home::reply::outcome::refused("Failed", "the Store named no Commit for --expected")
    })
}

/// `workspace.commit(ws, { message?, force?, expected?, caller?, detail? })`
/// of the Workspace of `record`. `expected` ([`expected_node`]) names the
/// head the Commit is made over, the one `branch get` answers, so a Branch
/// with no Commit of its own is at the Commit it was forked at (RC-A F2). It
/// travels with the Commit: the daemon merges only with it, and the
/// publication checks it again inside its own transaction, so another head
/// refuses the Commit with nothing published, forced or not
/// ([`moved_from_expected`]). With `detail` the Commit is traced, and its
/// answer holds [`timings`](super::timings).
pub fn commit(
    host: &Host,
    record: &WorkspaceRecord,
    (force, expected, caller, detail): (bool, Option<&str>, Option<&str>, bool),
    attempt: Option<layerfs_history::CommitAttempt>,
) -> Outcome {
    let state = sandbox(host)?;
    let token = state.token_of(record)?;
    let expected = expected.map(|text| expected_node(host, text)).transpose()?;
    let mut control = state.controls.lend()?;
    let request = CommitControl {
        token,
        force,
        message: host.message.text().map(str::to_owned),
        caller: caller.map(str::to_owned),
        expected,
    };
    let scope = detail
        .then(layerfs_home::record::token::random)
        .transpose()?;
    let (reply, telemetry) = workspace(&mut control)
        .commit_attempt(request, attempt, scope)
        .map_err(|failure| match moved_from_expected(expected, &failure) {
            Some(refusal) => refusal,
            None => refusal::failure(failure),
        })?;
    let mut value = values::commit(&reply)?;
    if let Some(telemetry) = telemetry {
        let timings = super::timings::timings(&telemetry);
        value = layerfs_home::disk::with_field(value, "timings", timings);
    }
    // the Layer the Branch was forked at, which only an unchanged fresh fork's
    // answer shows
    use layerfs_history::CommitOutcome::UpToDate;
    use layerfs_sandbox::route::daemon::workspace::CommitReply::Committed;
    let fresh = matches!(&reply, Committed { outcome, .. }
        if matches!(outcome.as_ref(), UpToDate { head: None, .. }));
    let forked_at = (fresh
        .then(|| workspace(&mut control).status(token).ok())
        .flatten())
    .map(|status| layerfs_protocol::sdk::hex(status.binding.branch.base_layer.as_slice()));
    let value = layerfs_home::disk::with_field(value, "baseLayer", SdkValue::opt_text(forked_at));
    let branch = SdkValue::opt_text(record.branch());
    Ok(layerfs_home::disk::with_field(value, "branch", branch))
}
