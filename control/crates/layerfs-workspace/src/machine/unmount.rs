//! Destructive unmount and exact-generation cleanup.
use super::{reclaim_if_gone, values};
use layerfs_home::reply::outcome::{refused, Outcome};
use layerfs_home::reply::values::required;
use layerfs_protocol::sdk::{hex, SdkRefusal, SdkValue};
use layerfs_sandbox::internal::workspace;
use layerfs_sandbox::record::{discovery, unmount_guard as guard};
use layerfs_sandbox::route::daemon::refusal;
use layerfs_sandbox::route::machine::Host;
use layerfs_sandbox::{OperationCause, Unmounted};
use layerfs_store::data::project::record::discovery::Guard;

/// One budget for discovery, transport and process termination.
const UNMOUNT_STATUS_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// Resolve the name once, at machine admission. A replacement at the
/// same path cannot inherit this request.
pub fn unmount(host: &Host, path: Option<&str>, expected: Option<&str>) -> Outcome {
    unmount_inner(host, path, expected, None)
}

pub(crate) fn unmount_held(host: &Host, path: &str, turn: &Guard) -> Outcome {
    unmount_inner(host, Some(path), None, Some(turn))
}

fn unmount_inner(
    host: &Host,
    path: Option<&str>,
    expected: Option<&str>,
    held: Option<&Guard>,
) -> Outcome {
    let path = required(path, "path")?;
    let matches_path = |record: &layerfs_sandbox::record::WorkspaceRecord| {
        record.path() == Some(path) && record.store() == Some(host.store.as_str())
    };
    let departed = |directory: &std::path::Path, id: &str| {
        if let Some((record, receipt)) = guard::completed(directory, id)? {
            if matches_path(&record) {
                return guard::repeat(&receipt);
            }
        }
        Err(refused("NotMounted", path))
    };
    let deadline = std::time::Instant::now() + UNMOUNT_STATUS_WAIT;
    let remaining = || {
        deadline
            .checked_duration_since(std::time::Instant::now())
            .filter(|left| !left.is_zero())
            .ok_or_else(|| refused("Capacity", "unmount wait expired"))
    };
    let take_turn = |dir: &std::path::Path| {
        if held.is_some() {
            return Ok(None);
        }
        discovery::guard_soon(dir, remaining()?)?
            .map(Some)
            .ok_or_else(|| refused("Capacity", "Sandbox turn busy"))
    };
    // its daemon definitively gone: it is closed with that daemon's
    // Workspaces, its stale mount detached first (one-root §3.4a); another
    // Store's record can name the same `--path` folder
    let directory = discovery::sandbox_dir(host).ok();
    if let Some(directory) = directory.filter(|directory| directory.is_dir()) {
        let _owned_guard = take_turn(&directory)?;
        if let Some(id) = expected {
            if !discovery::workspaces(&directory)?
                .into_iter()
                .any(|(_, record)| record.id() == Some(id) && matches_path(&record))
            {
                return departed(&directory, id);
            }
        }
        if let Some((store, handed)) = reclaim_if_gone(host, &directory, matches_path)? {
            return Ok(values::unmounted_reclaimed(&store, &handed));
        }
    }
    let state = match layerfs_sandbox::lifecycle::registry::recovery(host) {
        Ok(state) => state,
        // No daemon of its Store runs here: it ended or crashed, and the
        // Workspace with it. The records it left are forgotten with its
        // overlay, so the Workspace leaves `workspace list`.
        Err(refusal) if orphaned(host, &refusal) => {
            let directory = discovery::sandbox_dir(host)?;
            let owned = take_turn(&directory)?;
            let turn = held.or(owned.as_ref()).expect("discovery turn");
            if let Some(id) = expected {
                let records = discovery::workspaces(&directory)?;
                if records
                    .iter()
                    .find(|(_, record)| matches_path(record))
                    .and_then(|(_, record)| record.id())
                    != Some(id)
                {
                    return departed(&directory, id);
                }
            }
            return discovery::forget_orphan_held(host, path, &directory, turn)?
                .then(|| values::unmounted(&Unmounted::Closed))
                .ok_or(refusal);
        }
        Err(refusal) => return Err(refusal),
    };
    // A fresh unmount needs no owner observation or pooled call. Only a
    // prior attempt needs a probe to reconcile a crash (#538).
    let target = discovery::workspace_token(&state, path)?;
    if let Some(id) = expected {
        if target.is_none_or(|token| hex(&token.workspace.to_bytes()) != id) {
            return departed(&state.directory, id);
        }
    }
    let prior = || match target {
        Some(token) => guard::witness(&state, token),
        None => guard::find_in(&state.directory, path),
    };
    // A concurrent caller may only join the existing operation, never
    // turn a deferred observation into a second detach.
    let first = match (prior(), target) {
        (Err(error), Some(token)) if error.code == "Busy" => {
            return guard::join(&state, token, deadline);
        }
        (value, _) => value?,
    };
    use layerfs_protocol::daemon::{
        Activity::{Closing, Uncertain},
        DETACH_RETRYABLE, RELEASE_PENDING, REVOKED_BEFORE_DETACH,
    };
    enum Action<'a> {
        Revoke,
        Release,
        Finish(Option<&'a SdkValue>),
    }
    let same_daemon = || {
        discovery::recorded_instance(&state.directory, &state.store)
            == Some(state.controls.dial().instance)
    };
    let projected = first.clone().map(guard::project_witness);
    let action = if let (Some(value), Some(token)) = (&projected, target) {
        let instance = hex(&state.controls.dial().instance);
        let owner = value.get_text("instance");
        if owner.is_some_and(|id| id != instance) || !same_daemon() {
            return Err(refused("StaleSandbox", "unmount belongs to another daemon"));
        }
        let exact = owner == Some(instance.as_str());
        let lost = exact
            && value.get_text("code") == Some("Unknown")
            && value.get_text("attempt").is_some();
        let status = discovery::recovery_status(&state, token, remaining()?)?;
        match status.as_ref().map(|s| (s.activity, s.broken.as_deref())) {
            None => Action::Finish(None),
            Some((_, Some(RELEASE_PENDING)))
                if exact && value.get_text("state") == Some("Unmounted") =>
            {
                Action::Finish(Some(value))
            }
            Some((_, Some(RELEASE_PENDING))) if lost => Action::Release,
            Some(
                (Closing, Some(REVOKED_BEFORE_DETACH))
                | (Closing | Uncertain, Some(DETACH_RETRYABLE)),
            ) if lost => Action::Revoke,
            _ if guard::admits(value) => Action::Revoke,
            _ => return guard::repeat(value),
        }
    } else {
        Action::Revoke
    };
    let guard = take_turn(&state.directory)?;
    let current = match (prior(), target) {
        (Err(error), Some(token)) if error.code == "Busy" => {
            drop(guard);
            return guard::join(&state, token, deadline);
        }
        (value, _) => value?,
    };
    if current != first {
        let latest = current.ok_or_else(|| guard::missing_receipt(&state, target))?;
        return guard::repeat(&guard::project_witness(latest));
    }
    if let (Some(value), None) = (&projected, target) {
        if !guard::admits(value) {
            return guard::repeat(value);
        }
    }
    // The private record identifies both Ready and Unattached entries.
    // Re-read it under the guard and reject a changed daemon before
    // settling commands. The daemon checks the full token at admission.
    let Some(token) = discovery::workspace_token(&state, path)?.filter(|t| Some(*t) == target)
    else {
        // The owner can unlink JSON after publishing the exact receipt.
        return expected.map_or_else(
            || Err(refused("NotMounted", path)),
            |id| departed(&state.directory, id),
        );
    };
    if !same_daemon() {
        return Err(refused("StaleSandbox", "the recorded daemon changed"));
    }
    if let Action::Finish(saved) = action {
        guard::recover_terminal(&state, path, token, deadline, saved, guard)?;
        return guard::find_token(&state, token)?
            .as_ref()
            .or(saved)
            .map_or_else(|| Err(refused("NotMounted", path)), guard::repeat);
    }
    let mut attempt = guard::begin(&state, token, path)?;
    drop(guard);
    // Each recovery connection has one slot. A lost acknowledgement
    // never authorizes a detach, even when the owner appears revoked.
    let dial = state.controls.dial();
    let ticket = if let Action::Release = action {
        None
    } else {
        let revoke = remaining().and_then(|wait| {
            dial.recovery(wait, |control| workspace(control).revoke_for_unmount(token))
        });
        match revoke {
            Ok(Ok(ticket)) => Some(ticket),
            Ok(Err(failure)) => {
                if !failure.attempted() {
                    guard::cancel(&attempt)?;
                }
                return Err(refusal::failure(failure));
            }
            Err(error) => {
                guard::cancel(&attempt)?;
                return Err(error);
            }
        }
    };
    // A dial or witness write failure leaves revocation intact. Only a
    // definite non-send after the write rolls back to that same witness.
    let reply = dial.recovery(remaining()?, |control| {
        guard::detaching(&mut attempt)?;
        Ok::<_, SdkRefusal>(match ticket {
            Some(ticket) => workspace(control).detach_revoked(token, ticket),
            None => workspace(control).resume_release(token),
        })
    })??;
    let (outcome, missing) = match reply {
        Ok(answer) => (Ok(values::unmounted(&answer)), false),
        Err(failure) if matches!(&failure.cause, OperationCause::Exchange(_)) => {
            let sent = failure.attempted();
            let outcome = Err(refusal::failure(failure));
            if !sent {
                return match guard::cancel(&attempt) {
                    Ok(()) => outcome,
                    Err(error) => guard::cleanup_failure(outcome, error),
                };
            }
            // Presence cannot fence a delayed send. Keep the witness unless
            // the exact token has departed.
            if remaining().and_then(|wait| discovery::missing_for_recovery(&state, token, wait))
                != Ok(true)
            {
                return outcome;
            }
            (outcome, true)
        }
        Err(failure) => {
            let error = refusal::failure(failure);
            if error.code == "Missing" && error.detail.get_text("phase") == Some("admission") {
                (Ok(values::unmounted(&Unmounted::Closed)), false)
            } else {
                (Err(error), false)
            }
        }
    };
    guard::conclude(&state, token, deadline, &attempt, path, outcome, missing)
}

/// Whether `refusal`, the daemon lookup's for the call's Store, says no
/// daemon of it runs in a Sandbox whose environment does: none is recorded
/// (`NotMounted`), or the recorded one is gone (`containerGone`) while the
/// environment itself still runs. A gone environment keeps its refusal:
/// `sandbox remove` reclaims it.
fn orphaned(host: &Host, refusal: &SdkRefusal) -> bool {
    match refusal.code.as_str() {
        "NotMounted" => true,
        _ if refusal.detail.get_bool("containerGone") => {
            layerfs_sandbox::lifecycle::registry::environment(host).is_ok()
        }
        _ => false,
    }
}
