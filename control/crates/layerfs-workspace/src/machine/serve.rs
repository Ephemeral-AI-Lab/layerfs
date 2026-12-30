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
use layerfs_history::{BranchId, CommitId, WorkspaceId};
use layerfs_home::lock::mutex::lock;
use layerfs_home::names::WorkspaceName;
use layerfs_home::record::token::random;
use layerfs_home::reply::outcome::shell_word;
use layerfs_home::reply::outcome::{failed, with_next, Outcome};
use layerfs_home::reply::values::required;
use layerfs_protocol::daemon::CommitControl;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_sandbox::internal::workspace;
use layerfs_sandbox::lifecycle::mount_intents::Bound;
use layerfs_sandbox::lifecycle::registry::{sandbox, Mount};
use layerfs_sandbox::lifecycle::serve::WORKSPACES;
use layerfs_sandbox::record::{DaemonRecord, WorkspaceRecord};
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
/// refusal of either is the call's answer. An attach the daemon definitely
/// refuses leaves the Workspace the call just bound never mounted: the call
/// releases it with one discarding unmount and answers the refusal without
/// it, unless that unmount fails or the attach's outcome is not known; the
/// refusal then names the Workspace that stays bound (`mount_failure`). `force` lets the placement end a daemon
/// that gave no answer in time (one-root §3.4a), one started with another
/// address or login of its PostgreSQL Store (#1277), or a host daemon of
/// another build that serves Workspaces, closing them (§3.4). A refusal
/// after the placement says a daemon runs (`daemon: true`) and that it
/// dials what this mount carried (`placed: true`). A host mount's `target` (`--path`) is the
/// existing empty folder its caller checked: the daemon mounts there
/// instead of in the environment's mount home, and the Workspace's record
/// keeps that path.
pub fn mount(
    host: &Host,
    branch: Option<&str>,
    name: Option<&str>,
    ((writeback, allow_other), force, workspaces, target): (
        (bool, bool),
        bool,
        Option<u32>,
        Option<&str>,
    ),
    caller: Option<&str>,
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
    // a name held by a Workspace whose daemon is definitively gone is freed
    // first: that daemon's Workspaces are closed as placement closes them
    // (one-root §3.4a), so the same name mounts again
    if let Some(name) = name.as_ref() {
        let _ = reclaim_if_gone(host, &directory, |record| {
            record.name() == Some(name.as_str())
        })?;
    }
    let workspaces_now = layerfs_sandbox::record::discovery::workspaces(&directory)?;
    // checked again under the guard, where it holds
    free(sandbox, &workspaces_now, name.as_ref())?;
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
    let workspaces_now = match fresh {
        true => layerfs_sandbox::record::discovery::workspaces(&directory)?,
        false => workspaces_now,
    };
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
    let mounted = {
        let mut control = state.controls.lend().map_err(placed)?;
        // The place the mount records, from the records under the same home
        // the Store uses: this Sandbox's machine and generation and that
        // machine's current incarnation. The daemon that binds the mount
        // registers them beside its Workspace, so a later machine
        // incarnation or the Sandbox tombstone can prove the mount dead.
        let home = layerfs_store::data::project::record::discovery::home_of(Some(&host.home))?;
        let place = layerfs_sandbox::record::mount_place(&home, &directory, sandbox)?;
        let mut api = workspace(&mut control)
            .placed(place)
            .with_writeback(writeback)
            .with_allow_other(allow_other)
            .at_target(target.map(str::to_owned));
        api.mount_named(
            id,
            (project, branch),
            name.as_ref().map(WorkspaceName::as_str),
        )
        .map_err(|failure| {
            let place = (sandbox, host.store.as_str());
            let stopped = match (&failure.bound, &failure.failure.cause) {
                (Some(bound), OperationCause::Remote(error))
                    if error.phase == "unmount:still_mounted" =>
                {
                    Some(bound.token)
                }
                _ => None,
            };
            let mut error = super::mount_failure::finish_mount_failure(&mut api, place, failure);
            if let Some(token) = stopped {
                use layerfs_sandbox::backend::select::{runtime_name, NAMESPACES};
                use layerfs_sandbox::record::{discovery, unmount_guard};
                // Same placement as lifecycle::boot. The attempt is fenced
                // before discovery can make this failed mount addressable.
                let home = if runtime_name(&saved) == NAMESPACES {
                    std::path::PathBuf::from(layerfs_sandbox::SANDBOX_MOUNTS)
                } else {
                    directory.join("workspaces")
                };
                let name = name.as_ref().map(WorkspaceName::as_str);
                let point =
                    home.join(name.map_or_else(|| token.namespace.to_string(), str::to_owned));
                let Some(path) = target.or_else(|| point.to_str()) else {
                    return error;
                };
                error.detail = layerfs_home::disk::with_field(
                    error.detail,
                    "phase",
                    SdkValue::text("unmount:still_mounted"),
                );
                let save = || {
                    let attempt = unmount_guard::begin(&state, token, path)?;
                    unmount_guard::finish(&attempt, path, &Err(error.clone()), false)?;
                    discovery::save_binding(&state, token, (project, branch), path, name, caller)
                };
                if let Err(record) = save() {
                    error
                        .message
                        .push_str(&format!("; cleanup record failed: {}", record.message));
                }
            }
            error
        })
    };
    let mounted = mounted.map_err(placed)?;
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
        let shown = name.as_ref().map(|name| name.to_string());
        fields.push(("name".to_owned(), SdkValue::opt_text(shown)));
    }
    let name = name.as_ref().map(WorkspaceName::as_str);
    layerfs_sandbox::record::discovery::save_workspace(
        &state,
        &mounted,
        (project, branch),
        name,
        caller,
    )
    .map_err(placed)?;
    lock(&state.mounts)?.insert(
        mounted.ready.directory.clone(),
        Mount {
            workspace: mounted,
            branch: branch.to_owned(),
        },
    );
    Ok(value)
}

