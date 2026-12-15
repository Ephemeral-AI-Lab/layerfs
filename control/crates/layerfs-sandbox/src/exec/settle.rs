//! Cancel (compute-plane 2.0 §5.1, §5.4): one command's cancel on the
//! side that keeps the command's record ([`cancel`]; the `workspace.cancel`
//! call is the workspace crate's `exec/cancel.rs`), and what `sandbox.remove`
//! and `workspace.unmount` do with the records of theirs ([`settle`]): refuse
//! `Busy` while one is live, or with `force` cancel each first. A record
//! whose owner is gone is stale: it is ended through its stop handle if its
//! command still runs here ([`stale`]), or in its machine's worker when its
//! route is a machine ([`claim`], [`stale_remote`]), then removed and
//! logged. Cancel is explicit only: one attempt, no timeout, retry or
//! replay. An outcome that cannot be confirmed (a worker that does not
//! answer) is `unknown`, and the record stays until its owner ends or a
//! close clears it; a stale one whose end is not confirmed stays as it was.
use crate::record::exec::{self, ExecRecord, Route};
use crate::record::lock_in;
use crate::{Cancelled, Stop};
use layerfs_home::disk::{log_line, now_ms, write_entity};
use layerfs_home::reply::outcome::{failed, refused, shell_word, with_fix};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::path::Path;
use std::time::Duration;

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

/// How a record whose route is a machine is cancelled: there, through its
/// worker (D-11), by the caller that keeps the record.
pub type Remote<'a> = dyn FnMut(&ExecRecord, Duration) -> Outcome + 'a;

/// Cancels the command recorded at `file` in Sandbox `sandbox`'s folder
/// `dir`: a record that is gone is `Ended`; a stale one is ended and
/// removed ([`stale`]); a live one is marked under the Sandbox lock, then
/// ended through its stop handle here, or through `remote` on a machine.
/// One whose stop handle is not known yet is ended by its owner at spawn.
pub fn cancel(
    dir: &Path,
    sandbox: &str,
    file: &Path,
    grace: Duration,
    remote: &mut Remote<'_>,
) -> Result<Outcome> {
    let (record, unmarked) = {
        let _sandbox = lock_in(dir, sandbox)?;
        let Some(mut record) = exec::read(file)? else {
            super::pending::mark(file)?;
            return Ok(Outcome::Ended);
        };
        if record.detached {
            let claimed = claim(file, &record)?;
            drop(_sandbox);
            return detached_cancel(dir, sandbox, file, (&record, &claimed), grace, remote);
        }
        match (record.owned(), &record.route) {
            (true, _) => {}
            (false, Route::Local) => return stale(dir, file, &record),
            (false, Route::Machine(_)) => {
                let claimed = claim(file, &record)?;
                drop(_sandbox);
                return stale_remote(dir, sandbox, file, (&record, &claimed), remote);
            }
        }
        let unmarked = record.cancel.is_none();
        if unmarked {
            record.cancel = Some(now_ms());
            write_entity(file, &record.encode())?;
        }
        (record, unmarked)
    };
    match (&record.route, &record.stop) {
        // Not started yet (unmarked): its owner ends it when the worker says
        // it did; an already-marked record without a stop handle (including a
        // claimed detached or stale record) queries the worker rather than
        // reporting an unconfirmed SIGKILL.
        (Route::Machine(_), None) if unmarked => Ok(Outcome::Cancelled("SIGKILL")),
        (Route::Machine(_), _) => Ok(remote(&record, grace)),
        (Route::Local, Some(handle)) => stop(handle, grace),
        (Route::Local, None) => Ok(Outcome::Cancelled("SIGKILL")),
    }
}

