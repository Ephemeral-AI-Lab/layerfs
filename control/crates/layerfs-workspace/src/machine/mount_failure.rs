//! What [`mount`](super::serve::mount) answers when its Mount request failed.
//! On a definite refusal the daemon has undone the binding itself; on an
//! unknown outcome, or a binding it kept, the Workspace's record stays, so
//! `workspace unmount` clears it.
use layerfs_home::reply::outcome::{shell_word, with_fix, with_next};
use layerfs_protocol::daemon::{ControlCode, Reply};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_sandbox::record::built_ins::is_host;
use layerfs_sandbox::record::reopen::recorded_process;
use layerfs_sandbox::route::daemon::refusal;
use layerfs_sandbox::{OperationCause, OperationFailure};

/// Whether `failure` left nothing mounted or bound in the daemon.
pub(crate) fn nothing_kept(failure: &OperationFailure) -> bool {
    match &failure.cause {
        OperationCause::Unexpected(Reply::SdkRefused(refusal)) => {
            refusal.detail.get("released") != Some(&SdkValue::Bool(false))
        }
        OperationCause::Remote(refused) => refused.code != ControlCode::Unknown,
        _ => !failure.attempted(),
    }
}

/// The refusal a mount of Workspace `id` by Sandbox `sandbox`'s daemon of
/// Store `store` answers for `failure`. One that may have left it there names
/// it (`next.workspace`).
pub(crate) fn answer(
    directory: &std::path::Path,
    (sandbox, store): (&str, &str),
    id: &str,
    failure: Box<OperationFailure>,
) -> SdkRefusal {
    let kept = !nothing_kept(&failure);
    let refusal = match &failure.cause {
        OperationCause::Unexpected(Reply::SdkRefused(refusal)) => {
            still_bound(refusal.clone(), sandbox, id)
        }
        OperationCause::Remote(refused) if refused.code != ControlCode::Unknown => SdkRefusal {
            code: "Failed".to_owned(),
            ..refusal::failure(failure)
        },
        _ if kept => {
            let mut refusal = refusal::failure(failure);
            let ends = remedy(directory, sandbox, store);
            let kept = format!("; Workspace {id} may stay bound: {ends}");
            refusal.message.push_str(&kept);
            with_next(refusal, "workspace", SdkValue::text(id))
        }
        _ => refusal::failure(failure),
    };
    layerfs_store::backend::postgresql::open::daemon_session_refused(sandbox, store, refusal)
}

/// What ends a Workspace whose mount gave no answer. An attach that was cut
/// off is never undone while its daemon runs, so its unmount stays refused;
/// no call ends a host's daemon that holds a Workspace.
pub(crate) fn remedy(directory: &std::path::Path, sandbox: &str, store: &str) -> String {
    let unmount = "unmount it with `layerfs workspace unmount`. If that is refused `Unknown` or \
                   `Busy` each time,";
    let closes = "which closes its other Workspaces too and discards their uncommitted changes";
    if !is_host(sandbox) {
        let sandbox = shell_word(sandbox);
        return format!(
            "{unmount} remove the Sandbox with `layerfs sandbox remove {sandbox} --force`, {closes}"
        );
    }
    let record = layerfs_sandbox::record::discovery::daemon_record(directory, store);
    // a pid is named only while it is that daemon: it may be another's now
    let process = (record.ok().flatten())
        .and_then(|record| recorded_process(&record).ok())
        .filter(|process| process.alive())
        .map_or_else(String::new, |process| format!(" (`kill {}`)", process.pid));
    format!("{unmount} end this host's daemon of Store {store}{process}, {closes}, then unmount it")
}

/// `refusal` with the Workspace it names and how to end it, when the daemon
/// says it could not undo the bind (`released: false`).
pub fn still_bound(refusal: SdkRefusal, sandbox: &str, id: &str) -> SdkRefusal {
    if refusal.detail.get("released") != Some(&SdkValue::Bool(false)) {
        return refusal;
    }
    let mut refusal = with_next(refusal, "workspace", SdkValue::text(id));
    let place = match is_host(sandbox) {
        true => "the host environment".to_owned(),
        false => format!("Sandbox {sandbox}"),
    };
    let fix = shell_word(&format!("{sandbox}:{id}"));
    let fix = format!("layerfs workspace unmount {fix}");
    refusal.message.push_str(&format!(
        "; Workspace {id} stays bound in {place} because release failed. Unmount it with `{fix}`."
    ));
    with_fix(refusal, fix)
}