pub use super::mount_failure::still_bound;

/// When the exact recorded process of the daemon of the Store of the
/// Workspace record `matches` picks is proven gone, its Workspaces are
/// closed now, as
/// placement closes them (`serve::reclaim_daemon`: their mounts detached,
/// records removed, overlays discarded), returning the reclaimed Store and any
/// handed mount intents when it did. Any process not proven gone is left as it
/// is. Under the Sandbox folder's guard, which
/// the caller holds.
fn reclaim_if_gone(
    host: &Host,
    directory: &std::path::Path,
    matches: impl Fn(&WorkspaceRecord) -> bool,
) -> Result<Option<(String, Vec<Bound>)>, SdkRefusal> {
    use layerfs_sandbox::route::place::ProcessState;
    let records = layerfs_sandbox::record::discovery::workspaces(directory)?;
    let store = (records.iter())
        .find(|(_, record)| matches(record))
        .and_then(|(_, record)| record.store().map(str::to_owned));
    let Some(store) = store else {
        return Ok(None);
    };
    match layerfs_sandbox::route::place::look(directory, &store)?.0 {
        Some(ProcessState::Gone) => {
            let handed = layerfs_sandbox::lifecycle::serve::reclaim_daemon_handed(host, &store)?;
            Ok(Some((store, handed)))
        }
        _ => Ok(None),
    }
}

