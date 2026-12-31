//! What [`mount`](super::serve::mount) answers when the single Mount request
//! failed: on a definite attach refusal the daemon already undid the binding
//! itself; on an uncertain outcome or kept custody the pending Workspace record
//! stays so `workspace unmount` can clear it.
use layerfs_home::reply::outcome::{shell_word, with_fix, with_next};
use layerfs_protocol::daemon::{ControlCode, Reply};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_sandbox::record::built_ins::is_host;
use layerfs_sandbox::route::daemon::refusal;
use layerfs_sandbox::{BoundWorkspace, MountFailure, OperationCause};

/// Whether a Mount failure definitely left nothing mounted or bound in the
/// daemon, so control removes the pending Workspace record it wrote before
/// sending.
pub(crate) fn is_definite_clean_failure(failure: &MountFailure) -> bool {
    match &failure.failure.cause {
        OperationCause::Unexpected(Reply::SdkRefused(refusal)) => {
            refusal.detail.get("released") != Some(&SdkValue::Bool(false))
        }
        OperationCause::Remote(refused) => refused.code != ControlCode::Unknown,
        _ => !failure.failure.attempted(),
    }
}

/// A mount's failure after its placement: the refusal the call answers.
/// The daemon performs bind + attach in one request and undoes the bind itself
/// on definite attach refusals.
pub(crate) fn finish_mount_failure(
    (sandbox, store): (&str, &str),
    workspace_id: &str,
    failure: Box<MountFailure>,
) -> SdkRefusal {
    let refusal = match &failure.failure.cause {
        OperationCause::Unexpected(Reply::SdkRefused(refusal)) => {
            if refusal.detail.get("released") == Some(&SdkValue::Bool(false)) {
                return still_bound_id(refusal.clone(), sandbox, workspace_id);
            }
            refusal.clone()
        }
        OperationCause::Remote(refused) if refused.code != ControlCode::Unknown => SdkRefusal {
            code: "Failed".to_owned(),
            ..refusal::failure(failure.failure)
        },
        OperationCause::Remote(refused) if refused.phase == "unmount:still_mounted" => {
            let mut err = with_next(
                refusal::mount_failure(failure),
                "workspace",
                SdkValue::text(workspace_id),
            );
            err.detail = layerfs_home::disk::with_field(
                err.detail,
                "phase",
                SdkValue::text("unmount:still_mounted"),
            );
            return err;
        }
        _ => {
            let mut err = refusal::failure(failure.failure);
            if err.detail.get_bool(refusal::ATTEMPTED) || err.code == "Unknown" {
                err = with_next(err, "workspace", SdkValue::text(workspace_id));
            }
            return layerfs_store::backend::postgresql::open::daemon_session_refused(
                sandbox, store, err,
            );
        }
    };
    layerfs_store::backend::postgresql::open::daemon_session_refused(sandbox, store, refusal)
}

/// Name the Workspace binding and recovery when synchronous release did not finish.
pub fn still_bound(refusal: SdkRefusal, sandbox: &str, bound: &BoundWorkspace) -> SdkRefusal {
    let id = layerfs_protocol::sdk::hex(&bound.token.workspace.to_bytes());
    still_bound_id(refusal, sandbox, &id)
}

fn still_bound_id(refusal: SdkRefusal, sandbox: &str, id: &str) -> SdkRefusal {
    if refusal.detail.get("released") != Some(&SdkValue::Bool(false)) {
        return refusal;
    }
    let mut refusal = with_next(refusal, "workspace", SdkValue::text(id));
    if is_host(sandbox) {
        refusal.message.push_str(&format!(
            "; Workspace {id} stays bound in the host environment because release failed. Unmount it with `layerfs workspace unmount` or restart the host daemon."
        ));
        return refusal;
    }
    refusal.message.push_str(&format!(
        "; Workspace {id} stays bound in Sandbox {sandbox} because release failed. Unmount it with `layerfs workspace unmount`, or remove the Sandbox with `layerfs sandbox remove {sandbox} --force`."
    ));
    with_fix(
        refusal,
        format!("layerfs sandbox remove {} --force", shell_word(sandbox)),
    )
}
