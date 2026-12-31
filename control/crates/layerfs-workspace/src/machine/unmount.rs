//! Destructive unmount and exact-generation cleanup.
use super::{reclaim_store_if_gone, values};
use layerfs_home::reply::outcome::{refused, Outcome};
use layerfs_home::reply::values::required;
use layerfs_protocol::sdk::SdkRefusal;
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
    let matches_path = |record: &layerfs_sandbox::record::WorkspaceRecord| {
        record.path() == Some(path) && record.store() == Some(host.store.as_str())
    };
    let departed = |directory: &std::path::Path, id: &str| {
        if let Some((record, receipt)) = unmount_guard::completed(directory, id)? {
            if matches_path(&record) {
                return Ok(unmount_guard::answer(&receipt));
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
    use layerfs_sandbox::record::{discovery, unmount_guard};
    let lookup_record = |directory: &std::path::Path| {
        if let Some(id) = expected {
            Ok(discovery::workspace_by_id(directory, id)?
                .filter(|(_, record)| matches_path(record)))
        } else {
            discovery::find_workspace_by_field(directory, "path", path, matches_path)
        }
    };
    let directory = discovery::sandbox_dir(host).ok();
    if let Some(directory) = directory.filter(|directory| directory.is_dir()) {
        let _owned_guard = take_turn(&directory)?;
        let found = lookup_record(&directory)?;
        if let Some(id) = expected {
            if found.is_none() {
                return departed(&directory, id);
            }
        }
        if let Some(store) = found.as_ref().and_then(|(_, record)| record.store()) {
            if let Some((store, handed)) = reclaim_store_if_gone(host, &directory, store)? {
                return Ok(values::unmounted_reclaimed(&store, &handed));
            }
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
                if lookup_record(&directory)?.is_none() {
                    return departed(&directory, id);
                }
            }
            return discovery::forget_orphan_held(host, path, &directory, turn)?
                .then(|| values::unmounted(&Unmounted::Closed))
                .ok_or(refusal);
        }
        Err(refusal) => return Err(refusal),
    };
    use layerfs_protocol::daemon::{
        Activity, DETACH_RETRYABLE, RELEASE_PENDING, REVOKED_BEFORE_DETACH,
    };
    let found = match expected {
        Some(id) => discovery::workspace_by_id(&state.directory, id)?
            .filter(|(_, record)| matches_path(record)),
        None => discovery::workspace_record(&state, path)?,
    };
    let Some((_file, record)) = found else {
        return Err(refused("NotMounted", path));
    };
    let token = if record.namespace().is_some() {
        discovery::token_of(&record)?
    } else {
        // A pending mount whose answer was lost has no namespace yet.
        // Query the daemon registry on the reserved recovery connection.
        let wsid = layerfs_home::reply::values::required(record.id(), "id")?.to_owned();
        if let Some(id) = expected {
            if wsid != id {
                return departed(&state.directory, id);
            }
        }
        match discovery::resolve_pending_mount(&state, &wsid, remaining()?)? {
            discovery::PendingMount::Binding => {
                return Err(refused(
                    "Busy",
                    format!(
                        "Workspace {wsid} mount is still in progress; retry unmount once it settles"
                    ),
                ));
            }
            discovery::PendingMount::Absent => {
                let guard = take_turn(&state.directory)?;
                // Re-verify under the Sandbox discovery turn: a concurrent mount
                // holds this turn while transitioning the pending record to a
                // mounted record (or removing it on clean refusal).
                match discovery::workspace_by_id(&state.directory, &wsid)? {
                    None => {
                        drop(guard);
                        return Err(refused("NotMounted", path));
                    }
                    Some((_, current)) if current.namespace().is_some() => {
                        drop(guard);
                        discovery::token_of(&current)?
                    }
                    Some((current_file, _)) => {
                        // Still pending with no concurrent mount holding the turn:
                        // confirm the daemon still reports Absent before forgetting.
                        match discovery::resolve_pending_mount(&state, &wsid, remaining()?)? {
                            discovery::PendingMount::Absent => {
                                layerfs_sandbox::exec::settle::close_workspace(
                                    &state.directory,
                                    &state.id,
                                    &wsid,
                                    deadline,
                                )?;
                                let _sandbox =
                                    layerfs_sandbox::record::lock_in(&state.directory, &state.id)?;
                                discovery::forget_records(&current_file)?;
                                drop(guard);
                                return Ok(values::unmounted(&Unmounted::Closed));
                            }
                            discovery::PendingMount::Binding => {
                                drop(guard);
                                return Err(refused(
                                    "Busy",
                                    format!(
                                        "Workspace {wsid} mount is still in progress; retry unmount once it settles"
                                    ),
                                ));
                            }
                            discovery::PendingMount::Bound(namespace) => {
                                drop(guard);
                                let bytes = layerfs_protocol::sdk::unhex(&wsid)
                                    .filter(|b| b.len() == 32)
                                    .ok_or_else(|| {
                                        refused("InvalidInput", "Workspace record id")
                                    })?;
                                let workspace = layerfs_history::WorkspaceId::from_slice(&bytes)
                                    .map_err(layerfs_home::reply::outcome::failed)?;
                                layerfs_protocol::daemon::WorkspaceToken {
                                    workspace,
                                    namespace,
                                }
                            }
                        }
                    }
                }
            }
            discovery::PendingMount::Bound(namespace) => {
                let bytes = layerfs_protocol::sdk::unhex(&wsid)
                    .filter(|b| b.len() == 32)
                    .ok_or_else(|| refused("InvalidInput", "Workspace record id"))?;
                let workspace = layerfs_history::WorkspaceId::from_slice(&bytes)
                    .map_err(layerfs_home::reply::outcome::failed)?;
                layerfs_protocol::daemon::WorkspaceToken {
                    workspace,
                    namespace,
                }
            }
        }
    };
    let wsid = layerfs_protocol::sdk::hex(&token.workspace.to_bytes());
    if let Some(id) = expected {
        if wsid != id {
            return departed(&state.directory, id);
        }
    }
    let guard = take_turn(&state.directory)?;
    let owner = unmount_guard::begin(&state, token)?;
    let prior = unmount_guard::pending(&state, token)?;
    drop(guard);

    // A crash leaves no local phase to replay. Probe this exact token on
    // the reserved connection, without blocking the Sandbox turn.
    let status = discovery::recovery_status(&state, token, remaining()?)?;
    let guard = take_turn(&state.directory)?;
    let still_same = discovery::workspace_by_id(&state.directory, &wsid)?.is_some_and(|(_, r)| {
        r.store() == Some(state.store.as_str())
            && r.path() == Some(path)
            && r.id() == Some(wsid.as_str())
            && r.namespace().is_none_or(|ns| ns == token.namespace)
    });
    if !owner.is_current(&discovery::workspace_file(&state, token))? || !still_same {
        return departed(&state.directory, &wsid);
    }
    if discovery::recorded_instance(&state.directory, &state.store)
        != Some(state.controls.dial().instance)
        || unmount_guard::pending(&state, token)? != prior
    {
        return Err(refused("StaleSandbox", "unmount binding changed"));
    }
    drop(guard);

    let saved = prior
        .as_ref()
        .filter(|value| unmount_guard::released(value));
    let broken = status.as_ref().and_then(|s| s.broken.as_deref());
    let release = broken == Some(RELEASE_PENDING);
    let result = if status.is_none() || (saved.is_some() && !release) {
        // Absence proves departure only. It says nothing about a Commit.
        None
    } else {
        let ticket = if release {
            None
        } else {
            let staged = matches!(broken, Some(DETACH_RETRYABLE | REVOKED_BEFORE_DETACH));
            if !staged
                && (prior.is_some()
                    || status
                        .as_ref()
                        .is_some_and(|s| s.activity == Activity::Closing))
            {
                return Err(refused(
                    "Unknown",
                    "daemon has not confirmed detach custody",
                ));
            }
            // The daemon invalidates any older ticket before granting this
            // one. An admitted detach can never obtain a second ticket.
            Some(
                state
                    .controls
                    .dial()
                    .recovery(remaining()?, |control| {
                        workspace(control).revoke_for_unmount(token)
                    })?
                    .map_err(refusal::failure)?,
            )
        };
        Some(
            state
                .controls
                .dial()
                .recovery(remaining()?, |control| match ticket {
                    Some(ticket) => workspace(control).detach_revoked(token, ticket),
                    None => workspace(control).resume_release(token),
                })?,
        )
    };
    let (outcome, detached) = match result {
        None => (
            Ok(saved.map_or_else(unmount_guard::uncertain, unmount_guard::answer)),
            true,
        ),
        Some(Ok(answer)) => (
            Ok(saved.map_or_else(|| values::unmounted(&answer), unmount_guard::answer)),
            true,
        ),
        Some(Err(failure)) if matches!(&failure.cause, OperationCause::Exchange(_)) => {
            let attempted = failure.attempted();
            let error = refusal::failure(failure);
            if !attempted
                || !matches!(
                    remaining()
                        .and_then(|wait| discovery::missing_for_recovery(&state, token, wait)),
                    Ok(true)
                )
            {
                return Err(error);
            }
            (Err(error), true)
        }
        Some(Err(failure)) => {
            let error = refusal::failure(failure);
            let departed = error.detail.get_text("phase") == Some("force:detached");
            if !departed
                && error.detail.get_text("phase") != Some("unmount:still_mounted")
                && error.detail.get_text("stage") != Some("Detach")
            {
                return Err(error);
            }
            (Err(error), departed)
        }
    };
    let finish = || {
        // Convert unresolved legacy results before removing old sidecars.
        if detached && saved.is_none_or(|value| value.get("state").is_some()) {
            let unknown = unmount_guard::uncertain();
            let original = saved.map(unmount_guard::answer);
            let evidence = original
                .as_ref()
                .or_else(|| outcome.as_ref().ok())
                .unwrap_or(&unknown);
            if evidence.get_text("commit") == Some("unknown")
                || !matches!(evidence.get_text("cleanup"), None | Some("Gone"))
            {
                unmount_guard::retain(&state, token, evidence)?;
            }
        }
        layerfs_sandbox::exec::settle::close_workspace(
            &state.directory,
            &state.id,
            &wsid,
            deadline,
        )?;
        if detached {
            unmount_guard::cleanup(&state, token, deadline)?;
        }
        Ok(())
    };
    match finish() {
        Ok(()) => outcome,
        Err(error) => unmount_guard::cleanup_failure(outcome, error),
    }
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