/// Refused `Exists` when one of Sandbox `sandbox`'s Workspace records
/// carries `name` (#536 C3).
fn free(
    sandbox: &str,
    records: &[(std::path::PathBuf, WorkspaceRecord)],
    name: Option<&WorkspaceName>,
) -> Result<(), SdkRefusal> {
    let Some(name) = name else {
        return Ok(());
    };
    if (records.iter()).any(|(_, record)| record.name() == Some(name.as_str())) {
        return Err(layerfs_home::reply::outcome::refused(
            "Exists",
            format!("Sandbox {sandbox} already has a Workspace named {name}: pick another name, or unmount `{sandbox}:{name}` first"),
        ));
    }
    Ok(())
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

/// `backend.daemon.workspace.status(ws)` of the Workspace at `path`: for a
/// writeback Workspace, or one served over NFS, a daemon Drain first (a
/// refused one is `drain`, its message), then the
/// daemon's Status, which reads no Store, its changes at or below `under`
/// from one bounded overlay read ([`changed`]), and the Branch head from
/// one newest-first History read in this process.
pub fn status(host: &Host, path: Option<&str>, listing: Listing<'_>) -> Outcome {
    let open = host.open_args();
    status_with(host, (path, listing), &mut |branch, _| {
        layerfs_store::data::branch::head(&open, branch).ok()
    })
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

/// Reads a Branch's head (Branch id and name), or `None` when it could not.
pub type HeadOf<'a> = dyn FnMut(BranchId, Option<&str>) -> Option<Option<CommitId>> + 'a;

/// [`status`], the Branch's head read by `head_of` (given the Branch's id
/// and name), or `None` when it could not be read.
pub fn status_with(
    host: &Host,
    (path, listing): (Option<&str>, Listing<'_>),
    head_of: &mut HeadOf<'_>,
) -> Outcome {
    let state = sandbox(host)?;
    let mounted = state.workspace(required(path, "path")?)?;
    let mut control = state.controls.lend()?;
    // a writeback Workspace (its Ready receipt's bit 16) and one served over
    // NFS are drained first,
    // so its changes are what a Commit would take; a refused drain is shown
    // as `drain`, not the call's refusal
    let observed = workspace(&mut control)
        .observe(&mounted)
        .map_err(refusal::failure)?;
    let status = observed.status;
    let changes = changed(&mut control, required(path, "path")?, listing)?;
    drop(control);
    let branch = lock(&state.mounts)?
        .get(required(path, "path")?)
        .map(|mount| mount.branch.clone());
    let head = head_of(status.binding.branch.id, branch.as_deref());
    let mut value = values::status(&status, head);
    if let SdkValue::Map(fields) = &mut value {
        fields.push(("branch".to_owned(), SdkValue::opt_text(branch)));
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

/// `workspace.commit(ws, { message?, force?, expected?, caller?, detail? })`
/// of the Workspace at `path`, the Branch's head read in this process for
/// `expected`.
pub fn commit(
    host: &Host,
    path: Option<&str>,
    commit: (bool, Option<&str>, Option<&str>, bool),
    attempt: Option<layerfs_history::CommitAttempt>,
) -> Outcome {
    let open = host.open_args();
    let mut resolve = |text: &str| {
        let args = SdkValue::map([
            ("project", SdkValue::text(&host.project)),
            ("commit", SdkValue::text(text)),
        ]);
        layerfs_store::admin::open::service::call("commit.get", &open, args)
    };
    commit_with(
        host,
        path,
        commit,
        attempt,
        (
            &mut |id, name| {
                let args = SdkValue::map([
                    ("project", SdkValue::text(&host.project)),
                    ("name", SdkValue::text(name?)),
                ]);
                let listed = layerfs_store::admin::open::service::call("branch.list", &open, args);
                listed_head(&listed.ok()?, id)
            },
            &mut resolve,
        ),
    )
}

/// Reads a Branch's head as `branch get` answers it, given the Branch's id
/// and name: its newest own Commit, else the Commit (a Layer) it was
/// forked at; `None` when it could not be read.
pub type BranchHead<'a> = dyn FnMut(BranchId, Option<&str>) -> Option<String> + 'a;

/// The head `branch get` answers (its `commit`) of the one Branch a
/// `branch.list` answer lists, when that Branch is `id`.
pub fn listed_head(listed: &SdkValue, id: BranchId) -> Option<String> {
    let item = match listed.get("items") {
        Some(SdkValue::List(items)) => items.first()?,
        _ => return None,
    };
    let same = item.get_text("id") == Some(&layerfs_protocol::sdk::hex(id.as_slice()));
    same.then(|| item.get_text("commit").map(str::to_owned))
        .flatten()
}

/// Reads the Commit a text names (`commit.get`'s answer): F-hist's
/// resolver, a full id or a prefix of 8 or more of its characters.
pub type Resolve<'a> = dyn FnMut(&str) -> Outcome + 'a;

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

/// The full id of the Commit `--expected` names, resolved in the Store: a
/// prefix more than one Commit starts with is refused `InvalidInput` with
/// `matches` beside it; one no Commit has, `NoSuchCommit`.
fn expected_id(text: &str, resolve: &mut Resolve<'_>) -> Result<String, SdkRefusal> {
    let found = resolve(text).map_err(|refusal| {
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
    found.get_text("commit").map(str::to_owned).ok_or_else(|| {
        layerfs_home::reply::outcome::refused("Failed", "the Store named no Commit for --expected")
    })
}

/// [`commit`], the Branch's head read by `head_of` when `expected` (a
/// Commit id or prefix, resolved by `resolve`) names the head the Commit is
/// made over: a head that is not it refuses the Commit `Conflict`, naming
/// the head as `commit`, before anything is captured. The head is the one
/// `branch get` answers, so a Branch with no Commit of its own is at the
/// Commit it was forked at (RC-A F2). The expected head also travels with
/// the Commit: the daemon merges only with it, and the publication checks it
/// again inside its own transaction, so a head that moves after this read is
/// refused `HeadMoved` with nothing published, forced or not. With `detail`
/// the Commit is traced, and its answer holds [`timings`](super::timings).
pub fn commit_with(
    host: &Host,
    path: Option<&str>,
    (force, expected, caller, detail): (bool, Option<&str>, Option<&str>, bool),
    attempt: Option<layerfs_history::CommitAttempt>,
    (head_of, resolve): (&mut BranchHead<'_>, &mut Resolve<'_>),
) -> Outcome {
    let state = sandbox(host)?;
    let path = required(path, "path")?;
    let expected = expected
        .map(|text| expected_id(text, resolve))
        .transpose()?;
    let expected = expected.as_deref();
    let token = state.token(path)?;
    let mut control = state.controls.lend()?;
    let status = match expected {
        Some(_) => Some(
            workspace(&mut control)
                .status(token)
                .map_err(refusal::failure)?,
        ),
        None => None,
    };
    let branch = lock(&state.mounts)?
        .get(path)
        .map(|mount| mount.branch.clone());
    if let (Some(expected), Some(status)) = (expected, &status) {
        let head = head_of(status.binding.branch.id, branch.as_deref()).ok_or_else(|| {
            layerfs_home::reply::outcome::refused(
                "Unavailable",
                "the Branch's head could not be read to check --expected; nothing was committed",
            )
        })?;
        if head != expected {
            let refusal = layerfs_home::reply::outcome::refused(
                "Conflict",
                format!(
                    "the Branch's head is {head}, not --expected {expected}; nothing was committed"
                ),
            );
            let refusal = with_next(refusal, "commit", SdkValue::text(head));
            return Err(with_next(refusal, "conflicts", SdkValue::List(Vec::new())));
        }
    }
    let expected = expected
        .map(|text| {
            layerfs_protocol::sdk::unhex(text)
                .and_then(|bytes| layerfs_history::NodeId::from_slice(&bytes).ok())
                .ok_or_else(|| {
                    layerfs_home::reply::outcome::refused(
                        "Failed",
                        "the Store named no Commit id for --expected; nothing was committed",
                    )
                })
        })
        .transpose()?;
    let request = CommitControl {
        token,
        force,
        message: host.message.text().map(str::to_owned),
        caller: caller.map(str::to_owned),
        expected,
    };
    let mut workspace = workspace(&mut control);
    let scope = detail
        .then(layerfs_home::record::token::random)
        .transpose()?;
    let (reply, telemetry) =
        workspace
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
    // the Layer the Branch was forked at, from the mount this process
    // holds (no read): an unchanged fresh fork's head (call surface 2.0)
    let layer = lock(&state.mounts)?.get(path).map(|mount| {
        let branch = &mount.workspace.bound.binding.branch;
        layerfs_protocol::sdk::hex(branch.base_layer.as_slice())
    });
    let value = layerfs_home::disk::with_field(value, "baseLayer", SdkValue::opt_text(layer));
    Ok(layerfs_home::disk::with_field(
        value,
        "branch",
        SdkValue::opt_text(branch),
    ))
}
