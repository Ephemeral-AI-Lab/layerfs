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
//!   as terminal cleanup (always true for new requests), and `stage`, the daemon's own
//!   retained teardown stage (`Null` when the failure never got a daemon
//!   answer). Both are extra fields: a version-0 reader reads the version-0
//!   fields unchanged and ignores them, which is what
//!   `tests/unmount_record.rs` checks.
//! - A record with an unsupported version is refused and is
//!   never forceable: the only step that could destroy unknown custody is the
//!   one this version does not take. Every reader keeps answering version-0
//!   records exactly as before.
//!
//! Once detach, Store release and Control cleanup have all finished,
//! the completed answer is not saved or replayed: [`forget_finished`]
//! removes the finished receipt and its `.unmount-lock` file, as `prune`
//! does, and a repeat finds no receipt and answers `NotMounted`.
//!
//! Evidence is kept while a Store release is `Held`, cleanup is unfinished,
//! or a dispatched Commit's outcome is still `unknown`. An attempt cancelled
//! before any effect removes its receipt and lease together.
//!
//! A published `Retained` result keeps the daemon's refusal detail. Where
//! that detail says a forced abort was written and its detach refused
//! `Busy` at `Detach`, the record is [`retryable`]: a later unmount
//! is sent again rather than answered from the record (#538).
//!
//! The machine unmount refreshes before its first `find` and, when the
//! daemon no longer owns the entry, writes a detached terminal under the
//! exclusive `.unmount-lock` ([`terminalize_missing`]); `inspect`/`find`
//! stay non-dialing readers.
use crate::lifecycle::registry::SandboxState;
use crate::record::{discovery, WorkspaceRecord};
use layerfs_home::disk::with_field;
use layerfs_home::reply::outcome::{failed, refused, Outcome};
use layerfs_protocol::daemon::WorkspaceToken;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_store::data::project::record::discovery::save;
use std::{
    fs::{File, OpenOptions},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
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
    open_lease(path, exclusive, false)
}
fn open_lease(
    path: &std::path::Path,
    exclusive: bool,
    create: bool,
) -> Result<Option<Lease>, SdkRefusal> {
    let file = match OpenOptions::new()
        .read(true)
        .write(true)
        .create(create)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
    {
        Ok(file) => file,
        Err(e) if !create && e.kind() == std::io::ErrorKind::NotFound => {
            // Prune removes the receipt before its lock. Recheck after open
            // failed: only an existing legacy receipt can need a new lock.
            return if path
                .with_extension("unmount")
                .try_exists()
                .map_err(failed)?
            {
                open_lease(path, exclusive, true)
            } else {
                Ok(None)
            };
        }
        Err(e) => return Err(failed(e)),
    };
    if !layerfs_home::lock::flock::try_lock(&file, exclusive).map_err(failed)? {
        return Ok(None);
    }
    let lease = Lease(file);
    // A retiring owner unlinks the receipt and then its lease while still
    // holding it. A waiter that opened the old inode must not acquire that
    // detached inode beside a newer attempt's lease at the same path.
    let current = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(failed(error)),
    };
    let opened = lease.0.metadata().map_err(failed)?;
    if opened.dev() != current.dev() || opened.ino() != current.ino() {
        return Ok(None);
    }
    // Check privacy only after locking and matching this path to the opened inode.
    // A lease retired before try_lock then answers Ok(None) rather than an I/O Failed
    // from symlink_metadata inside private().
    layerfs_store::data::project::record::discovery::private(path, false)?;
    Ok(Some(lease))
}
/// Explicit unlock matters when a concurrent fork inherited the descriptor.
pub struct Attempt {
    _lease: Lease,
    instance: Option<[u8; 32]>,
    path: PathBuf,
    started: i64,
    forced: bool,
    /// The record this attempt replaced, put back when the attempt has no
    /// effect of its own (see [`cancel`]).
    prior: Option<SdkValue>,
}
/// Detach, Store release and Control cleanup have all finished, and no
/// dispatched Commit's outcome is still unknown. A receipt without `answer`
/// came from `terminal` after a lost reply (Commit outcome unknown). A forced
/// teardown's `answer.cleanup` must be `Gone` (no local row remains); `Held`,
/// `Queued` and `Unobserved` all leave cleanup unfinished or unproven.
fn finished(value: &SdkValue) -> bool {
    if value.get_text("state") != Some("Unmounted")
        || value.get("controlCleanup") != Some(&SdkValue::Bool(false))
    {
        return false;
    }
    let Some(answer) = value.get("answer") else {
        return false;
    };
    answer.get_text("commit") != Some("unknown")
        && matches!(answer.get_text("cleanup"), None | Some("Gone"))
}

