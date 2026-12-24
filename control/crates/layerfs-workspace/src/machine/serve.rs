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
pub use super::mount::mount;
pub use super::mount_failure::still_bound;
use super::values;
use layerfs_history::{BranchId, CommitId};
use layerfs_home::lock::mutex::lock;
use layerfs_home::names::WorkspaceName;
use layerfs_home::reply::outcome::shell_word;
use layerfs_home::reply::outcome::{failed, with_next, Outcome};
use layerfs_home::reply::values::required;
use layerfs_protocol::daemon::CommitControl;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_sandbox::internal::workspace;
use layerfs_sandbox::lifecycle::registry::sandbox;
use layerfs_sandbox::record::{DaemonRecord, WorkspaceRecord};
use layerfs_sandbox::route::daemon::refusal;
use layerfs_sandbox::route::machine::Host;
use layerfs_sandbox::OperationCause;
use layerfs_sandbox::Unmounted;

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

/// [`recorded`], falling back to terminal `.unmount` records so a repeated
/// `workspace.unmount` by `<sandbox>:<name>` or `<sandbox>:<id>` replays its
/// first terminal outcome.
pub fn recorded_or_unmounted(
    host: &Host,
    path: &str,
) -> Result<(String, Option<WorkspaceRecord>), SdkRefusal> {
    match recorded(host, path) {
        Ok(found) => Ok(found),
        Err(refusal) if refusal.code == "NotMounted" => {
            Ok((super::unmount::terminal_path(host, path, refusal)?, None))
        }
        Err(other) => Err(other),
    }
}

/// A record's `platform` (#529), or null for a record from before it, which
/// the agent reads as the platform its runtime and home imply.
pub(super) fn platform_of(record: &DaemonRecord) -> SdkValue {
    SdkValue::opt_text(record.platform().map(str::to_owned))
}

/// `backend.daemon.workspace.status(ws)` of the Workspace at `path`: for a
/// writeback Workspace a daemon Drain first (a refused one is `drain`, its
/// message), then the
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
    // a writeback Workspace (its Ready receipt's bit 16) is drained first,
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
        fields.extend(changes_of(&status, &changes));
    }
    Ok(value)
}

