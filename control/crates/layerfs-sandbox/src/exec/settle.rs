//! Cancel (compute-plane 2.0 §5.1, §5.4): one command's cancel on the
//! side that keeps the command's record ([`cancel`]; the `workspace.cancel`
//! call is the workspace crate's `exec/cancel.rs`). Workspace unmount cancels
//! its commands. Sandbox removal ([`settle`]) refuses `Busy` while any are
//! live unless forced. A record whose owner is gone is stale and is ended
//! through its stop handle if the
//! command still runs here ([`stale`]), then removed and logged. Cancel is
//! explicit only: one attempt, no timeout, retry or replay.
use crate::record::exec::{self, ExecRecord};
use crate::record::lock_in;
use crate::{Cancelled, Stop};
use layerfs_home::disk::{log_line, now_ms, write_entity};
use layerfs_home::reply::outcome::{failed, refused};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::path::Path;
use std::time::{Duration, Instant};

type Result<T> = std::result::Result<T, SdkRefusal>;

/// `graceMs` when the caller sends none.
pub const GRACE_MS: i64 = 5000;

/// How one cancel ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Its command was ended, by this signal (`SIGTERM` or `SIGKILL`).
    Cancelled(&'static str),
    /// It had already finished.
    Ended,
    /// Not confirmed: nothing is known to have changed.
    Unknown,
}

impl Outcome {
    /// Its word: `cancelled`, `already_ended` or `unknown`.
    pub fn word(self) -> &'static str {
        match self {
            Self::Cancelled(_) => "cancelled",
            Self::Ended => "already_ended",
            Self::Unknown => "unknown",
        }
    }

    /// The signal that ended it, when one did.
    pub fn signal(self) -> Option<&'static str> {
        match self {
            Self::Cancelled(signal) => Some(signal),
            _ => None,
        }
    }

    /// One command's cancel as an answer carries it: `{ outcome, signal? }`.
    pub fn answer(self) -> SdkValue {
        let (outcome, signal) = (self.word(), self.signal());
        let mut fields = vec![("outcome", SdkValue::text(outcome))];
        fields.extend(signal.map(|signal| ("signal", SdkValue::text(signal))));
        SdkValue::Map(fields.into_iter().map(|(n, v)| (n.to_owned(), v)).collect())
    }

    /// The outcome an answer names (`unknown` for anything else).
    pub fn read(answer: &SdkValue) -> Self {
        match answer.get_text("outcome") {
            Some("cancelled") => Self::Cancelled(match answer.get_text("signal") {
                Some("SIGTERM") => "SIGTERM",
                _ => "SIGKILL",
            }),
            Some("already_ended") => Self::Ended,
            _ => Self::Unknown,
        }
    }
}

/// `graceMs` as sent: refused `InvalidInput` when negative.
pub fn grace(grace_ms: Option<i64>) -> Result<Duration> {
    let grace = grace_ms.unwrap_or(GRACE_MS);
    u64::try_from(grace)
        .map(Duration::from_millis)
        .map_err(|_| refused("InvalidInput", "grace_ms is not negative"))
}

/// Ends the command `stop` names here, once.
pub fn stop(stop: &Stop, grace: Duration) -> Result<Outcome> {
    match crate::cancel::cancel(stop, grace).map_err(failed)? {
        Cancelled::Ended => Ok(Outcome::Ended),
        Cancelled::Signalled(signal) => Ok(Outcome::Cancelled(signal.as_str())),
    }
}

/// Cancels the command recorded at `file` in Sandbox `sandbox`'s folder
/// `dir`: a record that is gone is `Ended`; a stale one is ended and
/// removed ([`stale`]); a live one is marked under the Sandbox lock, then
/// ended through its stop handle here.
/// One whose stop handle is not known yet is ended by its owner at spawn.
pub fn cancel(dir: &Path, sandbox: &str, file: &Path, grace: Duration) -> Result<Outcome> {
    let record = {
        let _sandbox = lock_in(dir, sandbox)?;
        let Some(mut record) = exec::read(file)? else {
            super::pending::mark(file)?;
            return Ok(Outcome::Ended);
        };
        if record.detached {
            let claimed = claim(file, &record)?;
            drop(_sandbox);
            return detached_cancel(dir, sandbox, file, (&record, &claimed), grace);
        }
        if !record.owned() {
            return stale(dir, file, &record);
        }
        let unmarked = record.cancel.is_none();
        if unmarked {
            record.cancel = Some(now_ms());
            write_entity(file, &record.encode())?;
        }
        record
    };
    match &record.stop {
        Some(handle) => stop(handle, grace),
        None => Ok(Outcome::Cancelled("SIGKILL")),
    }
}