/// Remove the receipt before its lease. `open_lease` recreates a missing
/// lease only while a receipt exists, and its inode check fences waiters that
/// opened the old lease before this unlink.
fn remove_files(file: &std::path::Path) -> Result<(), SdkRefusal> {
    std::fs::remove_file(file).map_err(failed)?;
    match std::fs::remove_file(file.with_extension("unmount-lock")) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(failed(error)),
    }
}

/// Stop keeping a fully settled answer. The caller owns this attempt's lease
/// and has already unlinked its live Workspace record. Pending Store release,
/// unfinished or unproven cleanup and unknown Commit outcomes keep their
/// evidence, and a failed receipt read returns its error without deleting.
pub fn forget_finished(state: &SandboxState, token: WorkspaceToken) -> Result<(), SdkRefusal> {
    let file = record(state, token);
    if let Some(value) = observed(&file)? {
        if finished(&value) {
            return remove_files(&file);
        }
    }
    Ok(())
}

pub fn repeat(value: &SdkValue) -> Outcome {
    if finished(value) {
        return Err(refused("NotMounted", "Workspace already unmounted"));
    }
    if value.get_text("state") == Some("Unmounted") {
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
        ("elapsedMs", SdkValue::Int(elapsed(value))),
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
fn elapsed(value: &SdkValue) -> i64 {
    let now = millis();
    now.saturating_sub(value.get_int("startedMs").unwrap_or(now))
        .max(0)
}
pub(crate) fn progress(value: &SdkValue, active: bool) -> SdkRefusal {
    let elapsed = elapsed(value);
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
    Ok(idle_record(path)?.map(project_witness))
}

/// A recovery probe may outlive its authority. Compare the stored fields,
/// never the time-dependent diagnostics produced by `project_witness`.
pub fn witness(
    state: &SandboxState,
    token: WorkspaceToken,
) -> Result<Option<SdkValue>, SdkRefusal> {
    idle_record(&record(state, token))
}

fn idle_record(path: &std::path::Path) -> Result<Option<SdkValue>, SdkRefusal> {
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
        Some(latest) if available.is_none() && latest.get_text("state") == Some("Unmounting") => {
            Err(progress(&latest, true))
        }
        value => Ok(value),
    }
}

pub fn project_witness(value: SdkValue) -> SdkValue {
    if value.get_text("state") != Some("Unmounting") {
        return value;
    }
    let error = progress(&value, false);
    let value = with_field(value, "state", SdkValue::text("Retained"));
    let value = with_field(value, "code", SdkValue::text(error.code));
    let value = with_field(value, "message", SdkValue::text(error.message));
    with_field(value, "detail", error.detail)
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
    for file in unmounts(directory)? {
        in_flight(&file)?;
    }
    Ok(())
}

fn unmounts(directory: &std::path::Path) -> Result<Vec<PathBuf>, SdkRefusal> {
    let mut files = Vec::new();
    match std::fs::read_dir(directory.join("workspace")) {
        Ok(entries) => {
            for entry in entries {
                let file = entry.map_err(failed)?.path();
                if file.extension().is_some_and(|ext| ext == "unmount") {
                    files.push(file);
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(failed(error)),
    }
    Ok(files)
}
pub fn check(state: &SandboxState, path: &str) -> Result<(), SdkRefusal> {
    check_record(find(state, path)?)
}
fn check_record(record: Option<SdkValue>) -> Result<(), SdkRefusal> {
    match record {
        Some(value) if value.get_text("state") == Some("Unmounted") => {
            Err(refused("NotMounted", "Workspace already unmounted"))
        }
        Some(value) => repeat(&value).map(drop),
        None => Ok(()),
    }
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
    check_record(find_in(directory, path)?)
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

fn matching_file(directory: &std::path::Path, path: &str) -> Result<Option<PathBuf>, SdkRefusal> {
    if let Some(file) = current_record(directory, path)? {
        return Ok(Some(file));
    }
    for file in unmounts(directory)? {
        if observed(&file)?.is_some_and(|value| value.get_text("path") == Some(path)) {
            return Ok(Some(file));
        }
    }
    Ok(None)
}

pub fn find_in(directory: &std::path::Path, path: &str) -> Result<Option<SdkValue>, SdkRefusal> {
    match matching_file(directory, path)? {
        Some(file) => inspect(&file),
        None => Ok(None),
    }
}
/// Reconcile only the token the daemon proved absent. A competing
/// publisher keeps its lease and the caller reads its progress.
pub fn terminalize_missing(
    state: &SandboxState,
    path: &str,
    token: WorkspaceToken,
    deadline: std::time::Instant,
) -> Result<(), SdkRefusal> {
    recover_terminal(state, path, token, deadline, None, None)
}

/// Finish a missing token or resume its saved release under the generation lease.
pub fn recover_terminal(
    state: &SandboxState,
    path: &str,
    token: WorkspaceToken,
    deadline: std::time::Instant,
    saved: Option<&SdkValue>,
    turn: Option<layerfs_store::data::project::record::discovery::Guard>,
) -> Result<(), SdkRefusal> {
    let file = record(state, token);
    let Some(_lease) = lease(&file.with_extension("unmount-lock"), true)? else {
        return Ok(());
    };
    let Some(value) = observed(&file)? else {
        return Ok(());
    };
    let json = file.with_extension("json");
    if value.get_text("path") != Some(path)
        || WorkspaceRecord::read(&json)?
            .is_some_and(|record| record.store() != Some(state.store.as_str()))
    {
        return Ok(());
    }
    drop(turn);
    if let Some(saved) = saved {
        if saved != &value {
            return Err(refused("Unknown", "unmount receipt changed"));
        }
        let wait = deadline
            .checked_duration_since(std::time::Instant::now())
            .ok_or_else(|| refused("Capacity", "unmount wait expired"))?;
        receipts::resume(state, token, wait)?;
    }
    if value.get_text("state") != Some("Unmounted") {
        terminal(
            &file,
            path,
            value.get_int("v").unwrap_or(VERSION),
            value.get_int("startedMs").unwrap_or_else(millis),
            value.get_bool("forced"),
        )?;
    }
    let settled = if value.get_bool("forced") {
        let id = layerfs_protocol::sdk::hex(&token.workspace.to_bytes());
        crate::exec::settle::settle_until(&state.directory, &state.id, Some(&id), deadline)
    } else {
        Ok(())
    };
    if let Err(error) = settled.and_then(|()| cleanup(state, token, deadline)) {
        record_cleanup(&file, Some(&error))?;
        return Err(error);
    }
    forget_finished(state, token)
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
    let json = &discovery::workspace_file(state, token);
    let wsid = layerfs_protocol::sdk::hex(&token.workspace.to_bytes());
    let wsid = wsid.as_str();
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
    discovery::unlink_workspace(json)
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
/// call still sends (`admits(..)`), which the close unions into the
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
    for file in unmounts(directory)? {
        let Some(value) = observed(&file)? else {
            continue;
        };
        check_idle(&file, &value)?;
        if value.get_text("state") != Some("Retained") {
            continue;
        }
        let path = layerfs_home::reply::values::text(&value, "path")?.to_owned();
        if admits(&value) {
            dialable.push(path);
        } else {
            recoverable.push(path);
        }
    }
    Ok((recoverable, dialable))
}

/// Even a published result can still own cleanup. A crashed attempt
/// must refuse close instead of becoming a synthetic terminal result.
fn check_idle(file: &std::path::Path, value: &SdkValue) -> Result<(), SdkRefusal> {
    let active = !lease_free(file)?;
    if active || value.get_text("state") == Some("Unmounting") {
        return Err(progress(value, active));
    }
    Ok(())
}

/// Keep a caller's mount unless a matching terminal record releases it.
pub(crate) fn held(directory: &std::path::Path, path: &str) -> Result<bool, SdkRefusal> {
    if let Some(file) = matching_file(directory, path)? {
        if let Some(value) = observed(&file)? {
            if value.get_text("path") == Some(path) {
                check_idle(&file, &value)?;
                return Ok(admits(&value));
            }
        }
    }
    Ok(true)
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
    retained_detach(value) && value.get("forced") == Some(&SdkValue::Bool(false))
}
fn retained_detach(value: &SdkValue) -> bool {
    value.get_text("state") == Some("Retained")
        && value.get_int("v") == Some(VERSION)
        && value.get_text("code") == Some("Failed")
        && value.get_text("stage") == Some("Detach")
}
/// Interpret a legacy forced-detach refusal. Current daemons use the
/// unmount phase and a fresh generation-scoped ticket. The daemon still
/// decides whether another detach is safe.
pub fn retryable(value: &SdkValue) -> bool {
    let original = value.get("detail");
    let detail = |key| original.and_then(|detail| detail.get_text(key));
    retained_detach(value)
        && match original.and_then(|value| value.get("retryable")) {
            Some(admitted) => admitted == &SdkValue::Bool(true),
            None => detail("abort") == Some("Written"),
        }
        && matches!(detail("detach"), Some("Busy" | "Failed"))
}
/// Whether an unmount is sent for a Workspace that
/// has a terminal record `value`, instead of answering that record.
pub fn admits(value: &SdkValue) -> bool {
    let revoking = value.get_int("v") == Some(VERSION)
        && value.get_text("state") == Some("Retained")
        && (value.get_bool("revoking")
            || value
                .get("detail")
                .and_then(|detail| detail.get_text("phase"))
                == Some("unmount:still_mounted"));
    retryable(value) || forceable(value) || revoking
}

/// Called under the Sandbox guard, after all before-effect checks.
pub fn begin(
    state: &SandboxState,
    token: WorkspaceToken,
    path: &str,
) -> Result<Attempt, SdkRefusal> {
    begin_inner(
        record(state, token),
        path,
        true,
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
    let file = open_lease(&path_record.with_extension("unmount-lock"), true, true)?
        .ok_or_else(|| refused("Busy", "Workspace is Unmounting"))?;
    let attempt = Attempt {
        _lease: file,
        instance,
        prior: observed(&path_record)?,
        path: path_record,
        started: millis(),
        forced,
    };
    save(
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
    let detaching = with_field(revoked.clone(), "revoking", SdkValue::Bool(false));
    save(&attempt.path, detaching)?;
    attempt.prior = Some(revoked);
    Ok(())
}
/// Undo this attempt's own record: what it replaced comes back, or the file
/// goes when there was none. A forced attempt admitted over an earlier record
/// that answers `Busy` or `Dirty` changed nothing (nor did a refusal of
/// [`BEFORE_EFFECT`]), so the earlier record —
/// possibly one that says "do not resend" — must not be lost with it. A call
/// that sent nothing is the same case.
pub fn cancel(attempt: &Attempt) -> Result<(), SdkRefusal> {
    match &attempt.prior {
        Some(prior) => save(&attempt.path, prior.clone()),
        None => remove_files(&attempt.path),
    }
}
/// Refusals that left the Workspace unchanged, including phases reported
/// by earlier daemons. A detached reply instead publishes a terminal record.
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
fn terminal(
    file: &std::path::Path,
    path: &str,
    version: i64,
    started: i64,
    forced: bool,
) -> Result<(), SdkRefusal> {
    save(
        file,
        SdkValue::map([
            ("v", SdkValue::Int(version)),
            ("state", SdkValue::text("Unmounted")),
            ("startedMs", SdkValue::Int(started)),
            ("path", SdkValue::text(path)),
            ("forced", SdkValue::Bool(forced)),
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
/// After a lost reply the caller must prove exact-token departure before
/// publishing here. An inconclusive probe leaves the witness untouched.
pub fn finish(
    attempt: &Attempt,
    path: &str,
    outcome: &Outcome,
    confirmed_missing: bool,
) -> Result<bool, SdkRefusal> {
    if let Err(error) = outcome {
        let departed = error.detail.get_text("phase") == Some("force:detached");
        if !departed && unchanged(error) {
            cancel(attempt)?;
            return Ok(false);
        }
        if departed || confirmed_missing {
            terminal(
                &attempt.path,
                path,
                VERSION,
                attempt.started,
                attempt.forced,
            )?;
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
    let stage = detail.get("stage").cloned().unwrap_or_default();
    save(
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
    save(path, with_field(receipt, "controlCleanup", value))
}

pub fn settled(attempt: &Attempt, error: Option<&SdkRefusal>) -> Result<(), SdkRefusal> {
    record_cleanup(&attempt.path, error)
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
