//! Placement (records layout 4, D3): the daemon a mount from a Store uses
//! in the Sandbox it names, on the side that runs that Sandbox, inside the
//! one mount request (no separate operation, no window between them). A
//! Sandbox runs at most one daemon per Store (D9). What the recorded daemon
//! of the call's Store (`host.store`) is comes from one look at its
//! recorded endpoint (one-root §3.4a, `discovery::answer`):
//!
//! - gone (a definitive answer: nothing listens there, or another daemon
//!   answers; or no answer and its recorded process is proven gone): its
//!   Workspaces are closed (`serve::reclaim_daemon`: records removed,
//!   overlays discarded, whatever they hold) and another is started;
//! - busy (no answer in time, or the connection closed before a Hello
//!   answered): never gone. The mount is refused `Busy`, naming the daemon
//!   and its Workspaces ([`no_answer`]); `force` ends it with them;
//! - it answers: it is used, except in the host environment when it runs
//!   another build than the daemon this call starts (one-root §3.4: the
//!   executable `deploy.daemon` names, by [`DaemonBuild::is_of`]). Such a
//!   daemon serving Workspaces refuses the mount `Busy`, naming them, and
//!   `force` ends it with them; one serving none is ended.
//!
//! Then that Store's daemon is started once in the Sandbox's environment,
//! holding at most K Workspaces. Run under the Sandbox folder's guard,
//! which the mount holds.
use crate::lifecycle::registry::{self, SandboxState};
use crate::route::daemon::channel::pool::{Heard, ANSWER_WAIT};
use crate::route::machine::Host;
use layerfs_protocol::daemon::DaemonBuild;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::sync::Arc;

/// The daemon of the call's Store in the Sandbox it names, started there
/// holding at most `workspaces` Workspaces when none answers; with whether
/// this placement started it. `force` ends a daemon that gave no answer in
/// time, or a host daemon of another build that serves Workspaces, closing
/// them (`workspace mount --force`). A
/// Sandbox whose environment is gone is its `NoSuchSandbox`; a daemon that
/// does not start is its start's refusal.
pub fn place(
    host: &Host,
    workspaces: u32,
    force: bool,
) -> Result<(Arc<SandboxState>, bool), SdkRefusal> {
    let env = registry::environment(host)?;
    let directory = crate::record::discovery::sandbox_dir(host)?;
    let heard = crate::record::discovery::answer(&directory, &host.store, ANSWER_WAIT)?;
    match heard {
        // no daemon of that Store recorded
        None => {}
        // gone: its Workspaces are closed before another starts
        Some(Heard::Gone(_)) => crate::lifecycle::serve::reclaim_daemon(host, &host.store)?,
        // busy, never gone: only `force` ends it, closing its Workspaces
        Some(Heard::Busy(why)) => {
            if !force {
                return Err(no_answer(&directory, &host.store, &why));
            }
            crate::lifecycle::serve::reclaim_daemon(host, &host.store)?;
        }
        Some(heard) => match another_build(host, &heard) {
            None => match registry::daemon_live(host, &host.store) {
                Ok(state) => return Ok((state, false)),
                // it ended between the two looks
                Err(gone) if gone.detail.get_bool("containerGone") => {
                    crate::lifecycle::serve::reclaim_daemon(host, &host.store)?;
                }
                Err(refusal) => return Err(refusal),
            },
            Some(build) => {
                let serving = served(&directory, &host.store)?;
                if !serving.is_empty() && !force {
                    return Err(busy(&host.store, &serving, &build));
                }
                crate::lifecycle::serve::reclaim_daemon(host, &host.store)?;
            }
        },
    }
    let store = crate::lifecycle::serve::opened(host)?;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        crate::lifecycle::boot::start_daemon(host, env, store, workspaces)
            .map(|state| (state, true))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        drop((env, store, workspaces));
        Err(layerfs_home::reply::outcome::refused(
            "Unsupported",
            "a Sandbox runs on Linux (namespaces) or macOS (native)",
        ))
    }
}