/// Ends stale record `found` at `file` (its owner is gone, its route this
/// side) through its stop handle if its command still runs, removes it and
/// logs it in the side's `log/exec.jsonl`. The caller holds the Sandbox
/// lock.
pub fn stale(dir: &Path, file: &Path, found: &ExecRecord) -> Result<Outcome> {
    let outcome = match &found.stop {
        Some(handle) => stop(handle, Duration::ZERO)?,
        None => Outcome::Ended,
    };
    exec::remove(file)?;
    logged(dir, found, outcome, false);
    Ok(outcome)
}

/// Takes stale or detached record `found` at `file` over for this process,
/// under the Sandbox lock the caller holds: it names this process its owner,
/// marks it cancelled and clears `detached`, so no other caller ends it,
/// settles it as ended or starts a command of its id while its stop or worker
/// cancel runs without the lock held. The record as written.
pub fn claim(file: &Path, found: &ExecRecord) -> Result<ExecRecord> {
    let mut claimed = found.clone();
    claimed.owner = ExecRecord::new_owner();
    claimed.cancel = Some(now_ms());
    claimed.detached = false;
    write_entity(file, &claimed.encode())?;
    Ok(claimed)
}

/// Ends a detached command record (whose root process already exited and
/// `workspace.exec` already answered, leaving background descendants behind)
/// with the requested `grace`, then removes the record once confirmed ended.
fn detached_cancel(
    dir: &Path,
    sandbox: &str,
    file: &Path,
    (found, claimed): (&ExecRecord, &ExecRecord),
    grace: Duration,
) -> Result<Outcome> {
    let outcome = match &found.stop {
        Some(handle) => match stop(handle, grace) {
            Ok(outcome) => outcome,
            Err(error) => {
                let _sandbox = lock_in(dir, sandbox)?;
                if exec::read(file)?.as_ref() == Some(claimed) {
                    let _ = write_entity(file, &found.encode());
                }
                return Err(error);
            }
        },
        None => Outcome::Ended,
    };
    let _sandbox = lock_in(dir, sandbox)?;
    if exec::read(file)?.as_ref() == Some(claimed) {
        match outcome == Outcome::Unknown {
            true => write_entity(file, &found.encode())?,
            false => exec::remove(file)?,
        }
    }
    Ok(outcome)
}

/// Logs the end of stale record `found` in the side's `log/exec.jsonl`.
fn logged(dir: &Path, found: &ExecRecord, outcome: Outcome, kept: bool) {
    if let Some(root) = dir.parent().and_then(Path::parent) {
        let sandbox = dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let _ = log_line(
            root,
            "exec.jsonl",
            &SdkValue::map([
                ("at", SdkValue::Int(now_ms())),
                ("stale", SdkValue::Bool(true)),
                ("sandbox", SdkValue::text(sandbox)),
                ("workspace", SdkValue::text(&found.workspace)),
                ("exec", SdkValue::text(&found.id)),
                ("owner", found.owner.clone()),
                ("ended", outcome.answer()),
                ("kept", SdkValue::Bool(kept)),
            ]),
        );
    }
}

