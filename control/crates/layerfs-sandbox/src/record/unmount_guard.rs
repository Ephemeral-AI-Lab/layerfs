//! Workspace-scoped unmount ownership, recorded beside the Workspace's
//! record (`workspace/<id>.unmount`); the Sandbox's guard is held only at
//! admission and shared-record cleanup, never during the daemon's helper wait.
//! Mount paths are unique within one daemon lifetime; Sandbox removal clears
//! the terminal records before that directory can be reused.
//!
//! The record is JSON in the version its `v` field names.
//!
//! - Version 0 (no `v`) has `state`, `startedMs`, `path`, `code`, `message`
//!   and `detail`, and nothing else. It predates any forced attempt.
//! - Version 1 ([`VERSION`]) adds `forced`, whether this attempt was started
//!   with `force`, optional `name` (the Workspace name when known), and — in a
//!   published result — `stage`, the daemon's own retained teardown stage
//!   (`Null` when the failure never got a daemon answer). All are extra
//!   fields: a version-0 reader reads the version-0 fields unchanged and
//!   ignores them, which is what `tests/unmount_record.rs` checks.
//! - A record whose `v` is above [`VERSION`] is answered as it stands and is
//!   never forceable: the only step that could destroy unknown custody is the
//!   one this version does not take. Every reader keeps answering version-0
//!   records exactly as before.
//!
//! A published `Retained` result keeps the daemon's refusal detail. Where
//! that detail says a forced abort was written and its detach refused
//! `Busy` at `Detach`, the record is [`retryable`]: a later unmount or force
//! is sent again rather than answered from the record (#538).
//!
//! The machine unmount refreshes before its first `find` and, when the
//! daemon no longer owns the entry, writes a detached terminal under the
//! exclusive `.unmount-lock` ([`terminalize_missing`]); `inspect`/`find`
//! stay non-dialing readers.
use crate::lifecycle::registry::SandboxState;
use crate::record::{discovery, WorkspaceRecord};
use layerfs_home::reply::outcome::{failed, refused, Outcome};
use layerfs_protocol::daemon::WorkspaceToken;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::{
    fs::{File, OpenOptions},
    os::unix::fs::OpenOptionsExt,
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

/// The record version this build writes and the newest one it forces.
const VERSION: i64 = 1;

fn millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}
fn record(state: &SandboxState, token: WorkspaceToken) -> PathBuf {
    discovery::workspace_file(state, token).with_extension("unmount")
}
struct Lease(File);
impl Drop for Lease {
    fn drop(&mut self) {
        layerfs_home::lock::flock::unlock(&self.0);
    }
}
fn lease(path: &std::path::Path, exclusive: bool) -> Result<Option<Lease>, SdkRefusal> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(failed)?;
    layerfs_store::data::project::record::discovery::private(path, false)?;
    if layerfs_home::lock::flock::try_lock(&file, exclusive).map_err(failed)? {
        Ok(Some(Lease(file)))
    } else {
        Ok(None)
    }
}
/// Explicit unlock matters when a concurrent fork inherited the descriptor.
pub struct Attempt {
    _lease: Lease,
    path: PathBuf,
    started: i64,
    forced: bool,
    name: Option<String>,
    /// The record this attempt replaced, put back when the attempt has no
    /// effect of its own (see [`restore`]).
    prior: Option<SdkValue>,
}
fn result(value: &SdkValue) -> Outcome {
    if value.get_text("state") == Some("Unmounted") {
        return Ok(SdkValue::map([("kind", SdkValue::text("Unmounted"))]));
    }
    let detail = SdkValue::map([
        ("state", SdkValue::text("Retained")),
        (
            "elapsedMs",
            SdkValue::Int(
                millis()
                    .saturating_sub(value.get_int("startedMs").unwrap_or(millis()))
                    .max(0),
            ),
        ),
        ("original", value.get("detail").cloned().unwrap_or_default()),
    ]);
    Err(SdkRefusal {
        code: value.get_text("code").unwrap_or("Unknown").into(),
        message: value
            .get_text("message")
            .unwrap_or("unmount outcome retained")
            .into(),
        detail,
    })
}
pub(crate) fn progress(value: &SdkValue, active: bool) -> SdkRefusal {
    let elapsed = millis()
        .saturating_sub(value.get_int("startedMs").unwrap_or(millis()))
        .max(0);
    SdkRefusal {
        code: if active { "Busy" } else { "Unknown" }.into(),
        message: if active {
            format!("Workspace is Unmounting; waited {elapsed}ms")
        } else {
            format!("unmount caller ended without publishing its result after {elapsed}ms; inspect daemon custody, do not resend")
        },
        detail: SdkValue::map([
            (
                "state",
                SdkValue::text(if active { "Unmounting" } else { "Retained" }),
            ),
            ("elapsedMs", SdkValue::Int(elapsed)),
        ]),
    }
}
pub(crate) fn observed(path: &std::path::Path) -> Result<Option<SdkValue>, SdkRefusal> {
    match layerfs_store::data::project::record::discovery::load(path) {
        Ok(value) => Ok(Some(value)),
        Err(_) if !path.exists() => Ok(None),
        Err(error) => Err(error),
    }
}
/// Consulted before token lookup, including when another process removed
/// the Workspace record. Does not acquire the Sandbox guard or dial daemon.
fn inspect(path: &std::path::Path) -> Result<Option<SdkValue>, SdkRefusal> {
    let Some(value) = observed(path)? else {
        return Ok(None);
    };
    if value.get_text("state") != Some("Unmounting") {
        return Ok(Some(value));
    }
    let available = lease(&path.with_extension("unmount-lock"), false)?;
    // Publication may have completed between our read and lease acquisition.
    let latest = observed(path)?;
    match latest {
        Some(latest) if latest.get_text("state") != Some("Unmounting") => Ok(Some(latest)),
        None => Ok(None),
        Some(_) if available.is_none() => Err(progress(&value, true)),
        Some(_) => {
            let error = progress(&value, false);
            Ok(Some(SdkValue::map([
                ("v", value.get("v").cloned().unwrap_or_default()),
                ("state", SdkValue::text("Retained")),
                (
                    "startedMs",
                    value.get("startedMs").cloned().unwrap_or_default(),
                ),
                ("path", value.get("path").cloned().unwrap_or_default()),
                (
                    "forced",
                    value
                        .get("forced")
                        .cloned()
                        .unwrap_or(SdkValue::Bool(false)),
                ),
                ("code", SdkValue::text(error.code)),
                ("message", SdkValue::text(error.message)),
                ("detail", error.detail),
            ])))
        }
    }
}
/// Refuses while an unmount of the Workspace whose unmount record is
/// `record` is in flight (`Unmounting`, its lease held by its caller): the
/// refusal [`inspect`] answers then. Any other record, or none, admits:
/// what forgets a Workspace whose daemon no longer runs
/// (`discovery::forget_orphan`) checks this first.
pub(crate) fn in_flight(record: &std::path::Path) -> Result<(), SdkRefusal> {
    inspect(record).map(drop)
}
/// The entries of the Sandbox's `workspace/` folder; none before its first
/// Workspace.
fn unmounts(state: &SandboxState) -> Result<Vec<std::io::Result<std::fs::DirEntry>>, SdkRefusal> {
    unmounts_in(&state.directory)
}
/// [`unmounts`] of Sandbox folder `directory`.
fn unmounts_in(
    directory: &std::path::Path,
) -> Result<Vec<std::io::Result<std::fs::DirEntry>>, SdkRefusal> {
    match std::fs::read_dir(directory.join("workspace")) {
        Ok(entries) => Ok(entries.collect()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(failed(error)),
    }
}
pub fn check(state: &SandboxState, path: &str) -> Result<(), SdkRefusal> {
    if let Some(value) = find(state, path)? {
        if value.get_text("state") == Some("Unmounted") {
            return Err(refused("NotMounted", "Workspace already unmounted"));
        }
        return result(&value).map(drop);
    }
    Ok(())
}
pub fn find(state: &SandboxState, path: &str) -> Result<Option<SdkValue>, SdkRefusal> {
    // Steady-state token/directory lookups already have a token: avoid a
    // directory scan proportional to the lifetime's completed unmounts.
    let known = layerfs_home::lock::mutex::lock(&state.mounts)?
        .get(path)
        .map(|mount| mount.workspace.bound.token);
    if let Some(token) = known {
        return inspect(&record(state, token));
    }
    find_in(&state.directory, path)
}
/// [`check`] in Sandbox folder `directory`, with no live Sandbox: a caller
/// that sends the Workspace's command to its machine (#535 G4).
pub fn check_in(directory: &std::path::Path, path: &str) -> Result<(), SdkRefusal> {
    if let Some(value) = find_in(directory, path)? {
        if value.get_text("state") == Some("Unmounted") {
            return Err(refused("NotMounted", "Workspace already unmounted"));
        }
        return result(&value).map(drop);
    }
    Ok(())
}
/// [`find`] by scanning Sandbox folder `directory`'s unmount records.
pub fn find_in(directory: &std::path::Path, path: &str) -> Result<Option<SdkValue>, SdkRefusal> {
    for entry in unmounts_in(directory)? {
        let entry = entry.map_err(failed)?;
        if entry.path().extension().is_some_and(|ext| ext == "unmount") {
            if let Some(value) = observed(&entry.path())? {
                if value.get_text("path") == Some(path) {
                    return inspect(&entry.path());
                }
            }
        }
    }
    Ok(None)
}
/// The machine's terminal write for a Workspace the refresh found
/// `EntryPresence::Missing` (#538 item 3): hold the exclusive
/// `.unmount-lock`, re-read the record, and publish
/// `{state:Unmounted, detail:{detached:true}}`; the terminal path removes
/// `workspace/<id>.json`. Read-only when another attempt holds the lease,
/// the record names another path or Store, or it is already terminal.
pub fn terminalize_missing(state: &SandboxState, path: &str) -> Result<bool, SdkRefusal> {
    for entry in unmounts(state)? {
        let entry = entry.map_err(failed)?;
        if entry.path().extension().is_none_or(|ext| ext != "unmount") {
            continue;
        }
        let Some(found) = observed(&entry.path())? else {
            continue;
        };
        if found.get_text("path") != Some(path) {
            continue;
        }
        let file = entry.path();
        let Some(_lease) = lease(&file.with_extension("unmount-lock"), true)? else {
            // Another attempt is publishing it; `find` answers its progress.
            continue;
        };
        // Re-read under the lease: the record may have changed while the
        // refresh ran, and only the record read here is written.
        let Some(value) = observed(&file)? else {
            continue;
        };
        if value.get_text("path") != Some(path) {
            continue;
        }
        let json = file.with_extension("json");
        // A record of another Store's Workspace is not this daemon's entry.
        let mut ws_name = value.get_text("name").map(str::to_owned);
        if json.exists() {
            if let Some(record) = WorkspaceRecord::read(&json)? {
                if record.store() != Some(state.store.as_str()) {
                    continue;
                }
                if ws_name.is_none() {
                    ws_name = record.name().map(str::to_owned);
                }
            }
        }
        if value.get_text("state") != Some("Unmounted") {
            let started = value.get_int("startedMs").unwrap_or_else(millis);
            let forced = value
                .get("forced")
                .cloned()
                .unwrap_or(SdkValue::Bool(false));
            let version = value.get("v").cloned().unwrap_or(SdkValue::Int(VERSION));
            let mut fields = vec![
                ("v".to_owned(), version),
                ("state".to_owned(), SdkValue::text("Unmounted")),
                ("startedMs".to_owned(), SdkValue::Int(started)),
                ("path".to_owned(), SdkValue::text(path)),
                ("forced".to_owned(), forced),
                (
                    "detail".to_owned(),
                    SdkValue::map([("detached", SdkValue::Bool(true))]),
                ),
            ];
            if let Some(name) = ws_name {
                fields.push(("name".to_owned(), SdkValue::text(name)));
            }
            layerfs_store::data::project::record::discovery::save(&file, SdkValue::Map(fields))?;
        }
        remove_workspace_json(&json)?;
        // A Workspace terminalized here had no unmount clean-up: its commands'
        // output files and its command group go here too, best effort, so one
        // empty group is not left until the Sandbox ends (N4). The id is the
        // record file's name.
        if let (Some(wsid), Ok(runtime)) = (
            json.file_stem().and_then(|name| name.to_str()),
            state.runtime(),
        ) {
            let _ = crate::exec::output::remove(&crate::backend::select::scratch(runtime), wsid);
            runtime.forget_workspace(wsid);
        }
        return Ok(true);
    }
    Ok(false)
}
/// Remove the `workspace/<id>.json` of a terminal record, moving the folder's
/// generation the way a successful unmount does.
fn remove_workspace_json(json: &std::path::Path) -> Result<(), SdkRefusal> {
    match std::fs::remove_file(json) {
        Ok(()) => {
            layerfs_home::record::generation::moved_above(json);
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(failed(error)),
    }
}
/// Closing a running Sandbox may not race a registered terminal operation.
///
/// The paths split by what a non-force close may do with them: `recoverable`
/// holds the terminal records only (nothing can dial them again, so their
/// custody may go with the Sandbox); `dialable` holds the records a later
/// call still sends (`admits(.., true)`), which the close unions into the
/// mounts it reports so their custody is not deleted (#538).
pub fn check_all(state: &SandboxState) -> Result<(Vec<String>, Vec<String>), SdkRefusal> {
    let mut recoverable = Vec::new();
    let mut dialable = Vec::new();
    for entry in unmounts(state)? {
        let entry = entry.map_err(failed)?;
        if entry.path().extension().is_none_or(|ext| ext != "unmount") {
            continue;
        }
        // The raw record first: a crashed attempt (`Unmounting`, its lease
        // released) must never be read through `inspect`, which would
        // synthesize a terminal `Retained` shape and let the close delete a
        // pending unmount.
        let Some(value) = observed(&entry.path())? else {
            continue;
        };
        // The lease is probed for every record, whatever its state: even a
        // published result may still be cleaning its Workspace record, and
        // Close must not delete/reuse the Sandbox directory in that short
        // interval while the original lease is held.
        if !lease_free(&entry.path())? {
            return Err(progress(&value, true));
        }
        if value.get_text("state") == Some("Unmounting") {
            return Err(progress(&value, false));
        }
        if value.get_text("state") != Some("Retained") {
            continue;
        }
        let path = layerfs_home::reply::values::text(&value, "path")?.to_owned();
        if admits(&value, true) {
            dialable.push(path);
        } else {
            recoverable.push(path);
        }
    }
    Ok((recoverable, dialable))
}

/// What one caller-recorded Workspace path is to a close (#538): it may
/// refuse the close, be terminal (nothing left to keep), still be dialable
/// (its custody must survive), or have no unmount record at all (a live
/// mount, which cannot be proven terminal).
#[derive(Debug)]
pub(crate) enum Held {
    /// The record refuses the close with its own progress answer.
    Refuse(SdkRefusal),
    /// A terminal record: no custody can be dialed again.
    Terminal,
    /// A record a later call may still dial.
    Dialable,
    /// No unmount record names it.
    Mounted,
}
/// What `path` is for a close, read from its raw record and lease without
/// `find_in`/`inspect`: a crashed attempt's `Unmounting` is never mistaken
/// for a terminal one, and a live mount with no record is kept.
pub(crate) fn held(directory: &std::path::Path, path: &str) -> Result<Held, SdkRefusal> {
    for entry in unmounts_in(directory)? {
        let entry = entry.map_err(failed)?;
        if entry.path().extension().is_none_or(|ext| ext != "unmount") {
            continue;
        }
        let Some(value) = observed(&entry.path())? else {
            continue;
        };
        if value.get_text("path") != Some(path) {
            continue;
        }
        let free = lease_free(&entry.path())?;
        if !free || value.get_text("state") == Some("Unmounting") {
            return Ok(Held::Refuse(progress(&value, !free)));
        }
        return Ok(if admits(&value, true) {
            Held::Dialable
        } else {
            Held::Terminal
        });
    }
    Ok(Held::Mounted)
}
/// Whether the record at `record` (a `workspace/<id>.unmount`) holds no
/// lease: a free one has no attempt in progress.
pub(crate) fn lease_free(record: &std::path::Path) -> Result<bool, SdkRefusal> {
    Ok(lease(&record.with_extension("unmount-lock"), false)?.is_some())
}
pub fn forceable(value: &SdkValue) -> bool {
    // Only a record the daemon itself answered `Retained` at `Detach` may be
    // replaced by `force`: it holds an export whose client unmount was not
    // established, and the one forced client unmount is what finishes it. The
    // daemon's own guard remains the real gate, and a refusal answers with
    // the record it holds. A record that is still `Unmounting` (its caller
    // ended without publishing), one the machine wrote after a send or
    // connect failure or a refusal before any effect (code `Failed` without
    // the daemon's `stage`), one kept at another stage, one already forced,
    // and a record written before this field existed keep their answer.
    value.get_text("state") == Some("Retained")
        && value.get_int("v") == Some(VERSION)
        && value.get("forced") == Some(&SdkValue::Bool(false))
        && value.get_text("code") == Some("Failed")
        && value.get_text("stage") == Some(FORCEABLE_STAGE)
}
/// The daemon's retained stage one forced client unmount can still finish:
/// an NFS export kept because its client unmount was not established
/// (`ExportKept::forceable` in the daemon). Any other stage keeps its answer.
const FORCEABLE_STAGE: &str = "Detach";
/// Whether a later unmount or force may send the record's Workspace to the
/// daemon again instead of answering the record: a forced teardown whose
/// abort was written and whose one detach did not happen, either refused
/// `EBUSY` while a process held the mount (#538) or failed otherwise, as an
/// NFS client unmount that could not reach its mount point (#1230). The
/// daemon then asks only for that detach again, and only when it can
/// (`Kept::retryable`, `ExportKept::restartable` there: a helper still
/// running never qualifies); its own guard stays the gate.
pub fn retryable(value: &SdkValue) -> bool {
    let original = value.get("detail");
    let detail = |key| original.and_then(|detail| detail.get_text(key));
    value.get_text("state") == Some("Retained")
        && value.get_int("v") == Some(VERSION)
        && value.get_text("code") == Some("Failed")
        && value.get_text("stage") == Some(FORCEABLE_STAGE)
        && detail("abort") == Some("Written")
        && matches!(detail("detach"), Some("Busy" | "Failed"))
}
/// Whether an unmount (`force` when forced) is sent for a Workspace that
/// has a terminal record `value`, instead of answering that record.
pub fn admits(value: &SdkValue, force: bool) -> bool {
    retryable(value) || (force && forceable(value))
}

/// Called under the Sandbox guard, after all before-effect checks.
pub fn begin(
    state: &SandboxState,
    token: WorkspaceToken,
    path: &str,
    forced: bool,
) -> Result<Attempt, SdkRefusal> {
    let name = WorkspaceRecord::read(&discovery::workspace_file(state, token))
        .ok()
        .flatten()
        .and_then(|record| record.name().map(str::to_owned));
    begin_at_named(record(state, token), path, name, forced)
}
/// [`begin`] at the record file `path_record` (a Workspace's
/// `workspace/<id>.unmount`), holding its lease and replacing the record it
/// found with this attempt's `Unmounting` record.
pub fn begin_at(path_record: PathBuf, path: &str, forced: bool) -> Result<Attempt, SdkRefusal> {
    begin_at_named(path_record, path, None, forced)
}
fn begin_at_named(
    path_record: PathBuf,
    path: &str,
    name: Option<String>,
    forced: bool,
) -> Result<Attempt, SdkRefusal> {
    let file = lease(&path_record.with_extension("unmount-lock"), true)?
        .ok_or_else(|| refused("Busy", "Workspace is Unmounting"))?;
    let prior = observed(&path_record)?;
    let name = name.or_else(|| {
        prior
            .as_ref()
            .and_then(|value| value.get_text("name").map(str::to_owned))
    });
    let attempt = Attempt {
        _lease: file,
        prior,
        path: path_record,
        started: millis(),
        forced,
        name,
    };
    let mut fields = vec![
        ("v".to_owned(), SdkValue::Int(VERSION)),
        ("state".to_owned(), SdkValue::text("Unmounting")),
        ("startedMs".to_owned(), SdkValue::Int(attempt.started)),
        ("path".to_owned(), SdkValue::text(path)),
        ("forced".to_owned(), SdkValue::Bool(attempt.forced)),
    ];
    if let Some(name) = &attempt.name {
        fields.push(("name".to_owned(), SdkValue::text(name)));
    }
    layerfs_store::data::project::record::discovery::save(&attempt.path, SdkValue::Map(fields))?;
    Ok(attempt)
}
/// Undo this attempt's own record: what it replaced comes back, or the file
/// goes when there was none. A forced attempt admitted over an earlier record
/// that answers `Busy` or `Dirty` changed nothing (nor did a refusal of
/// [`BEFORE_EFFECT`]), so the earlier record —
/// possibly one that says "do not resend" — must not be lost with it. A call
/// that sent nothing is the same case.
fn restore(attempt: &Attempt) -> Result<(), SdkRefusal> {
    match &attempt.prior {
        Some(prior) => {
            layerfs_store::data::project::record::discovery::save(&attempt.path, prior.clone())
        }
        None => std::fs::remove_file(&attempt.path).map_err(failed),
    }
}
/// The daemon's phases of a refusal before any teardown effect: a writeback
/// mount's drain or its unreported write-out failure, an operation not
/// admitted (`admission`, which includes retained Commit custody its one
/// resolution did not settle), a forced unmount refused for that custody or
/// before its admission/capability, a logical Close the caller can still
/// retry (`force:close`, only a pre-detach entry), and the registry lock
/// itself (`registry`, a poison after the status probe). The Workspace
/// still serves, and the next call must reach the daemon, whose own guards
/// decide it. `force:detached` is post-detach and deliberately absent: the
/// record becomes the detached terminal instead.
const BEFORE_EFFECT: [&str; 8] = [
    "unmount:drain",
    "unmount:writeback",
    "admission",
    "force:admission",
    "force:capability",
    "force:custody",
    "force:close",
    "registry",
];
/// An answer that left the Workspace as it was.
fn unchanged(error: &SdkRefusal) -> bool {
    matches!(error.code.as_str(), "Busy" | "Dirty")
        || error
            .detail
            .get_text("phase")
            .is_some_and(|phase| BEFORE_EFFECT.contains(&phase))
}
/// Write the detached terminal a call that already left the kernel's
/// ownership ends in: `{state:Unmounted, detail:{detached:true}}`.
fn terminal(attempt: &Attempt, path: &str) -> Result<(), SdkRefusal> {
    let mut fields = vec![
        ("v".to_owned(), SdkValue::Int(VERSION)),
        ("state".to_owned(), SdkValue::text("Unmounted")),
        ("startedMs".to_owned(), SdkValue::Int(attempt.started)),
        ("path".to_owned(), SdkValue::text(path)),
        ("forced".to_owned(), SdkValue::Bool(attempt.forced)),
        (
            "detail".to_owned(),
            SdkValue::map([("detached", SdkValue::Bool(true))]),
        ),
    ];
    if let Some(name) = &attempt.name {
        fields.push(("name".to_owned(), SdkValue::text(name)));
    }
    layerfs_store::data::project::record::discovery::save(&attempt.path, SdkValue::Map(fields))
}
/// Publish while the Workspace lease prevents another terminal request.
/// No Sandbox guard is needed to replace this attempt's own result file.
///
/// `unanswered` marks an exchange the daemon never answered (`Send`,
/// `Validate` or `Receive` after the request was attempted); `detached` says
/// the attempt had already left the kernel's ownership (the daemon entry is
/// gone). Only a pre-depart attempt without an answer restores the record it
/// replaced; a post-depart one, or a daemon phase `force:detached`, writes
/// the detached terminal and returns `true`, so the caller removes the
/// `<id>.json` witness like a successful teardown.
pub fn finish(
    attempt: &Attempt,
    path: &str,
    outcome: &Outcome,
    unanswered: bool,
    detached: bool,
) -> Result<bool, SdkRefusal> {
    if let Err(error) = outcome {
        // A post-detach Close/depart failure is not a restore: the kernel
        // ownership is already gone (phase `force:detached`, outside
        // `BEFORE_EFFECT`).
        if error.detail.get_text("phase") == Some("force:detached") {
            terminal(attempt, path)?;
            return Ok(true);
        }
        // A refusal before any effect, or an unanswered pre-depart attempt,
        // leaves the Workspace as it was: its prior record (with its
        // retryable facts, when it had them) answers the next call.
        if unchanged(error) || (unanswered && !detached) {
            restore(attempt)?;
            return Ok(false);
        }
        if unanswered {
            terminal(attempt, path)?;
            return Ok(true);
        }
    }
    let (state, code, message, detail) = match outcome {
        Ok(_) => ("Unmounted", "", "", SdkValue::Null),
        Err(error) => (
            "Retained",
            error.code.as_str(),
            error.message.as_str(),
            error.detail.clone(),
        ),
    };
    // The daemon's own retained stage, when it answered one; `Null` for a
    // failure that never got that answer (see [`forceable`]).
    let stage = match outcome {
        Ok(_) => SdkValue::Null,
        Err(error) => error.detail.get("stage").cloned().unwrap_or(SdkValue::Null),
    };
    let mut fields = vec![
        ("v".to_owned(), SdkValue::Int(VERSION)),
        ("state".to_owned(), SdkValue::text(state)),
        ("startedMs".to_owned(), SdkValue::Int(attempt.started)),
        ("path".to_owned(), SdkValue::text(path)),
        ("forced".to_owned(), SdkValue::Bool(attempt.forced)),
        ("stage".to_owned(), stage),
        ("code".to_owned(), SdkValue::text(code)),
        ("message".to_owned(), SdkValue::text(message)),
        ("detail".to_owned(), detail),
    ];
    if let Some(name) = &attempt.name {
        fields.push(("name".to_owned(), SdkValue::text(name)));
    }
    layerfs_store::data::project::record::discovery::save(&attempt.path, SdkValue::Map(fields))?;
    Ok(false)
}
pub fn cancel(attempt: &Attempt) -> Result<(), SdkRefusal> {
    restore(attempt)
}
pub fn cleanup_failure(mut outcome: Outcome, error: SdkRefusal) -> Outcome {
    // Do not replace a known daemon success with a cleanup Busy/Failed.
    match &mut outcome {
        Ok(SdkValue::Map(fields)) => {
            fields.push(("cleanupError".into(), SdkValue::text(error.message)));
        }
        Err(original) => {
            original.detail = SdkValue::map([
                ("original", original.detail.clone()),
                ("cleanupError", SdkValue::text(error.message)),
            ]);
        }
        _ => {}
    }
    outcome
}
pub fn repeat(value: &SdkValue) -> Outcome {
    result(value)
}

/// Records a completed `Unmounted` terminal beside `ws_file` so a repeated
/// unmount of the same Workspace replays it without hitting `NotMounted`.
pub fn record_unmounted(
    ws_file: &std::path::Path,
    path: &str,
    name: Option<&str>,
    forced: bool,
) -> Result<(), SdkRefusal> {
    if let Some(parent) = ws_file.parent() {
        layerfs_home::disk::private_dir(parent)?;
    }
    let record_path = ws_file.with_extension("unmount");
    let _lease = lease(&ws_file.with_extension("unmount-lock"), true)?
        .ok_or_else(|| refused("Busy", "Workspace is Unmounting"))?;
    let mut fields = vec![
        ("v".to_owned(), SdkValue::Int(VERSION)),
        ("state".to_owned(), SdkValue::text("Unmounted")),
        ("startedMs".to_owned(), SdkValue::Int(millis())),
        ("path".to_owned(), SdkValue::text(path)),
        ("forced".to_owned(), SdkValue::Bool(forced)),
        ("stage".to_owned(), SdkValue::Null),
        ("code".to_owned(), SdkValue::text("")),
        ("message".to_owned(), SdkValue::text("")),
        ("detail".to_owned(), SdkValue::Null),
    ];
    if let Some(name) = name {
        fields.push(("name".to_owned(), SdkValue::text(name)));
    }
    layerfs_store::data::project::record::discovery::save(&record_path, SdkValue::Map(fields))
}

/// Resolves a terminal `Unmounted` record's `path` in `directory` by its
/// Workspace `name` (`by_id = false`) or 64-hex `id` (`by_id = true`).
pub fn find_terminal_path(
    directory: &std::path::Path,
    target: &str,
    by_id: bool,
) -> Result<Option<String>, SdkRefusal> {
    for entry in unmounts_in(directory)? {
        let entry = entry.map_err(failed)?;
        let file = entry.path();
        if file.extension().is_none_or(|ext| ext != "unmount") {
            continue;
        }
        let Some(value) = inspect(&file)? else {
            continue;
        };
        if value.get_text("state") != Some("Unmounted") {
            continue;
        }
        let matched = if by_id {
            file.file_stem().and_then(|s| s.to_str()) == Some(target)
        } else {
            value.get_text("name") == Some(target)
        };
        if matched {
            return Ok(value.get_text("path").map(str::to_owned));
        }
    }
    Ok(None)
}

/// Removes superseded terminal unmount records matching `path` or `name` when a
/// new Workspace mounts there, so a later unmount never replays the old record.
pub(crate) fn clear_for_mount(
    directory: &std::path::Path,
    path: &str,
    name: Option<&str>,
) -> Result<(), SdkRefusal> {
    for entry in unmounts_in(directory)? {
        let entry = entry.map_err(failed)?;
        let file = entry.path();
        if file.extension().is_none_or(|ext| ext != "unmount") {
            continue;
        }
        let Some(value) = observed(&file)? else {
            continue;
        };
        if value.get_text("state") == Some("Unmounting") {
            continue;
        }
        let same = value.get_text("path") == Some(path)
            || name.is_some_and(|n| value.get_text("name") == Some(n));
        if same && lease_free(&file)? {
            let _ = std::fs::remove_file(&file);
            let _ = std::fs::remove_file(file.with_extension("unmount-lock"));
        }
    }
    Ok(())
}