/// Ends stale record `found` at `file` (its owner is gone, its route this
/// side) through its stop handle if its command still runs, removes it and
/// logs it in the side's `log/exec.jsonl`. The caller holds the Sandbox
/// lock. A record whose route is a machine goes through [`claim`] and
/// [`stale_remote`] instead.
pub fn stale(dir: &Path, file: &Path, found: &ExecRecord) -> Result<Outcome> {
    let outcome = match (&found.route, &found.stop) {
        (Route::Local, Some(handle)) => stop(handle, Duration::ZERO)?,
        (Route::Local, None) => Outcome::Ended,
        (Route::Machine(_), _) => {
            return Err(failed(std::io::Error::other(
                "a stale record whose route is a machine is ended in its worker",
            )))
        }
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

/// Ends the command of stale record `found` (route a machine), which this
/// process [`claim`]ed as `claimed` at `file`, in its machine's worker
/// with zero grace (D-11), then, under Sandbox `sandbox`'s lock, removes
/// the record if it is still the claimed one. An end that is not confirmed
/// (`unknown`) puts `found` back as it was: it stays stale, for a later
/// cancel, unmount or close. Either way the side's `log/exec.jsonl` says
/// what was done.
pub fn stale_remote(
    dir: &Path,
    sandbox: &str,
    file: &Path,
    (found, claimed): (&ExecRecord, &ExecRecord),
    remote: &mut Remote<'_>,
) -> Result<Outcome> {
    let outcome = remote(claimed, Duration::ZERO);
    let _sandbox = lock_in(dir, sandbox)?;
    let kept = outcome == Outcome::Unknown;
    if exec::read(file)?.as_ref() == Some(claimed) {
        match kept {
            true => write_entity(file, &found.encode())?,
            false => exec::remove(file)?,
        }
    }
    logged(dir, found, outcome, kept);
    Ok(outcome)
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
    remote: &mut Remote<'_>,
) -> Result<Outcome> {
    let outcome = match (&found.route, &found.stop) {
        (Route::Local, Some(handle)) => match stop(handle, grace) {
            Ok(outcome) => outcome,
            Err(error) => {
                let _sandbox = lock_in(dir, sandbox)?;
                if exec::read(file)?.as_ref() == Some(claimed) {
                    let _ = write_entity(file, &found.encode());
                }
                return Err(error);
            }
        },
        (Route::Local, None) => Outcome::Ended,
        (Route::Machine(_), _) => remote(claimed, grace),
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

/// What a `sandbox.remove` (`workspace` `None`) or a `workspace.unmount` of
/// Workspace `workspace` does with the command records in Sandbox
/// `sandbox`'s folder `dir`: stale ones are ended and removed ([`stale`],
/// [`stale_remote`]); live ones refuse it `Busy`, or with `force` are each
/// cancelled first, with the default grace. A cancel, or a stale record's
/// end, that is not confirmed refuses it `Unknown`.
pub fn settle(
    dir: &Path,
    sandbox: &str,
    workspace: Option<&str>,
    force: bool,
    remote: &mut Remote<'_>,
) -> Result<()> {
    let (mut live, mut claimed) = (Vec::new(), Vec::new());
    for (file, found) in exec::listed(dir, workspace)? {
        if found.detached {
            if !found.active() {
                let _sandbox = lock_in(dir, sandbox)?;
                if exec::read(&file)?.as_ref() == Some(&found) {
                    if let Some(handle) = &found.stop {
                        crate::runtime::stop::release(handle);
                    }
                    exec::remove(&file)?;
                }
                continue;
            }
            live.push((file, found));
            continue;
        }
        if found.owned() {
            live.push((file, found));
            continue;
        }
        let _sandbox = lock_in(dir, sandbox)?;
        match exec::read(&file)? {
            Some(now) if now.detached => {
                if now.active() {
                    live.push((file, now));
                } else {
                    if let Some(handle) = &now.stop {
                        crate::runtime::stop::release(handle);
                    }
                    exec::remove(&file)?;
                }
            }
            Some(now) if !now.owned() && now.route == Route::Local => {
                stale(dir, &file, &now)?;
            }
            Some(now) if !now.owned() => {
                let taken = claim(&file, &now)?;
                claimed.push((file, now, taken));
            }
            Some(now) => live.push((file, now)),
            None => {}
        }
    }
    // stale commands on a machine: ended in its worker, without the lock
    let mut unconfirmed = Vec::new();
    for (file, found, taken) in &claimed {
        let outcome = stale_remote(dir, sandbox, file, (found, taken), remote)?;
        if outcome == Outcome::Unknown {
            unconfirmed.push(SdkValue::text(&found.id));
        }
    }
    let path = (live.first().map(|(_, r)| r)).or(claimed.first().map(|(_, r, _)| r));
    // The Workspace as its caller writes it, `<sandbox>:<name>` (#1147); a
    // Workspace with no name only by its kernel path, which no call takes
    // as a handle, so it gets no cancel command to run.
    let named = match (workspace, path) {
        (Some(_), Some(record)) => record
            .name
            .as_deref()
            .map(|name| format!("{sandbox}:{name}")),
        _ => None,
    };
    let whose = match (workspace, path, &named) {
        (_, _, Some(handle)) => format!("Workspace {handle}"),
        (Some(_), Some(record), None) => format!("Workspace {sandbox}:{}", record.path),
        _ => format!("Sandbox {sandbox}"),
    };
    if live.is_empty() {
        return unconfirmed_refusal(&whose, unconfirmed);
    }
    let ids = || SdkValue::List(live.iter().map(|(_, r)| SdkValue::text(&r.id)).collect());
    if !force {
        let cancel = match (&named, workspace) {
            (Some(handle), _) => format!("`layerfs workspace cancel {}`", shell_word(handle)),
            (None, Some(_)) => "`layerfs workspace cancel`".to_owned(),
            (None, None) => "`layerfs workspace cancel` in each Workspace".to_owned(),
        };
        let refusal = SdkRefusal {
            code: "Busy".to_owned(),
            message: format!(
                "{whose} still runs {} command(s): cancel them with {cancel}, or pass \
                 `--force` to cancel them first",
                live.len()
            ),
            detail: SdkValue::map([
                ("execs", ids()),
                ("next", SdkValue::map([("running", ids())])),
            ]),
        };
        return Err(match &named {
            Some(handle) => with_fix(
                refusal,
                format!("layerfs workspace cancel {}", shell_word(handle)),
            ),
            None => refusal,
        });
    }
    let grace = Duration::from_millis(GRACE_MS as u64);
    for (file, found) in &live {
        if cancel(dir, sandbox, file, grace, remote)? == Outcome::Unknown {
            unconfirmed.push(SdkValue::text(&found.id));
        }
    }
    unconfirmed_refusal(&whose, unconfirmed)
}

/// `Unknown` naming the commands whose end was not confirmed, if any.
fn unconfirmed_refusal(whose: &str, unconfirmed: Vec<SdkValue>) -> Result<()> {
    if unconfirmed.is_empty() {
        return Ok(());
    }
    Err(SdkRefusal {
        code: "Unknown".to_owned(),
        message: format!(
            "{whose}: the cancel of {} command(s) was not confirmed; nothing more was done",
            unconfirmed.len()
        ),
        detail: SdkValue::map([
            ("execs", SdkValue::List(unconfirmed.clone())),
            (
                "next",
                SdkValue::map([("running", SdkValue::List(unconfirmed))]),
            ),
        ]),
    })
}

/// [`Remote`] on a side that reaches no worker: never confirmed.
pub fn unreached(_: &ExecRecord, _: Duration) -> Outcome {
    Outcome::Unknown
}
