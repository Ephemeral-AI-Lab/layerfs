//! What [`mount`](super::serve::mount) answers when its bind or its attach
//! failed: a Workspace the daemon keeps bound is released when its refusal
//! of the attach was definite, and named when it stays bound.
use layerfs_home::reply::outcome::{shell_word, with_fix, with_next};
use layerfs_protocol::daemon::{ControlCode, Reply};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_sandbox::record::built_ins::is_host;
use layerfs_sandbox::route::daemon::refusal;
use layerfs_sandbox::{
    BoundWorkspace, MountFailure, OperationCause, OperationFailure, WorkspaceApi,
};

/// A mount's failure after its placement: the refusal the call answers.
///
/// Nothing bound is the daemon's own refusal, as it came (a missing project
/// or Branch), or in plain words when it could make no session to its
/// PostgreSQL Store `store`. With the Workspace bound, what stopped the
/// attach decides:
///
/// - its `Unsupported` answer to a writeback or allow_other attach it cannot
///   serve: [`still_bound`];
/// - a definite refusal, any code but `Unknown`: the daemon kept nothing of
///   the attempt, and a Workspace that was never mounted holds no work. One
///   discarding `Unmount` on the connection the mount used releases it, and
///   the call answers `Failed` in the daemon's own words (#1342). An
///   unmount refused `Missing` at admission ([`absent`]) found nothing
///   bound and answers the same. An unmount that fails or is refused
///   otherwise is not sent again;
/// - anything else: the attach's outcome is not known (a lost reply, an
///   answer this call cannot read, `Unknown`), or the daemon kept its
///   custody. Nothing more is sent to a Workspace that may own a kernel
///   mount.
///
/// A Workspace that stays bound is named by the refusal ([`stays_bound`]).
pub(crate) fn finish_mount_failure(
    api: &mut WorkspaceApi<'_>,
    (sandbox, store): (&str, &str),
    failure: Box<MountFailure>,
) -> SdkRefusal {
    if failure.bound.is_none() {
        let refusal = match &failure.failure.cause {
            // the daemon's lookup refusal: the call's answer
            OperationCause::Unexpected(Reply::SdkRefused(refusal)) => refusal.clone(),
            _ => refusal::mount_failure(failure),
        };
        return layerfs_store::backend::postgresql::open::daemon_session_refused(
            sandbox, store, refusal,
        );
    }
    match (failure.bound.as_ref(), &failure.failure.cause) {
        // its refusal of a writeback or allow_other attach (`Unsupported`),
        // after which it released the bind unless that Workspace has changes
        (Some(bound), OperationCause::Unexpected(Reply::SdkRefused(refusal))) => {
            still_bound(refusal.clone(), sandbox, bound)
        }
        // A definite refusal leaves the Workspace bound and never mounted:
        // one discarding unmount on the same connection releases it.
        (Some(bound), OperationCause::Remote(refused)) if refused.code != ControlCode::Unknown => {
            let id = id(bound);
            // a discarding unmount is never answered `Dirty`. A mount's
            // failed attach answers `Failed` in the daemon's words: its
            // control code is not a call's (`Busy` there is a mount point in
            // use, not a daemon to wait for)
            match api.unmount_checked(bound.token, true) {
                Ok(_) => released(failure),
                // the daemon holds no such Workspace: as released as an
                // `Unmounted` answer, and nothing is left to end
                Err(release) if absent(&release) => released(failure),
                Err(release) => stays_bound(sandbox, &id, failure, Some(release)),
            }
        }
        // the attach's outcome is not known, or the daemon kept its custody:
        // nothing more is sent to that Workspace
        (Some(bound), _) => {
            let id = id(bound);
            stays_bound(sandbox, &id, failure, None)
        }
        (None, _) => refusal::mount_failure(failure),
    }
}

