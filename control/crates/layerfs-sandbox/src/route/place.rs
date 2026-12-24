//! Placement (records layout 4, D3): the daemon a mount from a Store uses
//! in the Sandbox it names, on the side that runs that Sandbox, inside the
//! one mount request (no separate operation, no window between them). A
//! Sandbox runs at most one daemon per Store (D9). What the recorded daemon
//! of the call's Store (`host.store`) is comes from one look at its
//! recorded endpoint (one-root §3.4a), on a connection this process holds to
//! it when there is one ([`look`]), else via `discovery::answer_within`:
//!
//! - gone (a definitive answer: nothing listens there, or another daemon
//!   answers; or no answer and its recorded process is proven gone): its
//!   Workspaces are closed (`serve::reclaim_daemon`: records removed,
//!   overlays discarded, whatever they hold) and another is started;
//! - busy (no answer in time, or the connection closed before a Hello
//!   answered): never gone. The mount is refused `Busy`, naming the daemon
//!   and its Workspaces ([`no_answer`]); `force` ends it with them;
//! - it answers: it is used, except a PostgreSQL Store's that was started
//!   with another address or login of the Store than this mount's
//!   ([`dials`]: a `store connect` changed them since,
//!   Ephemeral-AI-Lab/layerfs#1277). One serving none is ended; one serving
//!   Workspaces refuses the mount `Unavailable`, naming them, and `force`
//!   ends it with them; none is ended for that while this side cannot reach
//!   the server the mount names ([`reaches`], which bounds its wait). In the
//!   host environment also except when it runs
//!   another build than the daemon this call starts (one-root §3.4: the
//!   sha256 of the executable `deploy.daemon` names, [`runs`]). Such a
//!   daemon serving Workspaces refuses the mount `Busy`, naming them, and
//!   `force` ends it with them; one serving none is ended.
//!
//! Then that Store's daemon is started once in the Sandbox's environment,
//! holding at most K Workspaces. When an existing daemon answers directly
//! and dials this mount's Store, placement runs without `serve.lock`;
//! starting, reclaiming, checking a changed PostgreSQL address/login or
//! replacing a daemon takes the Sandbox folder's guard around that
//! placement work only.
use crate::internal::Control;
use crate::lifecycle::registry::{self, SandboxState};
use crate::route::daemon::channel::pool::{end_kept, Heard, ANSWER_WAIT};
use crate::route::machine::Host;
use layerfs_protocol::daemon::DaemonBuild;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::sync::Arc;

/// RAII wrapper for a kept control connection from [`look_within`]: any
/// early return or discarded probe ends its session bounded by `SESSION_END`.
struct Kept(Option<Box<Control>>);

impl Drop for Kept {
    fn drop(&mut self) {
        if let Some(control) = self.0.take() {
            if !control.is_failed() {
                end_kept(*control);
            }
        }
    }
}

enum DaemonProbe {
    Absent,
    Ready(Arc<SandboxState>),
    CheckDials(Arc<SandboxState>),
    ContainerGone,
    GoneOrForced,
    OtherBuild {
        build: String,
        held: Option<Arc<SandboxState>>,
        kept: Kept,
    },
}

fn probe_daemon(
    host: &Host,
    directory: &std::path::Path,
    force: bool,
) -> Result<DaemonProbe, SdkRefusal> {
    let (heard, held, kept) = look_within(directory, &host.store, true)?;
    let mut kept = Kept(kept.map(Box::new));
    match heard {
        None => Ok(DaemonProbe::Absent),
        Some(Heard::Gone(_)) => Ok(DaemonProbe::GoneOrForced),
        Some(Heard::Busy(why)) => {
            if !force {
                return Err(no_answer(directory, &host.store, &why));
            }
            Ok(DaemonProbe::GoneOrForced)
        }
        Some(heard) => match another_build(host, &heard) {
            None => match match held {
                Some(state) => Ok(state),
                None => {
                    registry::daemon_live_with_control(host, &host.store, kept.0.take().map(|c| *c))
                }
            } {
                Ok(state) => match dials(host, directory)? {
                    Dials::This => Ok(DaemonProbe::Ready(state)),
                    Dials::Setting | Dials::Other => Ok(DaemonProbe::CheckDials(state)),
                },
                Err(gone) if gone.detail.get_bool("containerGone") => {
                    Ok(DaemonProbe::ContainerGone)
                }
                Err(refusal) => Err(refusal),
            },
            Some(build) => Ok(DaemonProbe::OtherBuild { build, held, kept }),
        },
    }
}

