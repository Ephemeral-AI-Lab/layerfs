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

/// [`on_workspace`] for operations that talk only to the Workspace's own
/// daemon and never open a Store up front (`exec`, `cancel`, `commit`,
/// `status`).
pub fn on_workspace_daemon(host: &Host, record: Option<&WorkspaceRecord>) -> Host {
    match record {
        Some(record) => host.select_daemon(
            record.store().unwrap_or(&host.store),
            record.project().unwrap_or_default(),
        ),
        None => host.clone(),
    }
}

/// Opens the Store arguments for `host`'s own Store on demand (used by `status`
/// to read the Branch head, and by `commit --expected <prefix>` to resolve a
/// short prefix). On a local host, resolves a PostgreSQL Store's URL only for
/// this Store. Returns `Err` when the Store record or URL cannot be resolved.
fn own_store_open(host: &Host) -> Result<layerfs_store::admin::open::args::OpenArgs, SdkRefusal> {
    let mut selected = if host.store_record.is_some() && host.store_path.is_some() {
        host.clone()
    } else {
        host.load_store(&host.store, &host.project)?
    };
    if selected.postgresql.is_none() {
        if let Some(record) = selected.store_record.as_ref() {
            if matches!(record.kind(), Ok(layerfs_protocol::StoreKind::Postgresql)) {
                let (pg, _) = layerfs_sandbox::route::machine::send::reached(
                    &selected.home,
                    layerfs_home::names::HOST_MACHINE,
                    record,
                )?;
                selected.postgresql = Some(pg);
            }
        }
    }
    Ok(selected.open_args())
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
    // Single-pass inventory under the Sandbox guard: checks name collision,
    // collects candidate records for this Store, and notes any `.release` /
    // `.unmount` sidecars so happy-path mounts do 1 read_dir and 0 JSON parses.
    let name_str = name.as_ref().map(WorkspaceName::as_str);
    let mut inventory =
        layerfs_sandbox::record::discovery::mount_inventory(&directory, name_str, &host.store)?;
    // a name held by a Workspace whose daemon is definitively gone is freed
    // first: that daemon's Workspaces are closed as placement closes them
    // (one-root §3.4a), so the same name mounts again
    if let Some(colliding_store) = inventory.name_collision.as_ref() {
        if let Some(store) = colliding_store.as_deref() {
            if reclaim_store_if_gone(host, &directory, store)?.is_some() {
                inventory = layerfs_sandbox::record::discovery::mount_inventory(
                    &directory,
                    name_str,
                    &host.store,
                )?;
            }
        }
    }
    if inventory.name_collision.is_some() {
        if let Some(name) = name.as_ref() {
            return Err(layerfs_home::reply::outcome::refused(
                "Exists",
                format!(
                    "Sandbox {sandbox} already has a Workspace named {name}: pick another name, or unmount `{sandbox}:{name}` first"
                ),
            ));
        }
    }
    let k = workspaces.unwrap_or(WORKSPACES);
    let (state, fresh) =
        layerfs_sandbox::route::place::place(host, k, force).map_err(|refusal| {
            match refusal.code.as_str() {
                "NoSuchSandbox" => no_sandbox(refusal),
                _ => refusal,
            }
        })?;
    if inventory.has_retired || fresh {
        layerfs_sandbox::record::unmount_guard::prune(&state).map_err(placed)?;
    }
    // a daemon started here ended the one before with its Workspaces
    if fresh {
        inventory =
            layerfs_sandbox::record::discovery::mount_inventory(&directory, None, &state.store)?;
    }
    let held = layerfs_sandbox::record::discovery::count_store_candidates(
        &inventory.store_candidates,
        &state.store,
        state.workspaces as usize,
    );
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
    if state.mount_protocol < layerfs_sandbox::record::MOUNT_PROTOCOL {
        return Err(layerfs_sandbox::route::place::older_daemon(
            &directory,
            &state.store,
        ));
    }
    let project = host.project.as_str();
    let id = WorkspaceId::from_authority(random()?).map_err(failed)?;
    let wsid_hex = layerfs_protocol::sdk::hex(&id.to_bytes());
    let expected_path = target.map(str::to_owned).unwrap_or_else(|| {
        use layerfs_sandbox::backend::select::{runtime_name, NAMESPACES};
        let home_mounts = if runtime_name(&saved) == NAMESPACES {
            std::path::PathBuf::from(layerfs_sandbox::SANDBOX_MOUNTS)
        } else {
            directory.join("workspaces")
        };
        home_mounts
            .join(
                name.as_ref()
                    .map_or(wsid_hex.as_str(), WorkspaceName::as_str),
            )
            .to_string_lossy()
            .into_owned()
    });
    // Write the Workspace record BEFORE sending Request::Mount so a lost
    // answer still leaves a record `workspace unmount` can find and clear.
    layerfs_sandbox::record::discovery::save_pending_workspace(
        &state,
        id,
        (project, branch),
        &expected_path,
        name.as_ref().map(WorkspaceName::as_str),
        writeback,
        caller,
    )
    .map_err(placed)?;
    let mounted = {
        let mut control = match state.controls.lend() {
            Ok(control) => control,
            Err(error) => {
                let _ = layerfs_sandbox::record::discovery::remove_pending_workspace(&state, id);
                return Err(placed(error));
            }
        };
        // The place the mount records, from the records under the same home
        // the Store uses: this Sandbox's machine and generation and that
        // machine's current incarnation. The daemon that binds the mount
        // registers them beside its Workspace, so a later machine
        // incarnation or the Sandbox tombstone can prove the mount dead.
        let home = match layerfs_store::data::project::record::discovery::home_of(Some(&host.home))
        {
            Ok(home) => home,
            Err(error) => {
                let _ = layerfs_sandbox::record::discovery::remove_pending_workspace(&state, id);
                return Err(error);
            }
        };
        let place = match layerfs_sandbox::record::mount_place(&home, &directory, sandbox) {
            Ok(place) => place,
            Err(error) => {
                let _ = layerfs_sandbox::record::discovery::remove_pending_workspace(&state, id);
                return Err(error);
            }
        };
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
            let clean = super::mount_failure::is_definite_clean_failure(&failure);
            let error = super::mount_failure::finish_mount_failure(place, &wsid_hex, failure);
            if clean {
                let _ = layerfs_sandbox::record::discovery::remove_pending_workspace(&state, id);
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
fn reclaim_store_if_gone(
    host: &Host,
    directory: &std::path::Path,
    store: &str,
) -> Result<Option<(String, Vec<Bound>)>, SdkRefusal> {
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
    let found = match id {
        true => layerfs_sandbox::record::discovery::workspace_by_id(&directory, name.as_str())?,
        false => {
            layerfs_sandbox::record::discovery::find_workspace_by_name(&directory, name.as_str())?
        }
    };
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
    status_recorded(host, path, None, listing)
}

/// [`status`] with the already-read Workspace record, avoiding a second scan.
/// Reads the Branch head from the Workspace's own Store only, in one trip;
/// if that Store cannot be read, returns the local daemon status with
/// `headMovedSinceMount: null` (`branch_moved: null`).
pub fn status_recorded(
    host: &Host,
    path: Option<&str>,
    record: Option<&WorkspaceRecord>,
    listing: Listing<'_>,
) -> Outcome {
    status_with_record(host, (path, record, listing), &mut |branch, _| {
        let open = own_store_open(host).ok()?;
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
    status_with_record(host, (path, None, listing), head_of)
}

fn status_with_record(
    host: &Host,
    (path, record, listing): (Option<&str>, Option<&WorkspaceRecord>, Listing<'_>),
    head_of: &mut HeadOf<'_>,
) -> Outcome {
    let state = sandbox(host)?;
    let path = required(path, "path")?;
    let owned_record;
    let record = match record {
        Some(record) => Some(record),
        None => {
            owned_record =
                layerfs_sandbox::record::discovery::workspace_at(&state.directory, path)?;
            owned_record.as_ref()
        }
    };
    let token = match record {
        Some(record) => state.token_of_record(record)?,
        None => state.token(path)?,
    };
    let holds_writes = record
        .and_then(WorkspaceRecord::writeback)
        .map(|wb| wb || cfg!(target_os = "macos"));
    let mut control = state.controls.lend()?;
    // a writeback Workspace (its Ready receipt's bit 16) and one served over
    // NFS are drained first,
    // so its changes are what a Commit would take; a refused drain is shown
    // as `drain`, not the call's refusal
    let observed = workspace(&mut control)
        .observe_token(token, holds_writes)
        .map_err(|failure| {
            if matches!(
                &failure.cause,
                OperationCause::Remote(r)
                    if r.code == layerfs_protocol::daemon::ControlCode::Missing
            ) {
                layerfs_home::reply::outcome::refused(
                    "NotMounted",
                    format!("{}:{path} is not mounted", state.id),
                )
            } else {
                refusal::failure(failure)
            }
        })?;
    let status = observed.status;
    // When Status already proved the Workspace is idle, ready at `path`,
    // unbroken, and has zero uncommitted overlay rows or pending merge,
    // `list_changed` is guaranteed to return an empty non-partial list;
    // skip the redundant second daemon RPC and its 4 overlay queries.
    // A folded writeback merge can leave local.base_root == effective_root
    // with zero dirty rows while `has_pending_merge()` is still true, so keep
    // writeback (and detached) mounts on the full `list_changed` path.
    let clean_idle = status.broken.is_none()
        && status.activity == layerfs_protocol::daemon::Activity::Idle
        && status.kernel.as_ref().is_some_and(|kernel| {
            !kernel.detached
                && kernel
                    .ready
                    .as_ref()
                    .is_some_and(|ready| ready.directory == path && !ready.receipt.writeback())
        })
        && status.local.as_ref().is_some_and(|local| {
            local.dirty_inodes == 0
                && local.dirty_directory_entries == 0
                && local.base_root == *status.binding.effective_root.as_bytes()
        })
        && listing.after.is_none()
        && listing
            .limit
            .is_none_or(|limit| (1..=1000).contains(&limit));
    let changes = if clean_idle {
        SdkValue::map([
            ("entries", SdkValue::List(Vec::new())),
            ("partial", SdkValue::Bool(false)),
            ("next", SdkValue::Null),
            ("pendingMerge", SdkValue::Bool(false)),
            ("activity", SdkValue::text("Idle")),
            ("activityPhase", SdkValue::Null),
            ("activitySinceMs", SdkValue::Null),
        ])
    } else {
        changed(&mut control, path, listing)?
    };
    drop(control);
    let branch = record
        .and_then(WorkspaceRecord::branch)
        .map(str::to_owned)
        .or_else(|| Some(status.binding.branch.name.as_str().to_owned()));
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
    commit_recorded(host, path, None, commit, attempt)
}

/// [`commit`] with the already-read Workspace record. Full `--expected` ids
/// open no Store at all and are checked once in the engine; a short prefix is
/// resolved against the Workspace's own Store (`service::read`).
pub fn commit_recorded(
    host: &Host,
    path: Option<&str>,
    record: Option<&WorkspaceRecord>,
    commit: (bool, Option<&str>, Option<&str>, bool),
    attempt: Option<layerfs_history::CommitAttempt>,
) -> Outcome {
    let mut resolve = |text: &str| {
        let open = own_store_open(host)?;
        let args = SdkValue::map([
            ("project", SdkValue::text(&host.project)),
            ("commit", SdkValue::text(text)),
        ]);
        layerfs_store::admin::open::service::read("commit.get", &open, args)
    };
    commit_with_record(host, (path, record), commit, attempt, &mut resolve)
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
    commit: (bool, Option<&str>, Option<&str>, bool),
    attempt: Option<layerfs_history::CommitAttempt>,
    (_head_of, resolve): (&mut BranchHead<'_>, &mut Resolve<'_>),
) -> Outcome {
    commit_with_record(host, (path, None), commit, attempt, resolve)
}

fn commit_with_record(
    host: &Host,
    (path, record): (Option<&str>, Option<&WorkspaceRecord>),
    (force, expected, caller, detail): (bool, Option<&str>, Option<&str>, bool),
    attempt: Option<layerfs_history::CommitAttempt>,
    resolve: &mut Resolve<'_>,
) -> Outcome {
    let state = sandbox(host)?;
    let path = required(path, "path")?;
    let owned_record;
    let record = match record {
        Some(record) => Some(record),
        None => {
            owned_record =
                layerfs_sandbox::record::discovery::workspace_at(&state.directory, path)?;
            owned_record.as_ref()
        }
    };
    let token = match record {
        Some(record) => state.token_of_record(record)?,
        None => state.token(path)?,
    };
    let expected = expected
        .map(|text| {
            // A full tagged NodeId (66 hex chars) is passed straight to the
            // engine with no Store read; a short prefix resolves via `resolve`.
            if let Some(node) = layerfs_protocol::sdk::unhex(text)
                .and_then(|bytes| layerfs_history::NodeId::from_slice(&bytes).ok())
            {
                return Ok(node);
            }
            let full = expected_id(text, resolve)?;
            layerfs_protocol::sdk::unhex(&full)
                .and_then(|bytes| layerfs_history::NodeId::from_slice(&bytes).ok())
                .ok_or_else(|| {
                    layerfs_home::reply::outcome::refused(
                        "Failed",
                        "the Store named no Commit id for --expected; nothing was committed",
                    )
                })
        })
        .transpose()?;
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
    let branch = record.and_then(WorkspaceRecord::branch).map(str::to_owned);
    // the Layer the Branch was forked at, from the Workspace record (no read);
    // for an older record without `base_layer`, fall back to one Status only on
    // an unchanged fresh fork (`UpToDate` with `head: None`).
    let mut layer = record
        .and_then(WorkspaceRecord::base_layer)
        .map(str::to_owned);
    if layer.is_none()
        && matches!(
            &reply,
            layerfs_sandbox::route::daemon::workspace::CommitReply::Committed { outcome, .. }
                if matches!(outcome.as_ref(), layerfs_history::CommitOutcome::UpToDate { head: None, .. })
        )
    {
        if let Ok(status) = workspace(&mut control).status(token) {
            layer = Some(layerfs_protocol::sdk::hex(
                status.binding.branch.base_layer.as_slice(),
            ));
        }
    }
    let value = layerfs_home::disk::with_field(value, "baseLayer", SdkValue::opt_text(layer));
    Ok(layerfs_home::disk::with_field(
        value,
        "branch",
        SdkValue::opt_text(branch),
    ))
}
