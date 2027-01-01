//! Placement (records layout 4, D3): the daemon a mount from a Store uses
//! in the Sandbox it names, on the side that runs that Sandbox, inside the
//! one mount request (no separate operation, no window between them). A
//! Sandbox runs at most one daemon per Store (D9). Exact-process evidence
//! decides whether the recorded daemon of the call's Store (`host.store`) is
//! gone ([`look`]): only then are its Workspaces closed
//! (`serve::reclaim_daemon`: records removed, overlays discarded, whatever
//! they hold) and another started. A live process that refuses an operation's
//! control connection returns that ordinary refusal and is never reclaimed;
//! `force` explicitly ends it with its Workspaces.
//!
//! A live daemon is used as it is: a PostgreSQL Store's address and login
//! change only while nothing uses the Store (`store connect`, owner
//! 2026-12-28, layerfs-project#542), so the daemon that runs dials what the
//! mount carries. A mount never compares, replaces or refuses a daemon for
//! its login, and asks the server nothing for it. One of an older build,
//! which does not serve this build's Mount request, is ended when it serves
//! none; one serving Workspaces refuses the mount `Unavailable`, naming them,
//! and `force` ends it with them; none is ended for that while this side
//! cannot reach the server the mount names ([`reaches`], which bounds its
//! wait).
//!
//! Then that Store's daemon is started once in the Sandbox's environment,
//! holding at most K Workspaces. Run under the Sandbox folder's guard,
//! which the mount holds.
use crate::lifecycle::registry::{self, SandboxState};
use crate::route::machine::Host;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::sync::Arc;

/// The daemon of the call's Store in the Sandbox it names, started there
/// holding at most `workspaces` Workspaces when none is recorded; with whether
/// this placement started it. `force` ends a live daemon whose operation cannot
/// connect, or one of an older build, closing its Workspaces
/// (`workspace mount --force`). A
/// Sandbox whose environment is gone is its `NoSuchSandbox`; a daemon that
/// does not start is its start's refusal.
pub fn place(
    host: &Host,
    workspaces: u32,
    force: bool,
) -> Result<(Arc<SandboxState>, bool), SdkRefusal> {
    let env = registry::environment(host)?;
    let directory = crate::record::discovery::sandbox_dir(host)?;
    let (process, held) = look(&directory, &host.store)?;
    match process {
        None => {}
        Some(ProcessState::Older) => {
            // ended when it says it serves none, or by `force`, and never
            // for a server this side cannot reach
            if !force {
                let state = held.map_or_else(|| registry::daemon_live(host, &host.store), Ok);
                if !served(&directory, &host.store)?.is_empty()
                    || !state.is_ok_and(|state| holds_none(&state.controls))
                {
                    return Err(older_daemon(&directory, &host.store));
                }
            }
            reaches(host)?;
            crate::lifecycle::serve::reclaim_daemon(host, &host.store)?;
        }
        Some(ProcessState::Gone) => {
            crate::lifecycle::serve::reclaim_daemon(host, &host.store)?;
        }
        Some(ProcessState::Live) => {
            match held.map_or_else(|| registry::daemon_live(host, &host.store), Ok) {
                Ok(state) => return Ok((state, false)),
                // An operation failure never proves death. Only the caller's
                // explicit force authorizes closing this live process.
                Err(refusal) if !force => return Err(refusal),
                Err(_) => crate::lifecycle::serve::reclaim_daemon(host, &host.store)?,
            }
        }
    }
    let store = crate::lifecycle::serve::opened(host)?;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        crate::lifecycle::boot::start_daemon(host, env, store, workspaces)
            .map(|state| (state, true))
            .map_err(|refusal| not_served(host, refusal))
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

/// What exact-process evidence says about a recorded daemon.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProcessState {
    /// Its exact process is not proven gone (including unreadable evidence).
    Live,
    /// [`Self::Live`], and it does not serve this build's Mount request.
    Older,
    /// Its exact process is proven gone or replaced.
    Gone,
}

/// Looks up the exact-process state of the daemon recorded for Store `store`,
/// with this process's cached state when its recorded incarnation still
/// matches. This look never dials. An unreadable record is an error, never
/// evidence that the process is gone.
#[allow(clippy::type_complexity)]
pub fn look(
    directory: &std::path::Path,
    store: &str,
) -> Result<(Option<ProcessState>, Option<Arc<SandboxState>>), SdkRefusal> {
    let Some(value) = crate::record::discovery::daemon_record(directory, store)? else {
        return Ok((None, None));
    };
    if crate::record::discovery::process_gone(&value) {
        return Ok((Some(ProcessState::Gone), None));
    }
    let process = match value.mounts_here() {
        true => ProcessState::Live,
        false => ProcessState::Older,
    };
    Ok((Some(process), registry::held(directory, store)?))
}

