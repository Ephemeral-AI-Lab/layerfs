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
//!   with `force`, and — in a published result — `stage`, the daemon's own
//!   retained teardown stage (`Null` when the failure never got a daemon
//!   answer). Both are extra fields: a version-0 reader reads the version-0
//!   fields unchanged and ignores them, which is what
//!   `tests/unmount_record.rs` checks.
//! - A record with an unsupported version is refused and is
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
};

/// The record version this build writes and the newest one it forces.
const VERSION: i64 = 1;

use layerfs_os::clock::now_ms as millis;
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
    instance: Option<[u8; 32]>,
    path: PathBuf,
    started: i64,
    forced: bool,
    /// The record this attempt replaced, put back when the attempt has no
    /// effect of its own (see [`restore`]).
    prior: Option<SdkValue>,
}
fn result(value: &SdkValue) -> Outcome {
    if value.get_text("state") == Some("Unmounted") {
        use layerfs_home::disk::with_field;
        let mut answer = value.get("answer").cloned().unwrap_or_else(|| {
            // Missing proves departure only. A lost reply says nothing
            // about a Commit that was still authorized to publish.
            SdkValue::map([
                ("kind", SdkValue::text("Unmounted")),
                ("commit", SdkValue::text("unknown")),
            ])
        });
        if let Some(message) = value.get_text("controlCleanup") {
            answer = with_field(answer, "cleanupError", SdkValue::text(message));
        } else if value.get_bool("controlCleanup") {
            answer = with_field(answer, "cleanupPending", SdkValue::Bool(true));
        }
        return Ok(answer);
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
        Ok(value) => match value.get("v") {
            None | Some(SdkValue::Int(0..=VERSION)) => Ok(Some(value)),
            _ => Err(refused("Unknown", "unsupported unmount record version")),
        },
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
        Some(value) => {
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
                ("revoking", SdkValue::Bool(value.get_bool("revoking"))),
                (
                    "instance",
                    value.get("instance").cloned().unwrap_or_default(),
                ),
                ("attempt", value.get("attempt").cloned().unwrap_or_default()),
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
    if let Some(value) = observed(record)? {
        if !lease_free(record)? {
            return Err(progress(&value, true));
        }
    }
    Ok(())
}
/// Fail closed before Sandbox-wide settlement or deletion, including
/// records whose Workspace JSON is already gone.
pub(crate) fn preflight(directory: &std::path::Path) -> Result<(), SdkRefusal> {
    for entry in unmounts_in(directory)? {
        let path = entry.map_err(failed)?.path();
        if path.extension().is_some_and(|ext| ext == "unmount") {
            in_flight(&path)?;
        }
    }
    Ok(())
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
        if discovery::workspace_file(state, token)
            .try_exists()
            .map_err(failed)?
        {
            return inspect(&record(state, token));
        }
    }
    find_in(&state.directory, path)
}
/// A recovery call has a private record, even without a cached Ready
/// mount. An older terminal record at the same path belongs to another
/// Workspace and must not answer for this token.
pub fn find_token(
    state: &SandboxState,
    token: WorkspaceToken,
) -> Result<Option<SdkValue>, SdkRefusal> {
    inspect(&record(state, token))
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
/// A retained terminal receipt can outlive the path occupant. Once a
/// new Workspace exists only its own lease can block operations on it.
fn current_record(directory: &std::path::Path, path: &str) -> Result<Option<PathBuf>, SdkRefusal> {
    let Some(workspace) = discovery::workspace_at(directory, path)? else {
        return Ok(None);
    };
    let id = workspace
        .id()
        .filter(|id| layerfs_home::names::is_workspace_id(id))
        .ok_or_else(|| refused("Unknown", "invalid Workspace record identity"))?;
    Ok(Some(
        directory.join("workspace").join(format!("{id}.unmount")),
    ))
}

/// [`find`] by scanning Sandbox folder `directory`'s unmount records.
pub fn find_in(directory: &std::path::Path, path: &str) -> Result<Option<SdkValue>, SdkRefusal> {
    if let Some(file) = current_record(directory, path)? {
        return inspect(&file);
    }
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
pub fn terminalize_missing(
    state: &SandboxState,
    path: &str,
    target: Option<WorkspaceToken>,
    deadline: std::time::Instant,
) -> Result<bool, SdkRefusal> {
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
        if target.is_some_and(|token| discovery::workspace_file(state, token) != json) {
            continue;
        }
        // A record of another Store's Workspace is not this daemon's entry.
        if json.exists() {
            if let Some(record) = WorkspaceRecord::read(&json)? {
                if record.store() != Some(state.store.as_str()) {
                    continue;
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
            layerfs_store::data::project::record::discovery::save(
                &file,
                SdkValue::map([
                    ("v", version),
                    ("state", SdkValue::text("Unmounted")),
                    ("startedMs", SdkValue::Int(started)),
                    ("path", SdkValue::text(path)),
                    ("forced", forced),
                    ("controlCleanup", SdkValue::Bool(true)),
                    (
                        "detail",
                        SdkValue::map([("detached", SdkValue::Bool(true))]),
                    ),
                ]),
            )?;
        }
        let wsid = json
            .file_stem()
            .and_then(|name| name.to_str())
            .ok_or_else(|| refused("Failed", "missing Workspace identity during unmount"))?;
        let settled = if value.get_bool("forced") {
            crate::exec::settle::settle_until(&state.directory, &state.id, Some(wsid), deadline)
        } else {
            Ok(())
        };
        let cleanup = settled.and_then(|()| cleanup_exact(state, &json, wsid, deadline));
        if let Err(error) = cleanup {
            record_cleanup(&file, Some(&error))?;
            return Err(error);
        }
        return Ok(true);
    }
    Ok(false)
}
/// Remove the `workspace/<id>.json` of a terminal record, moving the folder's
/// generation the way a successful unmount does.
/// Live detach and crash reconciliation use the same finalizer. The
/// lease excludes another cleaner. Never infer ownership from a path.
pub fn cleanup(
    state: &SandboxState,
    token: WorkspaceToken,
    deadline: std::time::Instant,
) -> Result<(), SdkRefusal> {
    let json = discovery::workspace_file(state, token);
    cleanup_exact(
        state,
        &json,
        &layerfs_protocol::sdk::hex(&token.workspace.to_bytes()),
        deadline,
    )
}

fn cleanup_exact(
    state: &SandboxState,
    json: &std::path::Path,
    wsid: &str,
    deadline: std::time::Instant,
) -> Result<(), SdkRefusal> {
    discovery::cleanup_commands(state.runtime().ok(), wsid)?;
    let _sandbox = crate::record::lock_within(
        &state.directory,
        &state.id,
        deadline.saturating_duration_since(std::time::Instant::now()),
    )?;
    let folder = crate::record::exec::workspace_dir(&state.directory, wsid);
    match std::fs::remove_dir_all(folder) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(failed(error)),
        _ => {}
    }
    layerfs_home::lock::mutex::lock(&state.mounts)?.retain(|_, mount| {
        layerfs_protocol::sdk::hex(&mount.workspace.bound.token.workspace.to_bytes()) != wsid
    });
    // Publish completed Control cleanup and the original authority together
    // before unlink. A crash after unlink must leave a collectable receipt.
    // A crash before unlink leaves the exact JSON for idempotent cleanup.
    receipts::complete(state, json, wsid)?;
    match std::fs::remove_file(json) {
        Ok(()) => {
            layerfs_home::record::generation::moved_above(json);
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(failed(error)),
    }
}
#[path = "receipts.rs"]
mod receipts;
pub(crate) use receipts::retired_by;
pub use receipts::{completed, join, prune, repeat_completed, subject};

/// Closing a running Sandbox may not race a registered terminal operation.
///
/// The paths split by what a non-force close may do with them: `recoverable`
/// holds the terminal records only (nothing can dial them again, so their
/// custody may go with the Sandbox); `dialable` holds the records a later
/// call still sends (`admits(.., true)`), which the close unions into the
/// mounts it reports so their custody is not deleted (#538).
pub fn check_all(state: &SandboxState) -> Result<(Vec<String>, Vec<String>), SdkRefusal> {
    check_all_in(&state.directory)
}

/// [`check_all`] without a live daemon state, for forced record custody.
pub(crate) fn check_all_in(
    directory: &std::path::Path,
) -> Result<(Vec<String>, Vec<String>), SdkRefusal> {
    let mut recoverable = Vec::new();
    let mut dialable = Vec::new();
    for entry in unmounts_in(directory)? {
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
    let current = current_record(directory, path)?;
    for entry in unmounts_in(directory)? {
        let entry = entry.map_err(failed)?;
        if current.as_ref().is_some_and(|file| *file != entry.path()) {
            continue;
        }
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
        && match original.and_then(|value| value.get("retryable")) {
            Some(admitted) => admitted == &SdkValue::Bool(true),
            None => detail("abort") == Some("Written"),
        }
        && matches!(detail("detach"), Some("Busy" | "Failed"))
}
/// Whether an unmount (`force` when forced) is sent for a Workspace that
/// has a terminal record `value`, instead of answering that record.
pub fn admits(value: &SdkValue, force: bool) -> bool {
    let revoking = value.get_int("v") == Some(VERSION)
        && value.get_text("state") == Some("Retained")
        && value.get_bool("revoking");
    retryable(value) || (force && (forceable(value) || revoking))
}

/// Called under the Sandbox guard, after all before-effect checks.
pub fn begin(
    state: &SandboxState,
    token: WorkspaceToken,
    path: &str,
    forced: bool,
) -> Result<Attempt, SdkRefusal> {
    begin_inner(
        record(state, token),
        path,
        forced,
        Some(state.controls.dial().instance),
    )
}
/// [`begin`] at the record file `path_record` (a Workspace's
/// `workspace/<id>.unmount`), holding its lease and replacing the record it
/// found with this attempt's `Unmounting` record.
pub fn begin_at(path_record: PathBuf, path: &str, forced: bool) -> Result<Attempt, SdkRefusal> {
    begin_inner(path_record, path, forced, None)
}

fn begin_inner(
    path_record: PathBuf,
    path: &str,
    forced: bool,
    instance: Option<[u8; 32]>,
) -> Result<Attempt, SdkRefusal> {
    let file = lease(&path_record.with_extension("unmount-lock"), true)?
        .ok_or_else(|| refused("Busy", "Workspace is Unmounting"))?;
    let attempt = Attempt {
        _lease: file,
        instance,
        prior: observed(&path_record)?,
        path: path_record,
        started: millis(),
        forced,
    };
    layerfs_store::data::project::record::discovery::save(
        &attempt.path,
        SdkValue::map([
            ("v", SdkValue::Int(VERSION)),
            ("state", SdkValue::text("Unmounting")),
            ("startedMs", SdkValue::Int(attempt.started)),
            ("path", SdkValue::text(path)),
            ("forced", SdkValue::Bool(attempt.forced)),
            ("revoking", SdkValue::Bool(instance.is_some())),
            (
                "instance",
                SdkValue::opt_text(instance.map(|id| layerfs_protocol::sdk::hex(&id))),
            ),
            (
                "attempt",
                SdkValue::text(layerfs_protocol::sdk::hex(
                    &layerfs_home::record::token::random()?,
                )),
            ),
        ]),
    )?;
    Ok(attempt)
}

/// Install a no-replay witness before the first byte of the detach call.
/// If no detach was sent, or admission fails, restore the revocation
/// witness instead of resurrecting the Workspace.
pub fn detaching(attempt: &mut Attempt) -> Result<(), SdkRefusal> {
    let revoked =
        observed(&attempt.path)?.ok_or_else(|| refused("Failed", "missing revocation record"))?;
    let detaching =
        layerfs_home::disk::with_field(revoked.clone(), "revoking", SdkValue::Bool(false));
    layerfs_store::data::project::record::discovery::save(&attempt.path, detaching)?;
    attempt.prior = Some(revoked);
    Ok(())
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
/// mount's drain or its unreported write-out failure, an NFS client that
/// could not be asked for its held writes, an operation not
/// admitted (`admission`, which includes retained Commit custody its one
/// resolution did not settle), a forced unmount refused for that custody or
/// before its admission/capability, a logical Close the caller can still
/// retry (`force:close`, only a pre-detach entry), and the registry lock
/// itself (`registry`, a poison after the status probe). The Workspace
/// stays as it was; the next call must reach the daemon. An unmount of a broken
/// Workspace without `--discard`/`--force` is before any effect
/// (`workspace:broken`); `force:detached` is post-detach and becomes the terminal.
const BEFORE_EFFECT: [&str; 10] = [
    "workspace:broken",
    "unmount:drain",
    "unmount:flush",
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
    layerfs_store::data::project::record::discovery::save(
        &attempt.path,
        SdkValue::map([
            ("v", SdkValue::Int(VERSION)),
            ("state", SdkValue::text("Unmounted")),
            ("startedMs", SdkValue::Int(attempt.started)),
            ("path", SdkValue::text(path)),
            ("forced", SdkValue::Bool(attempt.forced)),
            ("controlCleanup", SdkValue::Bool(true)),
            (
                "detail",
                SdkValue::map([("detached", SdkValue::Bool(true))]),
            ),
        ]),
    )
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
    layerfs_store::data::project::record::discovery::save(
        &attempt.path,
        SdkValue::map([
            ("v", SdkValue::Int(VERSION)),
            ("state", SdkValue::text(state)),
            (
                "instance",
                SdkValue::opt_text(attempt.instance.map(|id| layerfs_protocol::sdk::hex(&id))),
            ),
            ("startedMs", SdkValue::Int(attempt.started)),
            ("path", SdkValue::text(path)),
            ("forced", SdkValue::Bool(attempt.forced)),
            ("stage", stage),
            ("answer", outcome.as_ref().ok().cloned().unwrap_or_default()),
            ("controlCleanup", SdkValue::Bool(outcome.is_ok())),
            ("code", SdkValue::text(code)),
            ("message", SdkValue::text(message)),
            ("detail", detail),
        ]),
    )?;
    Ok(false)
}
/// Settle only the Control cleanup, never replacing the daemon receipt.
/// On a disk error the earlier pending marker is conservative.
fn record_cleanup(path: &std::path::Path, error: Option<&SdkRefusal>) -> Result<(), SdkRefusal> {
    let Some(receipt) = observed(path)? else {
        return Err(refused("Failed", "missing unmount receipt"));
    };
    if error.is_none() && receipt.get("controlCleanup") == Some(&SdkValue::Bool(false)) {
        return Ok(());
    }
    let value = error.map_or(SdkValue::Bool(false), |error| {
        SdkValue::text(&error.message)
    });
    layerfs_store::data::project::record::discovery::save(
        path,
        layerfs_home::disk::with_field(receipt, "controlCleanup", value),
    )
}

pub fn settled(attempt: &Attempt, error: Option<&SdkRefusal>) -> Result<(), SdkRefusal> {
    record_cleanup(&attempt.path, error)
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