/// Sandbox removal alone can refuse live commands instead of cancelling them.
pub fn settle(dir: &Path, sandbox: &str, force: bool) -> Result<()> {
    if force {
        return cancel_all(dir, sandbox, None);
    }
    let mut live = Vec::new();
    for (file, found) in exec::listed(dir, None)? {
        if found.active() {
            live.push(SdkValue::text(&found.id));
            continue;
        }
        // The owner may have detached or the id been reused since listing.
        let _sandbox = lock_in(dir, sandbox)?;
        if let Some(now) = exec::read(&file)? {
            if now.active() {
                live.push(SdkValue::text(&now.id));
            } else {
                reap_inactive(dir, &file, &now)?;
            }
        }
    }
    if live.is_empty() {
        return Ok(());
    }
    Err(SdkRefusal {
        code: "Busy".to_owned(),
        message: format!(
            "Sandbox {sandbox} still runs {} command(s): cancel them with `layerfs workspace cancel` \
             in each Workspace, or pass `--force` to cancel them first",
            live.len()
        ),
        detail: SdkValue::map([
            ("execs", SdkValue::List(live.clone())),
            ("next", SdkValue::map([("running", SdkValue::List(live))])),
        ]),
    })
}

/// The caller checked inactivity under the Sandbox lock. Only a stale
/// foreground owner can leave a command that still needs stopping.
pub(crate) fn reap_inactive(dir: &Path, file: &Path, record: &ExecRecord) -> Result<()> {
    if record.detached {
        if let Some(handle) = &record.stop {
            crate::runtime::stop::release(handle);
        }
        exec::remove(file)
    } else {
        stale(dir, file, record).map(|_| ())
    }
}

/// Marks `workspace` closed under the short Sandbox record lock, then stops
/// every command running in it by `deadline`. Every path that closes a
/// Workspace uses this function so no command can register after closing starts.
pub fn close_workspace(
    dir: &Path,
    sandbox: &str,
    workspace: &str,
    deadline: Instant,
) -> Result<()> {
    settle_marked(dir, sandbox, Some(workspace), true, deadline)
}

/// [`close_workspace`] with the default grace deadline.
pub fn close_workspace_default(dir: &Path, sandbox: &str, workspace: &str) -> Result<()> {
    close_workspace(
        dir,
        sandbox,
        workspace,
        Instant::now() + Duration::from_millis(GRACE_MS as u64),
    )
}

/// Cancel one Workspace's commands or all commands on forced Sandbox removal.
/// Marks the targeted Workspace(s) closed under the short record lock first.
pub fn cancel_all(dir: &Path, sandbox: &str, workspace: Option<&str>) -> Result<()> {
    settle_marked(
        dir,
        sandbox,
        workspace,
        true,
        Instant::now() + Duration::from_millis(GRACE_MS as u64),
    )
}

/// Close registration before gathering stop handles. A still-pending
/// spawn sees the mark when it reports its handle.
pub fn settle_until(
    dir: &Path,
    sandbox: &str,
    workspace: Option<&str>,
    deadline: Instant,
) -> Result<()> {
    settle_marked(dir, sandbox, workspace, true, deadline)
}

fn settle_marked(
    dir: &Path,
    sandbox: &str,
    workspace: Option<&str>,
    mark_closed: bool,
    deadline: Instant,
) -> Result<()> {
    let mut stops = Vec::new();
    let mut mark_error = None;
    {
        let _sandbox = crate::record::lock_within(
            dir,
            sandbox,
            deadline.saturating_duration_since(Instant::now()),
        )?;
        if mark_closed {
            match workspace {
                Some(wsid) => {
                    if let Err(error) = exec::mark_closed_locked(dir, wsid) {
                        mark_error.get_or_insert(error);
                    }
                }
                None => {
                    if let Ok(records) = crate::record::discovery::workspaces(dir) {
                        for (_, record) in records {
                            if let Some(wsid) = record.id() {
                                if let Err(error) = exec::mark_closed_locked(dir, wsid) {
                                    mark_error.get_or_insert(error);
                                }
                            }
                        }
                    }
                }
            }
        }
        for (path, mut record) in exec::listed(dir, workspace)? {
            if record.owned() && record.cancel.is_none() {
                record.cancel = Some(now_ms());
                if let Err(error) = write_entity(&path, &record.encode()) {
                    // A full disk must not prevent signalling known handles.
                    // Retain custody for pending spawns and failed marks.
                    mark_error.get_or_insert(error);
                }
            }
            if let Some(handle) = record.stop {
                stops.push(handle);
            }
        }
    }
    crate::runtime::stop::end_all(&stops, deadline).map_err(failed)?;
    match mark_error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}