/// A status's `changes`, `partial`, `next` and its activity's phase and start, from
/// the daemon's changed-path read (`found`). The phase and start are kept
/// only while the activity that read observed is the Status record's.
fn changes_of(
    status: &layerfs_protocol::daemon::WorkspaceStatus,
    found: &SdkValue,
) -> Vec<(String, SdkValue)> {
    let held = |name: &str| found.get(name).cloned().unwrap_or_default();
    let mut fields = vec![
        ("changes".to_owned(), held("entries")),
        ("partial".to_owned(), held("partial")),
        ("next".to_owned(), held("next")),
    ];
    if found.get_text("activity") == Some(format!("{:?}", status.activity).as_str()) {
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
    let (reply, telemetry) = match detail {
        true => workspace.commit_traced(request, layerfs_home::record::token::random()?),
        false => workspace.commit_with(request).map(|reply| (reply, None)),
    }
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

/// How long unmount's Workspace status probe waits for the daemon. After
/// slot reclamation the ordinary path succeeds; a truly exhausted daemon
/// returns `Capacity` in bounded time instead of blocking behind the guard.
const UNMOUNT_STATUS_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// `workspace.unmount(ws, { discard?, force? })` of the Workspace at
/// `path`: the daemon's answer. It is refused `Busy` while a command of the
/// Workspace runs; `force` cancels them first (D-10). A stale command
/// record is removed and logged. Its folder (`workspace/<id>/`) goes with
/// it. With no daemon of its Store running in the Sandbox (none recorded,
/// or the recorded one does not answer while the Sandbox's environment
/// runs), the Workspace is closed instead: the records it left and the
/// overlay the gone daemon left of it go, whatever it holds (one-root
/// §3.4a), settled as this unmount settles them: `Busy` while a command
/// runs or its mount point is still mounted, `force` cancelling and
/// clearing first
/// ([`forget_orphan`](layerfs_sandbox::record::discovery::forget_orphan)).
pub fn unmount(host: &Host, path: Option<&str>, discard: bool, force: bool) -> Outcome {
    let path = required(path, "path")?;
    // its daemon definitively gone: it is closed with that daemon's
    // Workspaces, its stale mount detached first (one-root §3.4a)
    let directory = layerfs_sandbox::record::discovery::sandbox_dir(host).ok();
    if let Some(directory) = directory.as_deref().filter(|directory| directory.is_dir()) {
        let _guard = layerfs_store::data::project::record::discovery::guard(directory)?;
        if let Some(reclaimed) =
            super::unmount::reclaim_if_gone(host, directory, |record| record.path() == Some(path))?
        {
            layerfs_sandbox::record::unmount_guard::record_unmounted(
                &reclaimed.file,
                path,
                reclaimed.record.name(),
                force,
            )?;
            return values::unmounted_reclaimed(&reclaimed.store, &reclaimed.handed);
        }
    }
    let state = match sandbox(host) {
        Ok(state) => state,
        // No daemon of its Store runs here: it ended or crashed, and the
        // Workspace with it. The records it left are forgotten with its
        // overlay, so the Workspace leaves `workspace list`.
        Err(refusal) if super::unmount::orphaned(host, &refusal) => {
            return super::unmount::forget_or_replay(
                host,
                directory.as_deref(),
                path,
                force,
                refusal,
            );
        }
        Err(refusal) => return Err(refusal),
    };
    // The daemon's ownership of this entry, from a refresh before the first
    // `find` (#538 items 1-2): a cached SandboxState may be stale, and a
    // crashed attempt's record must not be answered from the record alone.
    let presence = layerfs_sandbox::record::discovery::refresh_within(&state, UNMOUNT_STATUS_WAIT)?;
    let entry_missing = presence.get(path).copied()
        != Some(layerfs_sandbox::record::discovery::EntryPresence::Present);
    if entry_missing {
        // The daemon no longer owns the entry: the terminal write belongs
        // here, after the refresh and before `begin`, under the record's
        // exclusive lease (#538 item 3). `find`/`inspect` stay read-only.
        layerfs_sandbox::record::unmount_guard::terminalize_missing(&state, path)?;
    }
    if let Some(value) = layerfs_sandbox::record::unmount_guard::find(&state, path)? {
        if !layerfs_sandbox::record::unmount_guard::admits(&value, force) {
            return layerfs_sandbox::record::unmount_guard::repeat(&value);
        }
    }
    let guard = layerfs_store::data::project::record::discovery::guard(&state.directory)?;
    // Another process may have registered while this call waited for the
    // short admission section. Check again before sending anything.
    if let Some(value) = layerfs_sandbox::record::unmount_guard::find(&state, path)? {
        if !layerfs_sandbox::record::unmount_guard::admits(&value, force) {
            return layerfs_sandbox::record::unmount_guard::repeat(&value);
        }
    }
    // An `Unattached` entry (an export already torn down, or a crash before
    // Close) is `Present` but has no Ready row in the mount table; its record
    // still names the token a force may dial (#538 item 4).
    let token = match state.unmount_token(path) {
        Ok(token) => token,
        Err(error) if error.code == "NotMounted" => {
            match layerfs_sandbox::record::discovery::workspace_token(&state, path)? {
                Some(token) => token,
                None => return Err(error),
            }
        }
        Err(error) => return Err(error),
    };
    // its running commands (D-10): `Busy`, or with `force` cancelled first
    let wsid = layerfs_protocol::sdk::hex(&token.workspace.to_bytes());
    let unreached = &mut layerfs_sandbox::exec::settle::unreached;
    layerfs_sandbox::exec::settle::settle(
        &state.directory,
        &state.id,
        Some(&wsid),
        force,
        unreached,
    )?;
    // One short deadline, not the full admission wait: a Workspace unmount
    // must not hold the folder guard while a refusing daemon keeps the
    // ordinary 60 s control wait running (#540).
    layerfs_sandbox::record::discovery::refresh_within(&state, UNMOUNT_STATUS_WAIT)?;
    // the daemon's kernel probe answers Busy for a process still holding it
    let attempt = layerfs_sandbox::record::unmount_guard::begin(&state, token, path, force)?;
    drop(guard);
    // Only this Workspace's lease remains held. Other Workspaces and
    // processes can take Sandbox ownership while the daemon helper waits.
    let mut sent = false;
    let mut unanswered = false;
    let outcome = (|| {
        let mut control = state.controls.lend()?;
        sent = true;
        let mut api = workspace(&mut control);
        // A request whose sending was never attempted reached no daemon:
        // the attempt's record is undone like a call that never connected.
        // One that was attempted may have run; without an answer, only a
        // pre-depart attempt may be restored (`finish` below).
        let mut answered = |failure: Box<layerfs_sandbox::OperationFailure>| {
            if let OperationCause::Exchange(exchange) = &failure.cause {
                if exchange.attempted {
                    unanswered = true;
                } else {
                    sent = false;
                }
            }
            refusal::failure(failure)
        };
        // Forced: one abort write ends the connection, also after a normal
        // unmount stalled at Join; uncommitted changes are dropped.
        if force {
            match api.unmount(token, true).map_err(&mut answered)? {
                Some(outcome) => Ok(values::force_unmounted(&outcome)),
                None => values::unmounted(&Unmounted::Closed),
            }
        } else {
            match api.unmount_checked(token, discard) {
                Ok(answer) => values::unmounted(&answer),
                Err(error) => Err(answered(error)),
            }
        }
    })();
    let outcome = match outcome {
        // Only an admission refusal may be folded: the daemon answers
        // `Missing` there when the entry is already gone, which is a settled
        // terminal. A post-detach `Missing` (for example a logical Close)
        // stays a refusal for `finish`, which decides between the terminal
        // and the restored prior.
        Err(error)
            if error.code == "Missing" && error.detail.get_text("phase") == Some("admission") =>
        {
            Ok(SdkValue::map([("kind", SdkValue::text("Unmounted"))]))
        }
        other => other,
    };
    // A daemon that already tore the entry down and then lost the connection
    // leaves no entry behind: the refresh after the lost answer is the fact
    // that separates a post-depart attempt (terminal) from a pre-depart one
    // (restore the prior, #538 item 3).
    let detached = if unanswered {
        layerfs_sandbox::record::discovery::refresh_within(&state, UNMOUNT_STATUS_WAIT)
            .map(|presence| {
                presence.get(path).copied()
                    != Some(layerfs_sandbox::record::discovery::EntryPresence::Present)
            })
            .unwrap_or(false)
    } else {
        false
    };
    // Preserve the daemon's known outcome before any discovery-lock wait.
    // A file/cleanup failure is separate from an already successful detach.
    let publication = if !sent {
        layerfs_sandbox::record::unmount_guard::cancel(&attempt).map(|()| false)
    } else {
        layerfs_sandbox::record::unmount_guard::finish(
            &attempt, path, &outcome, unanswered, detached,
        )
    };
    let terminal = match publication {
        Ok(terminal) => terminal,
        Err(error) => {
            return layerfs_sandbox::record::unmount_guard::cleanup_failure(outcome, error)
        }
    };
    let outcome = match outcome {
        Err(refusal) if refusal.code == "Dirty" => Err(dirty(&state, path, refusal)),
        Err(refusal)
            if refusal.code == "Busy"
                && refusal.detail.get_text("phase") == Some("unmount:kernel") =>
        {
            Err(super::busy::attach_holders(path, refusal))
        }
        other => other,
    };
    if outcome.is_ok() || terminal {
        let group = state.runtime().ok();
        let cleanup = (|| {
            let _guard = layerfs_store::data::project::record::discovery::guard(&state.directory)?;
            let _sandbox = layerfs_sandbox::record::lock_in(&state.directory, &state.id)?;
            let record = layerfs_sandbox::record::discovery::workspace_file(&state, token);
            match std::fs::remove_file(&record) {
                Ok(()) => layerfs_home::record::generation::moved_above(&record),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(failed(error)),
            }
            // its folder, with any command record left in it
            let folder = layerfs_sandbox::record::exec::workspace_dir(&state.directory, &wsid);
            match std::fs::remove_dir_all(folder) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    return Err(failed(error))
                }
                _ => {}
            }
            // its commands' output files, beside the daemon's log
            if let Some(runtime) = &group {
                layerfs_sandbox::exec::output::remove(
                    &layerfs_sandbox::backend::select::scratch(runtime),
                    &wsid,
                )?;
            }
            lock(&state.mounts)?.remove(path);
            Ok(())
        })();
        if let Err(error) = cleanup {
            return layerfs_sandbox::record::unmount_guard::cleanup_failure(outcome, error);
        }
        // Its command group goes after the guards above are dropped: removing a
        // cgroup waits on the kernel's one cgroup lock (N1); best effort.
        let _ = group.as_ref().map(|rt| rt.forget_workspace(&wsid));
    }
    outcome
}

