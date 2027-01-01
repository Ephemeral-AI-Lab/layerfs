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
//! A live daemon is used except a PostgreSQL Store's that was started with
//! another address or login of the Store than this mount's ([`dials`]: a
//! `store connect` changed them since, Ephemeral-AI-Lab/layerfs#1277). One
//! serving none is ended; one serving Workspaces refuses the mount
//! `Unavailable`, naming them, and `force` ends it with them; none is ended
//! for that while this side cannot reach the server the mount names
//! ([`reaches`], which bounds its wait). One of an older build, which does
//! not serve this build's Mount request, is treated the same way.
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
/// connect, or one started with another address or login of its Store, closing
/// its Workspaces (`workspace mount --force`). A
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
            // as one with another login: ended when it says it serves none,
            // or by `force`, and never for a server this side cannot reach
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
                Ok(state) => {
                    if dials_this(host, &directory, &state.controls, force)? {
                        return Ok((state, false));
                    }
                    drop(state);
                    // nothing is ended for a server this side cannot reach
                    reaches(host)?;
                    crate::lifecycle::serve::reclaim_daemon(host, &host.store)?;
                }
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

/// What the daemon that answers dials, beside what this mount carries.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Dials {
    /// This mount's address, login and setting; or a Store file; or what it
    /// was started with cannot be read, so nothing says otherwise.
    This,
    /// Its address and login with another `synchronous_commit`.
    Setting,
    /// Another address, user or password.
    Other,
}

/// Whether the running daemon of the call's Store in Sandbox folder
/// `directory`, reached by `controls`, serves this mount: it dials what the
/// mount carries, or differs only in its `synchronous_commit` and holds
/// Workspaces, `force` or not. `false` is one to end first: it dials
/// something else and holds none, or another address or login and `force`.
/// Dialling another address or login and holding some, it refuses the mount
/// ([`other_login`]). The caller holds the
/// folder's guard, as every mount does, so none is gained meanwhile.
#[doc(hidden)]
pub fn dials_this(
    host: &Host,
    directory: &std::path::Path,
    controls: &crate::route::daemon::channel::pool::Controls,
    force: bool,
) -> Result<bool, SdkRefusal> {
    let dials = dials(host, directory)?;
    if dials == Dials::This {
        return Ok(true);
    }
    let serving = served(directory, &host.store)?;
    let forced = force && dials == Dials::Other;
    if forced || (serving.is_empty() && holds_none(controls)) {
        return Ok(false);
    }
    match dials {
        Dials::Setting => Ok(true),
        _ => Err(other_login(directory, &host.store, &serving)),
    }
}

/// What the running daemon of the call's Store in Sandbox folder `directory`
/// dials: its own private setup file, which holds the URL it was started
/// with, compared with the mount's. Only whether they are the same leaves
/// this function: neither URL is shown, recorded or logged, and each copy of
/// one made here is overwritten.
fn dials(host: &Host, directory: &std::path::Path) -> Result<Dials, SdkRefusal> {
    use layerfs_home::secret::wipe;
    use layerfs_protocol::DaemonStore::Postgres;
    let mut args = host.open_args();
    let opened = layerfs_store::backend::postgresql::open::sandbox_store(&args);
    if let Some(url) = args.postgresql.as_mut().and_then(|p| p.url.take()) {
        wipe::text(url);
    }
    let Some(Postgres {
        url,
        synchronous_commit,
        ..
    }) = opened?
    else {
        return Ok(Dials::This);
    };
    let started = crate::record::discovery::daemon_record(directory, &host.store)
        .ok()
        .flatten()
        .and_then(|daemon| daemon.directory().map(std::path::PathBuf::from))
        .and_then(|folder| std::fs::read(crate::spawn::LocalPaths::at(folder).config).ok())
        .and_then(|bytes| {
            let setup = layerfs_protocol::provision::daemon_setup::DaemonSetup::decode(&bytes);
            wipe::bytes(bytes);
            setup.ok()
        });
    let dials = match started.map(|setup| setup.store) {
        Some(Postgres {
            url: theirs,
            synchronous_commit: setting,
            ..
        }) => {
            let same = (theirs == url, setting == synchronous_commit);
            wipe::text(theirs);
            match same {
                (false, _) => Dials::Other,
                (true, false) => Dials::Setting,
                (true, true) => Dials::This,
            }
        }
        _ => Dials::This,
    };
    wipe::text(url);
    Ok(dials)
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

/// `Unavailable`: Store `store`'s daemon recorded in Sandbox folder
/// `directory` was started with another address or login of the Store than
/// this mount's, and serves `serving` (none recorded: it holds one it did not
/// finish mounting, or did not say). Ending it would close them, so only
/// `--force` (or unmounting them) does. The `fix` lists them, as a full
/// daemon's does: one that unmounts them would end another caller's work.
/// `detail.other_login` says which refusal it is. Neither address nor login
/// is named.
fn other_login(directory: &std::path::Path, store: &str, serving: &[String]) -> SdkRefusal {
    let held = match serving {
        [] => "a Workspace that is not recorded, or did not say what it holds".to_owned(),
        names => names.join(", "),
    };
    let why = format!(
        "was started with another address or login of the Store than this mount's \
         (`store connect` changed them), and it holds {held}. Mount in another Sandbox or \
         commit changes before unmounting these Workspaces and mounting again. If the old \
         login no longer works, restore access first. Unmount loses uncommitted changes, \
         as does replacing the daemon with `workspace mount --force`."
    );
    let listed = serving.iter().map(SdkValue::text).collect();
    let refusal = kept(directory, store, (OTHER_LOGIN, &why));
    layerfs_home::reply::outcome::with_next(refusal, "workspaces", SdkValue::List(listed))
}

/// `Unavailable`: the daemon another build started, which does not serve this
/// build's Mount request, so none is sent, and which holds a Workspace or did
/// not say. Commit and unmount also need a compatible control protocol.
fn older_daemon(directory: &std::path::Path, store: &str) -> SdkRefusal {
    let why = "was started by an older LayerFS version and cannot serve this mount. Use the \
               build that started the daemon to commit and unmount its Workspaces first. A \
               different control protocol stops even commit and unmount at Hello. Replacing it \
               with `workspace mount --force` closes its Workspaces and loses their uncommitted \
               changes. A SQLite Store of an older format still refuses the mount after that, \
               until `layerfs store upgrade`.";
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

/// The detail of a mount refused because the daemon that runs dials another
/// address or login of its Store than the mount's.
pub const OTHER_LOGIN: &str = "other_login";

/// The detail of a mount refused after [`place`] answered it a daemon: that
/// one dials what the mount carried. `daemon: true` alone says only that one
/// runs, whatever it dials.
pub const PLACED: &str = "placed";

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