/// A refused writeback attach whose bind the daemon kept (`released:
/// false`: the Workspace has changes): the refusal says so, names the
/// Workspace (`next.workspace`, its id) and how to end it. It is bound but
/// not mounted and not recorded, so no Workspace handle names it; only a
/// forced `sandbox remove` ends it, discarding its changes with the rest
/// of the Sandbox. The host environment is never removed: its daemon
/// releases the binding only when it exits.
pub fn still_bound(refusal: SdkRefusal, sandbox: &str, bound: &BoundWorkspace) -> SdkRefusal {
    if refusal.detail.get("released") != Some(&SdkValue::Bool(false)) {
        return refusal;
    }
    let id = id(bound);
    let mut refusal = with_next(refusal, "workspace", SdkValue::text(&id));
    // its daemon does not end itself while it holds a binding, so the
    // `fix` a Sandbox gets would be refused here
    if is_host(sandbox) {
        refusal.message.push_str(&format!(
            "; Workspace {id} stays bound in the host environment with changes, not mounted: no Workspace handle names it, and the host environment is never removed, so no `sandbox remove` ends it: its daemon releases it only when it exits"
        ));
        return refusal;
    }
    refusal.message.push_str(&format!(
        "; Workspace {id} stays bound in Sandbox {sandbox} with changes, not mounted: no Workspace handle names it, and `layerfs sandbox remove {sandbox} --force` ends it, discarding its changes and every other Workspace of that Sandbox"
    ));
    with_fix(
        refusal,
        format!("layerfs sandbox remove {} --force", shell_word(sandbox)),
    )
}

/// [`refusal::mount_failure`] of a mount whose Workspace stays bound: the
/// refusal names it (`next.workspace`, its id), which no Workspace handle
/// records. `release`, the unmount that was to release it and did not, is
/// said too, with how the binding ends: a forced `sandbox remove` in a
/// Sandbox; the host environment is never removed, so only its daemon's
/// exit.
fn stays_bound(
    sandbox: &str,
    id: &str,
    failure: Box<MountFailure>,
    release: Option<Box<OperationFailure>>,
) -> SdkRefusal {
    let mut refusal = with_next(
        refusal::mount_failure(failure),
        "workspace",
        SdkValue::text(id),
    );
    let Some(release) = release else {
        return refusal;
    };
    let release_attempted = release.attempted();
    refusal.message.push_str(&format!(
        "; the unmount that releases it failed too: {}",
        refusal::failure(release).message
    ));
    if release_attempted {
        refusal.detail = layerfs_home::disk::with_field(
            refusal.detail,
            refusal::ATTEMPTED,
            SdkValue::Bool(true),
        );
        refusal = with_next(refusal, refusal::ATTEMPTED, SdkValue::Bool(true));
    }
    if is_host(sandbox) {
        refusal.message.push_str("; no Workspace handle names it, and the host environment is never removed, so no `sandbox remove` ends it: its daemon releases it only when it exits");
        return refusal;
    }
    refusal.message.push_str(&format!(
        "; no Workspace handle names it, and `layerfs sandbox remove {sandbox} --force` ends it with the rest of that Sandbox"
    ));
    with_fix(
        refusal,
        format!("layerfs sandbox remove {} --force", shell_word(sandbox)),
    )
}

/// The answer of a mount whose Workspace was released after its attach
/// was refused: `Failed` in the daemon's words and phase.
fn released(failure: Box<MountFailure>) -> SdkRefusal {
    SdkRefusal {
        code: "Failed".to_owned(),
        ..refusal::failure(failure.failure)
    }
}

/// The release unmount's refusal says the daemon holds no Workspace of
/// that token: `Missing` at its admission, a settled release, as
/// `workspace.unmount` reads it too. A `Missing` after admission (a Close
/// that failed) is not.
fn absent(release: &OperationFailure) -> bool {
    matches!(&release.cause, OperationCause::Remote(refused)
        if refused.code == ControlCode::Missing && refused.phase == "admission")
}

/// The Workspace `bound` names, as a refusal shows it (64 hex digits).
fn id(bound: &BoundWorkspace) -> String {
    layerfs_protocol::sdk::hex(&bound.token.workspace.to_bytes())
}
