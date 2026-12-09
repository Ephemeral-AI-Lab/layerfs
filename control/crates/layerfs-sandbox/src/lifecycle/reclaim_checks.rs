//! What a placement checks before it reclaims a gone daemon
//! (`serve::reclaim_daemon`) or starts one where none is recorded
//! (`serve::unrecorded_daemon`): a recorded process not proven gone
//! refuses `Busy`, and a Workspace whose overlay the daemon left holding
//! changes refuses `InUse`, before any effect.
use crate::record::WorkspaceRecord;
use layerfs_home::reply::outcome::refused;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::path::Path;

/// What a reclaim of the daemon of Store `store` in Sandbox `sandbox`
/// (folder `directory`) needs before any effect. Its recorded process must
/// be proven gone (`discovery::may_run`; a reopen reads a process it cannot
/// look at as gone): else `Busy`, nothing reclaimed, whose message says
/// the process may run or could not be read, and how to look at it. No Workspace of that Store
/// may still have changes in the overlay the daemon left
/// (`discovery::kept_overlays`): some may be changes no Commit took, which
/// the reclaim would delete with the daemon's folder. Each refuses
/// `InUse`, named in the message, `detail.related` and the next field
/// `workspaces` (`<sandbox>:<name>`, or `<sandbox>:<id>` for one with no
/// name), nothing reclaimed. No call can commit those changes any more,
/// and only `layerfs workspace unmount <ws> --discard` (which drops them)
/// frees each, so the message names that command and there is no `fix`:
/// a fix never drops changes ([`unsaved`]). A Workspace whose overlay
/// holds none goes with the reclaim, without a word.
pub(crate) fn reclaimable(
    (sandbox, directory): (&str, &Path),
    store: &str,
) -> Result<(), SdkRefusal> {
    if let Some(value) = crate::record::discovery::daemon_record(directory, store)? {
        if crate::record::discovery::may_run(&value) {
            let pid = crate::record::reopen::recorded_process(&value)
                .map(|process| process.pid.to_string())
                .unwrap_or_default();
            return Err(refused(
                "Busy",
                format!(
                    "the daemon of Store {store} in Sandbox {sandbox} answers no call, but its \
                     process {pid} is not proven gone: it runs, or the process under that id \
                     could not be read (another user's, or a failed read); nothing was \
                     reclaimed: look at it (`ps -p {pid}`), stop it if it is a LayerFS daemon, \
                     then mount again"
                ),
            ));
        }
    }
    unsaved((sandbox, directory), store)
}

/// Refuses `InUse` while a Workspace record of Store `store` in Sandbox
/// `sandbox` (folder `directory`) keeps changes in the overlay a gone
/// daemon of that Store left, or names an overlay the records cannot
/// place (`discovery::kept_overlays`): a reclaim of that daemon, or the
/// start of a new one, would delete it. See [`reclaimable`] for the
/// refusal.
pub(crate) fn unsaved((sandbox, directory): (&str, &Path), store: &str) -> Result<(), SdkRefusal> {
    use layerfs_home::reply::outcome::{shell_word, with_next};
    let kept = crate::record::discovery::kept_overlays(directory, store)?;
    if kept.is_empty() {
        return Ok(());
    }
    let handle = |record: &WorkspaceRecord| {
        format!(
            "{sandbox}:{}",
            record.name().or(record.id()).unwrap_or_default()
        )
    };
    let shown: Vec<String> = kept.iter().map(handle).collect();
    let discards: Vec<String> = (shown.iter())
        .map(|name| format!("`layerfs workspace unmount {} --discard`", shell_word(name)))
        .collect();
    let mut refusal = refused(
        "InUse",
        format!(
            "the daemon of Store {store} in Sandbox {sandbox} is gone, and Workspaces of it \
             keep changes in its overlay ({}): some may be changes no Commit took, which no \
             call can take any more; {} drops them and frees the Store; nothing was reclaimed",
            shown.join(", "),
            discards.join(", ")
        ),
    );
    let related = (shown.iter())
        .map(|name| {
            SdkValue::map([
                ("kind", SdkValue::text("workspace")),
                ("name", SdkValue::text(name)),
            ])
        })
        .collect();
    refusal.detail = SdkValue::map([("related", SdkValue::List(related))]);
    let listed = shown.iter().map(SdkValue::text).collect();
    Err(with_next(refusal, "workspaces", SdkValue::List(listed)))
}
