//! Destructive unmount and exact-generation cleanup.
use super::{reclaim_if_gone, values};
use layerfs_home::reply::outcome::Outcome;
use layerfs_home::reply::values::required;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_sandbox::internal::workspace;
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
    let departed = |directory: &std::path::Path, id: &str| {
        if let Some((record, receipt)) = unmount_guard::completed(directory, id)? {
            if record.path() == Some(path) && record.store() == Some(host.store.as_str()) {
                return unmount_guard::repeat(&receipt);
            }
        }
        Err(layerfs_home::reply::outcome::refused("NotMounted", path))
    };
    let start = std::time::Instant::now();
    let deadline = start + UNMOUNT_STATUS_WAIT;
    let remaining = || {
        UNMOUNT_STATUS_WAIT
            .checked_sub(start.elapsed())
            .filter(|left| !left.is_zero())
            .ok_or_else(|| layerfs_home::reply::outcome::refused("Capacity", "force wait expired"))
    };
    let take_turn = |dir: &std::path::Path| {
        if held.is_some() {
            return Ok(None);
        }
        discovery::guard_soon(dir, remaining()?)?
            .map(Some)
            .ok_or_else(|| layerfs_home::reply::outcome::refused("Capacity", "Sandbox turn busy"))
    };
    // its daemon definitively gone: it is closed with that daemon's
    // Workspaces, its stale mount detached first (one-root §3.4a); another
    // Store's record can name the same `--path` folder
    let directory = layerfs_sandbox::record::discovery::sandbox_dir(host).ok();
    if let Some(directory) = directory.filter(|directory| directory.is_dir()) {
        let _owned_guard = take_turn(&directory)?;
        if let Some(id) = expected {
            if !discovery::workspaces(&directory)?
                .into_iter()
                .any(|(_, record)| {
                    record.id() == Some(id)
                        && record.path() == Some(path)
                        && record.store() == Some(host.store.as_str())
                })
            {
                return departed(&directory, id);
            }
        }
        if let Some((store, handed)) = reclaim_if_gone(host, &directory, |record| {
            record.store() == Some(host.store.as_str()) && record.path() == Some(path)
        })? {
            return values::unmounted_reclaimed(&store, &handed);
        }
    }
    use layerfs_sandbox::record::{discovery, unmount_guard};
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
                    .find(|(_, record)| {
                        record.store() == Some(host.store.as_str()) && record.path() == Some(path)
                    })
                    .and_then(|(_, record)| record.id())
                    != Some(id)
                {
                    return departed(&directory, id);
                }
            }
            let forgotten = discovery::forget_orphan_held(host, path, true, &directory, turn)?;
            return match forgotten {
                true => values::unmounted(&Unmounted::Closed),
                false => Err(refusal),
            };
        }
        Err(refusal) => return Err(refusal),
    };
    // A fresh force needs no owner observation or pooled call. Only a
    // prior attempt needs a probe to reconcile a crash (#538).
    let target = discovery::workspace_token(&state, path)?;
    if let Some(id) = expected {
        if target.is_none_or(|token| layerfs_protocol::sdk::hex(&token.workspace.to_bytes()) != id)
        {
            return departed(&state.directory, id);
        }
    }
    let prior = || match target {
        Some(token) => unmount_guard::find_token(&state, token),
        None => unmount_guard::find_in(&state.directory, path),
    };
    // A concurrent caller may only join the existing operation, never
    // turn a deferred observation into a second detach.
    let first = match (prior(), target) {
        (Err(error), Some(token)) if error.code == "Busy" => {
            return unmount_guard::join(&state, token, deadline);
        }
        (value, _) => value?,
    };
    use layerfs_protocol::daemon::{Activity, DETACH_RETRYABLE, REVOKED_BEFORE_DETACH};
    let mut staged = None;
    let mut release_only = false;
    if let (Some(value), Some(token)) = (&first, target) {
        let instance = layerfs_protocol::sdk::hex(&state.controls.dial().instance);
        if value.get_text("instance").is_some_and(|id| id != instance)
            || discovery::recorded_instance(&state.directory, &state.store)
                != Some(state.controls.dial().instance)
        {
            return Err(layerfs_home::reply::outcome::refused(
                "StaleSandbox",
                "unmount belongs to another daemon",
            ));
        }
        match discovery::recovery_status(&state, token, remaining()?)? {
            None => {
                unmount_guard::terminalize_missing(&state, path, target, deadline)?;
                return prior()?.as_ref().map_or_else(
                    || Err(layerfs_home::reply::outcome::refused("NotMounted", path)),
                    unmount_guard::repeat,
                );
            }
            Some(status)
                if status.broken.as_deref() == Some(layerfs_protocol::daemon::RELEASE_PENDING)
                    && value.get_text("instance") == Some(instance.as_str())
                    && value.get_text("state") == Some("Unmounted") =>
            {
                // The previous caller saved the detach receipt but died
                // before unlinking JSON. Finish that exact terminal record.
                state
                    .controls
                    .dial()
                    .recovery(remaining()?, |control| {
                        workspace(control).resume_release(token)
                    })?
                    .map_err(refusal::failure)?;
                unmount_guard::terminalize_missing(&state, path, target, deadline)?;
                return prior()?
                    .as_ref()
                    .map_or_else(|| unmount_guard::repeat(value), unmount_guard::repeat);
            }
            Some(status)
                if status.broken.as_deref() == Some(layerfs_protocol::daemon::RELEASE_PENDING)
                    && value.get_text("instance") == Some(instance.as_str())
                    && value.get_text("code") == Some("Unknown") =>
            {
                // Lost detach reply: the daemon still owns the original
                // receipt. No new abort or detach.
                staged = value.get_text("attempt");
                release_only = staged.is_some();
            }
            Some(status)
                if matches!(
                    (status.activity, status.broken.as_deref()),
                    (Activity::Closing, Some(REVOKED_BEFORE_DETACH))
                        | (
                            Activity::Closing | Activity::Uncertain,
                            Some(DETACH_RETRYABLE)
                        )
                ) && value.get_text("instance") == Some(instance.as_str())
                    && value.get_text("code") == Some("Unknown") =>
            {
                staged = value.get_text("attempt");
            }
            _ => {}
        }
        if staged.is_none() && !unmount_guard::admits(value, true) {
            return unmount_guard::repeat(value);
        }
    }
    let guard = take_turn(&state.directory)?;
    match (prior(), target) {
        (Err(error), Some(token)) if error.code == "Busy" => {
            drop(guard);
            return unmount_guard::join(&state, token, deadline);
        }
        (value, _) => {
            if let Some(value) = value? {
                let proven = staged.is_some() && value.get_text("attempt") == staged;
                if !proven && !unmount_guard::admits(&value, true) {
                    return unmount_guard::repeat(&value);
                }
            }
        }
    }
    // The private record identifies both Ready and Unattached entries.
    // Re-read it under the guard and reject a changed daemon before
    // settling commands. The daemon checks the full token at admission.
    let token = discovery::workspace_token(&state, path)?
        .filter(|token| Some(*token) == target)
        .ok_or_else(|| layerfs_home::reply::outcome::refused("NotMounted", path))?;
    if discovery::recorded_instance(&state.directory, &state.store)
        != Some(state.controls.dial().instance)
    {
        return Err(layerfs_home::reply::outcome::refused(
            "StaleSandbox",
            "the recorded daemon changed",
        ));
    }
    let wsid = layerfs_protocol::sdk::hex(&token.workspace.to_bytes());
    let mut attempt = unmount_guard::begin(&state, token, path, true)?;
    drop(guard);
    // The reserved slot serves one operation per connection. Release it
    // between revocation and detach. Only a positive acknowledgement
    // permits detach. An unanswered revocation is safe to re-request
    // explicitly for this token, never to infer from a path or timeout.
    let ticket = if release_only {
        None
    } else {
        let revoke = remaining().and_then(|wait| {
            state
                .controls
                .dial()
                .recovery(wait, |control| workspace(control).revoke_for_unmount(token))
        });
        Some(match revoke {
            Ok(Ok(ticket)) => ticket,
            Ok(Err(failure)) => {
                if !failure.attempted() {
                    unmount_guard::cancel(&attempt)?;
                }
                return Err(refusal::failure(failure));
            }
            Err(error) => {
                unmount_guard::cancel(&attempt)?;
                return Err(error);
            }
        })
    };
    let mut detach_recorded = false;
    let mut sent = false;
    let mut unanswered = false;
    let outcome = (|| {
        let result = state.controls.dial().recovery(remaining()?, |control| {
            unmount_guard::detaching(&mut attempt)?;
            detach_recorded = true;
            sent = true;
            Ok::<_, SdkRefusal>(match ticket {
                Some(ticket) => workspace(control).detach_revoked(token, ticket),
                None => workspace(control).resume_release(token),
            })
        })??;
        // A request whose sending was never attempted reached no daemon:
        // the attempt's record is undone like a call that never connected.
        // One that was attempted may have run; without an answer, only a
        // pre-depart attempt may be restored (`finish` below).
        let answered = |failure: Box<layerfs_sandbox::OperationFailure>| {
            if let OperationCause::Exchange(exchange) = &failure.cause {
                if exchange.attempted {
                    unanswered = true;
                } else {
                    sent = false;
                }
            }
            refusal::failure(failure)
        };
        values::unmounted(&result.map_err(answered)?)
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
        // An unavailable probe proves neither presence nor departure. Keep
        // the forced witness just as for a caller crash. The next call must
        // inspect this token before sending anything or settling commands.
        match remaining().and_then(|wait| discovery::missing_for_recovery(&state, token, wait)) {
            Ok(true) => true,
            // A still-present entry may precede a delayed request on the
            // first connection. Status alone cannot authorize a resend.
            Ok(false) | Err(_) => return outcome,
        }
    } else {
        false
    };
    // Preserve the daemon's known outcome before any discovery-lock wait.
    // A file/cleanup failure is separate from an already successful detach.
    let publication = if !sent {
        // A failed dial or pre-send record write still has the
        // revocation witness. Never restore the earlier open state.
        if detach_recorded {
            unmount_guard::cancel(&attempt).map(|()| false)
        } else {
            Ok(false)
        }
    } else {
        layerfs_sandbox::record::unmount_guard::finish(
            &attempt, path, &outcome, unanswered, detached,
        )
    };
    // Revocation alone does not prove that the daemon attempted detach.
    // Never signal a replacement generation, or infer detach from a timeout.
    let attempted = sent
        && (outcome.is_ok()
            || detached
            || outcome.as_ref().is_err_and(|error| {
                matches!(
                    error.detail.get_text("phase"),
                    Some("force:detached" | "unmount:still_mounted")
                ) || error.detail.get_text("stage") == Some("Detach")
            }));
    let commands = if attempted {
        layerfs_sandbox::exec::settle::settle_until(
            &state.directory,
            &state.id,
            Some(&wsid),
            deadline,
        )
    } else {
        Ok(())
    };
    if let Err(error) = commands {
        if publication.is_ok() && (outcome.is_ok() || detached || matches!(publication, Ok(true))) {
            let _ = unmount_guard::settled(&attempt, Some(&error));
        }
        return unmount_guard::cleanup_failure(outcome, error);
    }
    let terminal = match publication {
        Ok(terminal) => terminal,
        Err(error) => {
            return layerfs_sandbox::record::unmount_guard::cleanup_failure(outcome, error)
        }
    };
    if outcome.is_ok() || terminal {
        let cleanup = unmount_guard::cleanup(&state, token, deadline);
        let saved = unmount_guard::settled(&attempt, cleanup.as_ref().err());
        if let Err(error) = cleanup.and(saved) {
            return unmount_guard::cleanup_failure(outcome, error);
        }
    }
    outcome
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