/// The daemon of the call's Store in the Sandbox it names, started there
/// holding at most `workspaces` Workspaces when none answers; with whether
/// this placement started it. `force` ends a daemon that gave no answer in
/// time, one started with another address or login of its Store, or a host
/// daemon of another build that serves Workspaces, closing them
/// (`workspace mount --force`). A
/// Sandbox whose environment is gone is its `NoSuchSandbox`; a daemon that
/// does not start is its start's refusal.
pub fn place(
    host: &Host,
    workspaces: u32,
    force: bool,
) -> Result<(Arc<SandboxState>, bool), SdkRefusal> {
    place_for_mount(host, workspaces, force, None)
}

/// [`place`], called by `workspace.mount` with its own reserved
/// `.mounting` Workspace id so in-flight mount checks ignore the caller's
/// own uncommitted reservation while still protecting every other in-flight
/// mount on this Store.
pub fn place_for_mount(
    host: &Host,
    workspaces: u32,
    force: bool,
    mounting_id: Option<&str>,
) -> Result<(Arc<SandboxState>, bool), SdkRefusal> {
    let env = registry::environment(host)?;
    let directory = crate::record::discovery::sandbox_dir(host)?;
    // An unreadable daemon record reads as gone (names nothing to dial)
    // and is reclaimed and replaced under `serve.lock` rather than refused.
    let prior_recorded = crate::record::discovery::daemon_record(&directory, &host.store)
        .ok()
        .flatten();
    let prior_probe = if prior_recorded.is_some() {
        match probe_daemon(host, &directory, force)? {
            DaemonProbe::Ready(state) => return Ok((state, false)),
            other => Some(other),
        }
    } else {
        None
    };
    let _guard = folder_turn(host, &directory)?;
    let current_recorded = crate::record::discovery::daemon_record(&directory, &host.store)
        .ok()
        .flatten();
    let outcome = match prior_probe {
        // Reuse the unlocked probe when no concurrent placement updated the daemon record.
        Some(probe) if current_recorded.is_some() && current_recorded == prior_recorded => probe,
        _ => probe_daemon(host, &directory, force)?,
    };
    match outcome {
        DaemonProbe::Ready(state) => return Ok((state, false)),
        DaemonProbe::CheckDials(state) => {
            if dials_this_for(host, &directory, &state.controls, force, mounting_id)? {
                return Ok((state, false));
            }
            drop(state);
            // nothing is ended for a server this side cannot reach
            reaches(host)?;
            crate::lifecycle::serve::reclaim_daemon(host, &host.store)?;
        }
        DaemonProbe::Absent => {}
        DaemonProbe::GoneOrForced => {
            crate::lifecycle::serve::reclaim_daemon(host, &host.store)?;
        }
        // it answered, and then the second look found it gone: only
        // its records, looked at again, say whether it is
        DaemonProbe::ContainerGone => {
            match crate::record::discovery::answer(&directory, &host.store, ANSWER_WAIT)? {
                None => {}
                Some(Heard::Gone(_)) => {
                    crate::lifecycle::serve::reclaim_daemon(host, &host.store)?;
                }
                Some(_) => {
                    let why = "it answered one look and not the next";
                    return Err(no_answer(&directory, &host.store, why));
                }
            }
        }
        DaemonProbe::OtherBuild {
            build,
            held,
            mut kept,
        } => {
            if !force {
                let active = active_for(&directory, &host.store, mounting_id)?;
                if !active.is_empty() {
                    return Err(busy(&host.store, &active, &build));
                }
                let idle = match (held, kept.0.as_deref_mut()) {
                    (Some(state), _) => holds_none(&state.controls),
                    (None, Some(control)) => control_holds_none(control),
                    (None, None) => false,
                };
                if !idle {
                    return Err(busy(&host.store, &[], &build));
                }
            }
            drop(kept);
            crate::lifecycle::serve::reclaim_daemon(host, &host.store)?;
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

/// A mount's turn on its Sandbox's folder: one that waits longer than a
/// start takes (500 ms) and finds no readable daemon record asks the server
/// itself before waiting on, so concurrent mounts behind a silent server
/// fail together with the cause (#1474).
pub fn folder_turn(
    host: &Host,
    directory: &std::path::Path,
) -> Result<layerfs_store::data::project::record::discovery::Guard, SdkRefusal> {
    use layerfs_store::data::project::record::discovery::{guard, guard_soon};
    const START: std::time::Duration = std::time::Duration::from_millis(500);
    if let Some(held) = guard_soon(directory, START)? {
        return Ok(held);
    }
    if !crate::record::discovery::daemon_recorded(directory, &host.store) {
        crate::route::machine::send::reaches(host)?;
    }
    guard(directory)
}

type Looked = (Option<Heard>, Option<Arc<SandboxState>>, Option<Control>);

/// The one look at the recorded daemon of Store `store` in Sandbox folder
/// `directory` (`discovery::answer`), asked on a connection this process
/// holds to it when there is one; with this process's state of it, when that
/// connection answered. A record this build cannot read is gone, as
/// `discovery::answer` reads it: it names nothing to dial.
#[allow(clippy::type_complexity)]
pub fn look(
    directory: &std::path::Path,
    store: &str,
) -> Result<(Option<Heard>, Option<Arc<SandboxState>>), SdkRefusal> {
    let (heard, held, _) = look_within(directory, store, false)?;
    Ok((heard, held))
}

fn look_within(directory: &std::path::Path, store: &str, keep: bool) -> Result<Looked, SdkRefusal> {
    use crate::record::discovery;
    match registry::held(directory, store)? {
        Some(state) => {
            let heard = state.controls.answers(ANSWER_WAIT);
            match discovery::daemon_record(directory, store) {
                Ok(Some(value)) => {
                    let heard = discovery::busy_or_gone(&value, heard);
                    let state = matches!(heard, Heard::Answered(_)).then_some(state);
                    Ok((Some(heard), state, None))
                }
                Ok(None) => Ok((None, None, None)),
                Err(_) => Ok((
                    Some(Heard::Gone(discovery::UNREADABLE_RECORD.to_owned())),
                    None,
                    None,
                )),
            }
        }
        None => Ok(
            discovery::answer_within(directory, store, ANSWER_WAIT, keep)?
                .map_or((None, None, None), |(heard, kept)| {
                    (Some(heard), None, kept)
                }),
        ),
    }
}

/// The refusal of a daemon of the call's Store that did not start: `Failed`
/// says only where it stopped, so its PostgreSQL server is asked once, here,
/// and what it says is the mount's answer when that explains it: a login it
/// refuses, or another Store's schema. One that made no connection said so
/// itself (`Unavailable`). Its log stays in the detail.
fn not_served(host: &Host, refusal: SdkRefusal) -> SdkRefusal {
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
/// for one that dials what this mount carries: the daemon that would start
/// could serve nothing where the server is not reached, so the refusal is
/// the mount's answer and nothing is ended. `daemon: true`: one still runs.
fn reaches(host: &Host) -> Result<(), SdkRefusal> {
    crate::route::machine::send::reaches(host).map_err(|refusal| SdkRefusal {
        message: format!(
            "{}; nothing was ended: the daemon of Store {} that runs there was started with \
             another address, login or setting, and is left with what it holds",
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
/// ([`other_login`]). The caller holds the folder's guard across placement
/// checks/reclaim and checks active `.mounting` placeholders alongside
/// recorded Workspaces.
#[doc(hidden)]
pub fn dials_this(
    host: &Host,
    directory: &std::path::Path,
    controls: &crate::route::daemon::channel::pool::Controls,
    force: bool,
) -> Result<bool, SdkRefusal> {
    dials_this_for(host, directory, controls, force, None)
}

fn dials_this_for(
    host: &Host,
    directory: &std::path::Path,
    controls: &crate::route::daemon::channel::pool::Controls,
    force: bool,
    mounting_id: Option<&str>,
) -> Result<bool, SdkRefusal> {
    let dials = dials(host, directory)?;
    if dials == Dials::This {
        return Ok(true);
    }
    let active = active_for(directory, &host.store, mounting_id)?;
    let forced = force && dials == Dials::Other;
    if forced || (active.is_empty() && holds_none(controls)) {
        return Ok(false);
    }
    match dials {
        Dials::Setting => Ok(true),
        _ => Err(other_login(directory, &host.store, &active)),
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
    let Ok(mut control) = controls.lend() else {
        return false;
    };
    control_holds_none(&mut control)
}

/// Bounded [`HELD`] check on a single authenticated [`Control`] connection.
fn control_holds_none(control: &mut Control) -> bool {
    use crate::route::daemon::channel::fence::Fence;
    use crate::route::daemon::channel::operator::{call, HELD};
    let deadline = std::time::Instant::now() + ANSWER_WAIT;
    let Some(_fence) = control
        .close_handle()
        .ok()
        .and_then(|handle| Fence::channel(handle, deadline).ok())
    else {
        return false;
    };
    call(control, HELD, SdkValue::Null).is_ok_and(|held| held.get_int("total") == Some(0))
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
    use layerfs_home::reply::outcome::{refused, shell_word, with_fix, with_next};
    let sandbox = (directory.file_name())
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let daemon = match crate::record::built_ins::is_host(sandbox) {
        true => format!("this host's daemon of Store {store}"),
        false => format!("Sandbox {sandbox}'s daemon of Store {store}"),
    };
    let held = match serving {
        [] => "a Workspace that is not recorded, or did not say what it holds".to_owned(),
        names => names.join(", "),
    };
    let refusal = refused(
        "Unavailable",
        format!(
            "{daemon} was started with another address or login of the Store than this mount's \
             (`store connect` changed them), and it holds {held}: unmount what it holds and \
             mount again, which starts a new daemon, or mount in another Sandbox. Where the \
             earlier address or login no longer works, that unmount fails too: `--force` on this \
             mount then ends the daemon with what it holds, and changes not committed are lost"
        ),
    );
    let listed = serving.iter().map(SdkValue::text).collect();
    let refusal = with_next(refusal, "workspaces", SdkValue::List(listed));
    let fix = format!("layerfs workspace list --sandbox {}", shell_word(sandbox));
    let refusal = with_fix(refusal, fix);
    let detail = layerfs_home::disk::with_field(refusal.detail, "daemon", SdkValue::Bool(true));
    let detail = layerfs_home::disk::with_field(detail, OTHER_LOGIN, SdkValue::Bool(true));
    SdkRefusal { detail, ..refusal }
}

/// The detail of a mount refused because the daemon that runs dials another
/// address or login of its Store than the mount's.
pub const OTHER_LOGIN: &str = "other_login";

/// The detail of a mount refused after [`place`] answered it a daemon: that
/// one dials what the mount carried. `daemon: true` alone says only that one
/// runs, whatever it dials.
pub const PLACED: &str = "placed";

/// The build in words of the host daemon that answered `heard`, when it is
/// not the daemon this call would start (`deploy.daemon`, [`runs`]): one
/// that answered in a form this build cannot read (an earlier build's
/// Hello) is another build. `None` for its own build, and for any daemon
/// outside the host environment (a Sandbox's daemon comes from its own
/// worker's bundle).
fn another_build(host: &Host, heard: &Heard) -> Option<String> {
    if !crate::record::built_ins::is_host(host.sandbox().ok()?) {
        return None;
    }
    let ours = host.deploy().and_then(|deploy| deploy.daemon.as_deref());
    let build = match heard {
        Heard::Answered(Some(status)) => &status.build,
        // full or still starting: its build is not known yet, and it is
        // not ended for that
        Heard::Answered(None) => return None,
        Heard::Unreadable | Heard::Gone(_) | Heard::Busy(_) => {
            return Some("a build whose answer this build cannot read".to_owned())
        }
    };
    match ours {
        Some(ours) if runs(build, std::path::Path::new(ours)) => None,
        _ => Some(words(build)),
    }
}

/// Whether a daemon that answered as `build` runs the executable at
/// `executable` (one-root §3.4): the same sha256 of its bytes, so a
/// byte-identical copy of a build folder anywhere is the same build and a
/// file with one byte changed is another. No path or file identity decides
/// it. The executable's sha256 is read once per process for each state of
/// the file ([`sha256_of`]).
pub fn runs(build: &DaemonBuild, executable: &std::path::Path) -> bool {
    sha256_of(executable).is_some_and(|ours| ours == build.sha256)
}

/// The sha256 of the file at `path`, read once per process for each state
/// of it (path, device, inode, size, modification time: only a cache key,
/// never an identity); `None` when it cannot be read.
fn sha256_of(path: &std::path::Path) -> Option<[u8; 32]> {
    use sha2::Digest;
    use std::io::Read;
    use std::os::unix::fs::MetadataExt;
    type Key = (std::path::PathBuf, [i128; 5]);
    static READ: std::sync::Mutex<Vec<(Key, [u8; 32])>> = std::sync::Mutex::new(Vec::new());
    let found = std::fs::metadata(path).ok()?;
    let state = [found.dev(), found.ino(), found.size()].map(i128::from);
    let key = (
        path.to_owned(),
        [
            state[0],
            state[1],
            state[2],
            found.mtime().into(),
            found.mtime_nsec().into(),
        ],
    );
    {
        let read = READ
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((_, sha256)) = read.iter().find(|(known, _)| *known == key) {
            return Some(*sha256);
        }
    }
    // Stream in 256 KiB chunks outside the cache lock so concurrent mounts never serialize
    // on disk I/O or allocate a full binary-sized buffer.
    let mut file = std::fs::File::open(path).ok()?;
    let mut hasher = sha2::Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(read) => hasher.update(&buf[..read]),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
    let sha256: [u8; 32] = hasher.finalize().into();
    let mut read = READ
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    read.retain(|((known, _), _)| known != path);
    read.push((key, sha256));
    Some(sha256)
}

/// `build` as a person reads it: its short commit (and `dirty`), or that it
/// names none, and the start of its daemon's sha256.
fn words(build: &DaemonBuild) -> String {
    let sha256 = &build.sha256_hex()[..12];
    match DaemonBuild::commit_of(&build.stamp) {
        Some((commit, false)) => format!("build {}, daemon sha256 {sha256}", &commit[..12]),
        Some((commit, true)) => format!("build {} (dirty), daemon sha256 {sha256}", &commit[..12]),
        None => format!("a build that names no commit, daemon sha256 {sha256}"),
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

/// Recorded Workspaces and active in-flight mount placeholders of Store `store`
/// in Sandbox folder `directory` (excluding `ignore_id`), sorted and deduplicated.
fn active_for(
    directory: &std::path::Path,
    store: &str,
    ignore_id: Option<&str>,
) -> Result<Vec<String>, SdkRefusal> {
    let mut names = served(directory, store)?;
    let sandbox = directory
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    for record in crate::record::mount_guard::reap_and_list(directory)? {
        if record.store == store && Some(record.id.as_str()) != ignore_id {
            let handle = record.name.as_deref().unwrap_or(record.id.as_str());
            names.push(format!("{sandbox}:{handle}"));
        }
    }
    names.sort();
    names.dedup();
    Ok(names)
}

/// `Busy`: this host's daemon of Store `store` runs `build`, another than
/// this call's, and serves `serving` (or holds an unrecorded Workspace when
/// empty). Ending it would close them, so only `--force` (or unmounting
/// them) does; there is no `fix`: a fix never closes Workspaces. Next field
/// `workspaces` names them.
fn busy(store: &str, serving: &[String], build: &str) -> SdkRefusal {
    let subject = match serving {
        [] => "a Workspace that is not recorded, or did not say what it holds".to_owned(),
        names => names.join(", "),
    };
    let verb = if serving.len() <= 1 { "is" } else { "are" };
    let refusal = layerfs_home::reply::outcome::refused(
        "Busy",
        format!(
            "{subject} {verb} served by {build} (this host's daemon of Store {store}), not this \
             build's: unmount them, or mount with --force to close them"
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