/// The refusal of a daemon of the call's Store that did not start: `Failed`
/// says only where it stopped, so its PostgreSQL server is asked once, here,
/// and what it says is the mount's answer when that explains it: a login it
/// refuses, or another Store's schema. One that made no connection said so
/// itself (`Unavailable`). Its log stays in the detail.
fn not_served(host: &Host, refusal: SdkRefusal) -> SdkRefusal {
    use layerfs_home::reply::outcome::{refused, with_fix};
    use layerfs_store::admin::status::state::{outdated_fix, outdated_status, OLD_STORE};
    if let Some(version) = outdated_status(&refusal) {
        let old = SdkRefusal {
            detail: refusal.detail,
            ..refused(OLD_STORE, &version)
        };
        return match outdated_fix(&host.store, host.postgresql.is_some(), &version) {
            Some(fix) => with_fix(old, fix),
            None => old,
        };
    }
    if refusal.code != "Failed" {
        return refusal;
    }
    match crate::route::machine::send::reaches(host) {
        Err(why) if why.code == "Unavailable" => SdkRefusal {
            detail: refusal.detail,
            ..why
        },
        _ => refusal,
    }
}

/// The reach check before the running daemon of the call's Store is ended
/// for one that serves this mount: the daemon that would start
/// could serve nothing where the server is not reached, so the refusal is
/// the mount's answer and nothing is ended. `daemon: true`: one still runs.
fn reaches(host: &Host) -> Result<(), SdkRefusal> {
    crate::route::machine::send::reaches(host).map_err(|refusal| SdkRefusal {
        message: format!(
            "{}; nothing was ended: the daemon of Store {} that runs there cannot serve this \
             mount, and is left with what it holds",
            refusal.message, host.store
        ),
        detail: layerfs_home::disk::with_field(refusal.detail, "daemon", SdkValue::Bool(true)),
        ..refusal
    })
}

/// Whether the daemon itself answers that it holds no Workspace: one bound
/// but never recorded (a mount whose attach failed and could not be
/// released) is held too. Its registry alone is asked, never its Store,
/// which it may not reach; no answer is no such word.
fn holds_none(controls: &crate::route::daemon::channel::pool::Controls) -> bool {
    use crate::route::daemon::channel::operator::{call, HELD};
    let Ok(mut control) = controls.lend() else {
        return false;
    };
    call(&mut control, HELD, SdkValue::Null).is_ok_and(|held| held.get_int("total") == Some(0))
}

/// `Unavailable`: the daemon another build started, which does not serve this
/// build's Mount request, so none is sent, and which holds a Workspace or did
/// not say. Its Workspaces still commit and unmount there.
fn older_daemon(directory: &std::path::Path, store: &str) -> SdkRefusal {
    let why = "was started by an older LayerFS version and cannot serve this mount. Commit and \
               unmount its Workspaces first, or replace it with `workspace mount --force`, which \
               closes them and loses their uncommitted changes. A SQLite Store of an older format \
               still refuses the mount after that, until `layerfs store upgrade`.";
    kept(directory, store, ("older_daemon", why))
}

/// `Unavailable`: Store `store`'s daemon recorded in Sandbox folder
/// `directory` runs and is not ended, as `why` says (`case` in the detail).
/// The `fix` lists what it serves.
fn kept(directory: &std::path::Path, store: &str, (case, why): (&str, &str)) -> SdkRefusal {
    use layerfs_home::reply::outcome::{refused, shell_word, with_fix};
    let sandbox = (directory.file_name())
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let daemon = match crate::record::built_ins::is_host(sandbox) {
        true => format!("this host's daemon of Store {store}"),
        false => format!("Sandbox {sandbox}'s daemon of Store {store}"),
    };
    let refusal = refused("Unavailable", format!("{daemon} {why}"));
    let fix = format!("layerfs workspace list --sandbox {}", shell_word(sandbox));
    let refusal = with_fix(refusal, fix);
    let detail = layerfs_home::disk::with_field(refusal.detail, "daemon", SdkValue::Bool(true));
    let detail = layerfs_home::disk::with_field(detail, case, SdkValue::Bool(true));
    SdkRefusal { detail, ..refusal }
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