/// The build in words of the host daemon that answered `heard`, when it is
/// not the daemon this call would start (`deploy.daemon`): one that named
/// none (an earlier build) or answered in a form this build cannot read is
/// another build. `None` for its own build, and for any daemon outside the
/// host environment (a Sandbox's daemon comes from its own worker's bundle).
fn another_build(host: &Host, heard: &Heard) -> Option<String> {
    if !crate::record::built_ins::is_host(host.sandbox().ok()?) {
        return None;
    }
    let ours = host.deploy().and_then(|deploy| deploy.daemon.as_deref());
    let build = match heard {
        Heard::Answered(Some(status)) => status.build.as_ref(),
        // full or still starting: its build is not known yet, and it is
        // not ended for that
        Heard::Answered(None) => return None,
        Heard::Unreadable | Heard::Gone(_) | Heard::Busy(_) => None,
    };
    match (build, ours) {
        (Some(build), Some(ours)) if build.is_of(std::path::Path::new(ours)) => None,
        (Some(build), _) => Some(words(build)),
        (None, _) => Some("an earlier build, which names none".to_owned()),
    }
}

/// `build` as a person reads it: its short commit (and `dirty`), or that it
/// names none.
fn words(build: &DaemonBuild) -> String {
    match DaemonBuild::commit_of(&build.stamp) {
        Some((commit, false)) => format!("build {}", &commit[..12]),
        Some((commit, true)) => format!("build {} (dirty)", &commit[..12]),
        None => "a build that names no commit".to_owned(),
    }
}

/// The Workspaces of Store `store` recorded in Sandbox folder `directory`,
/// as `<sandbox>:<name>` (or `<sandbox>:<id>` for a record with no name):
/// those its daemon serves.
pub(crate) fn served(directory: &std::path::Path, store: &str) -> Result<Vec<String>, SdkRefusal> {
    let sandbox = directory
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let mut names: Vec<String> = (crate::record::discovery::workspaces(directory)?.into_iter())
        .filter(|(_, record)| record.store() == Some(store))
        .map(|(_, record)| {
            let handle = record.name().or(record.id()).unwrap_or_default();
            format!("{sandbox}:{handle}")
        })
        .collect();
    names.sort();
    Ok(names)
}

/// `Busy`: this host's daemon of Store `store` runs `build`, another than
/// this call's, and serves `serving`. Ending it would close them, so only
/// `--force` (or unmounting them) does; there is no `fix`: a fix never
/// closes Workspaces. Next field `workspaces` names them.
fn busy(store: &str, serving: &[String], build: &str) -> SdkRefusal {
    let verb = if serving.len() == 1 { "is" } else { "are" };
    let refusal = layerfs_home::reply::outcome::refused(
        "Busy",
        format!(
            "{} {verb} served by {build} (this host's daemon of Store {store}), not this \
             build's: unmount them, or mount with --force to close them",
            serving.join(", ")
        ),
    );
    let listed = serving.iter().map(SdkValue::text).collect();
    layerfs_home::reply::outcome::with_next(refusal, "workspaces", SdkValue::List(listed))
}

/// `Busy`: Store `store`'s daemon recorded in Sandbox folder `directory`
/// gave no definitive answer (`why`: no answer in time, or its connection
/// closed before a Hello answered; one-root §3.4a). A slow or saturated
/// daemon looks like this, so it is busy, never gone, and its Workspaces
/// are kept. The message names the daemon and the Workspaces it serves
/// (also `detail.next.workspaces`) and says what to do: retry, or mount
/// with `--force`, which ends it and closes them. `detail.unanswered` marks
/// it, so a mount's caller adds the retry as its `fix`; `detail.daemon`
/// says a daemon runs.
pub fn no_answer(directory: &std::path::Path, store: &str, why: &str) -> SdkRefusal {
    let sandbox = (directory.file_name())
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let daemon = match crate::record::built_ins::is_host(sandbox) {
        true => format!("this host's daemon of Store {store}"),
        false => format!("Sandbox {sandbox}'s daemon of Store {store}"),
    };
    let serving = served(directory, store).unwrap_or_default();
    let held = match serving.as_slice() {
        [] => "it serves no Workspace".to_owned(),
        names => format!("it serves {}", names.join(", ")),
    };
    let refusal = layerfs_home::reply::outcome::refused(
        "Busy",
        format!(
            "{daemon} did not answer: {why}. It is busy, not gone, and {held}: retry, or mount \
             with --force to end it, closing them"
        ),
    );
    let listed = serving.iter().map(SdkValue::text).collect();
    let refusal =
        layerfs_home::reply::outcome::with_next(refusal, "workspaces", SdkValue::List(listed));
    let detail = layerfs_home::disk::with_field(refusal.detail, "unanswered", SdkValue::Bool(true));
    let detail = layerfs_home::disk::with_field(detail, "daemon", SdkValue::Bool(true));
    SdkRefusal { detail, ..refusal }
}