/// A Dirty refusal of the Workspace at `path`, with what [`dirty_fields`]
/// lists from one bounded overlay read and V22-7's fix.
fn dirty(
    state: &layerfs_sandbox::lifecycle::registry::SandboxState,
    path: &str,
    refusal: SdkRefusal,
) -> SdkRefusal {
    let read = state
        .controls
        .lend()
        .and_then(|mut control| changed(&mut control, path, Listing::default()));
    layerfs_home::reply::outcome::with_fix(
        dirty_fields(refusal, read.ok().as_ref()),
        format!(
            "layerfs workspace commit {}:{}",
            shell_word(&state.id),
            shell_word(&path_name(state, path))
        ),
    )
}

/// The fields a Dirty `refusal` names for the next call, as `workspace
/// status`'s short form lists them (call surface 2.0): `changes` (the first
/// [`layerfs_home::reply::values::SHOWN`] entries of the overlay read `read`, each `{ path, change,
/// type }`, `type` left out for a file), `changes_count` only beside a cut
/// list (RC-A F3), and `pending_merge`. With no read, the daemon's own
/// paths stand, each as `{ path }`. The message counts the same changes
/// the fields list, "or more" when the list is cut: the daemon's own
/// paths stop at 256, so their number is no count.
pub fn dirty_fields(mut refusal: SdkRefusal, read: Option<&SdkValue>) -> SdkRefusal {
    let (entries, partial) = match read.and_then(|found| found.get("entries")) {
        Some(SdkValue::List(entries)) => (
            entries.iter().map(status_entry).collect(),
            read.is_some_and(|found| found.get_bool("partial")),
        ),
        _ => match refusal.detail.get("changed") {
            Some(SdkValue::List(paths)) => (
                (paths.iter())
                    .map(|path| SdkValue::map([("path", path.clone())]))
                    .collect(),
                refusal.detail.get_bool("truncated"),
            ),
            _ => (Vec::new(), false),
        },
    };
    let pending = refusal.detail.get_bool("pendingMerge");
    let more = if partial { " or more" } else { "" };
    refusal.message = format!(
        "{}{more} uncommitted change(s); unmount with discard to drop them",
        entries.len()
    );
    let (shown, count) = layerfs_home::reply::values::shown(entries, 0, partial);
    let mut refusal = with_next(refusal, "changes", shown);
    if count != SdkValue::Null {
        refusal = with_next(refusal, "changes_count", count);
    }
    with_next(refusal, "pending_merge", SdkValue::Bool(pending))
}

/// One change as `workspace status`'s short form shows it: `type` left
/// out when it is `file`, the usual type.
fn status_entry(entry: &SdkValue) -> SdkValue {
    match entry {
        SdkValue::Map(fields) => SdkValue::Map(
            (fields.iter())
                .filter(|(name, value)| !(name == "type" && *value == SdkValue::text("file")))
                .cloned()
                .collect(),
        ),
        other => other.clone(),
    }
}

/// The name of the Workspace at `path` in its Sandbox's records, else its
/// path.
fn path_name(state: &layerfs_sandbox::lifecycle::registry::SandboxState, path: &str) -> String {
    (layerfs_sandbox::record::discovery::workspaces(&state.directory)
        .ok()
        .into_iter()
        .flatten())
    .find(|(_, record)| record.path() == Some(path))
    .and_then(|(_, record)| record.name().map(str::to_owned))
    .unwrap_or_else(|| path.to_owned())
}
