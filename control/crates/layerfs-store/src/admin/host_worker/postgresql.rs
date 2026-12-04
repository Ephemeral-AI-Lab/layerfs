//! The CLI's PostgreSQL file reads, and the worker's side of its
//! PostgreSQL file writes ([`serve_write`]), through the host worker
//! (#819 P-B).
//!
//! The CLI chooses this route after its argument and scope checks, before
//! taking a lease, for `file.read`, `file.stat` and `file.list` on a
//! PostgreSQL Store whose record holds a login revision, while the host
//! machine is not stopped and the request fits the host envelope; any
//! other call stays on the direct route (P-A), chosen before dialing. The
//! CLI resolves the Store's saved password and sends it, with the record's
//! non-secret login revision, only in the authenticated request. The worker
//! reads no secret itself, from its environment or the home, and writes
//! none: it puts the password into the record's own address for the
//! Store's sessions and drops it when the Store's last session closes
//! ([`crate::backend::postgresql::pool`]).
//!
//! Under the Store's lock the worker re-reads the record: a Store that is
//! gone, blocked by an operation, or at another login revision is refused
//! there with nothing run. It takes this call's lease there, as the direct
//! route does, and holds it for the call alone: no lease is held between
//! calls, so `store disconnect`, compaction and upgrade see a warm worker
//! as idle. The call then runs once on a held session
//! ([`crate::backend::postgresql::pool`]). Only [`READS`] are served by [`serve`],
//! never a method the SQLite host route may add.
//!
//! A write (`store.write` with the same `login_revision` and `password`,
//! routed by [`crate::host_write`]) is admitted the same way and runs once
//! on a held write session: a writable Store service, never a read
//! session.
use crate::admin::host_worker::read::Method;
use crate::admin::open::args::OpenArgs;
use crate::admin::open::lease;
use crate::admin::record::store::{self, StoreRecord, StoreRef};
use crate::admin::route::resolve::{self, Target};
use layerfs_home::names::{ProjectName, StoreName};
use layerfs_home::reply::outcome::{refused, Outcome};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::path::Path;

/// The host worker's PostgreSQL read operation.
pub const OP: &str = "store.postgresql_read";
/// The host worker's management operation that retires one login revision
/// of a Store's held PostgreSQL sessions.
pub const RETIRE: &str = "store.postgresql_retire";

/// The read-only methods this route serves on a PostgreSQL read-only session
/// (#819 P-B, expanded in #274 WS1): its own allowlist, so a write method
/// never reaches a PostgreSQL read-only session.
#[derive(Clone, Copy)]
enum PgReadMethod {
    File(Method),
    FileGlob,
    FileGrep,
    FileHistory,
    FileBlame,
    CommitGet,
    CommitList,
    CommitDiff,
    BranchList,
    ProjectStats,
    StoreStats,
}

impl PgReadMethod {
    fn of(name: &str) -> Option<Self> {
        match name {
            "file.read" | "file.stat" | "file.list" => Method::of(name).map(Self::File),
            "file.glob" => Some(Self::FileGlob),
            "file.grep" => Some(Self::FileGrep),
            "file.history" => Some(Self::FileHistory),
            "file.blame" => Some(Self::FileBlame),
            "commit.get" => Some(Self::CommitGet),
            "commit.list" => Some(Self::CommitList),
            "commit.diff" => Some(Self::CommitDiff),
            "branch.list" => Some(Self::BranchList),
            "project.stats" => Some(Self::ProjectStats),
            "store.stats" => Some(Self::StoreStats),
            _ => None,
        }
    }

    fn store_wide(self) -> bool {
        matches!(self, Self::StoreStats)
    }

    fn accepts(self, args: &SdkValue) -> bool {
        if let Self::File(inner) = self {
            return inner.accepts(args);
        }
        let SdkValue::Map(fields) = args else {
            return false;
        };
        let valid_limit = |v: Option<i64>| {
            v.is_none_or(|n| (1..=layerfs_home::reply::cursor::MAX_LIMIT).contains(&n))
        };
        match self {
            Self::File(_) => unreachable!(),
            Self::FileGlob => {
                fields.iter().all(|(name, value)| match name.as_str() {
                    "branch" | "path" | "commit" | "pattern" | "exclude" | "include" => {
                        matches!(value, SdkValue::Text(_))
                    }
                    "ignoreCase" => matches!(value, SdkValue::Bool(_)),
                    "pageSize" | "pagePos" | "page" => matches!(value, SdkValue::Int(_)),
                    _ => false,
                }) && args.get_text("branch").is_some()
                    && args.get_text("pattern").is_some()
                    && valid_limit(args.get_int("pageSize"))
                    && args.get_int("pagePos").is_none_or(|pos| pos >= 0)
            }
            Self::FileGrep => {
                fields.iter().all(|(name, value)| match name.as_str() {
                    "branch" | "path" | "commit" | "pattern" | "exclude" | "include" => {
                        matches!(value, SdkValue::Text(_))
                    }
                    "ignoreCase" | "fixed" | "filesOnly" | "count" | "extended" => {
                        matches!(value, SdkValue::Bool(_))
                    }
                    "pageSize" | "pagePos" | "page" | "before" | "after" => {
                        matches!(value, SdkValue::Int(_))
                    }
                    "paths" => matches!(
                        value,
                        SdkValue::List(items) if items.len() <= 256
                            && items.iter().all(|v| matches!(v, SdkValue::Text(_)))
                    ),
                    _ => false,
                }) && args.get_text("branch").is_some()
                    && args.get_text("pattern").is_some()
                    && valid_limit(args.get_int("pageSize"))
                    && args.get_int("pagePos").is_none_or(|pos| pos >= 0)
            }
            Self::FileHistory => {
                fields.iter().all(|(name, value)| match name.as_str() {
                    "branch" | "commit" | "path" | "traversal" | "continuation" => {
                        matches!(value, SdkValue::Text(_))
                    }
                    "pageSize" | "page" => matches!(value, SdkValue::Int(_)),
                    _ => false,
                }) && args.get_text("branch").is_some()
                    && args.get_text("path").is_some()
                    && valid_limit(args.get_int("pageSize"))
            }
            Self::FileBlame => {
                fields.iter().all(|(name, value)| match name.as_str() {
                    "branch" | "commit" | "path" => matches!(value, SdkValue::Text(_)),
                    "fromLine" | "lineCount" => matches!(value, SdkValue::Int(_)),
                    _ => false,
                }) && args.get_text("branch").is_some()
                    && args.get_text("path").is_some()
                    && args.get_int("fromLine").is_none_or(|n| n >= 1)
                    && args
                        .get_int("lineCount")
                        .is_none_or(|n| (1..=crate::data::file::MAX_LINES).contains(&n))
            }
            Self::CommitGet => {
                fields.iter().all(|(name, value)| match name.as_str() {
                    "commit" | "branch" => matches!(value, SdkValue::Text(_)),
                    _ => false,
                }) && args.get_text("commit").is_some()
            }
            Self::CommitList => {
                fields.iter().all(|(name, value)| match name.as_str() {
                    "branch" | "at" | "after" => matches!(value, SdkValue::Text(_)),
                    "limit" => matches!(value, SdkValue::Int(_)),
                    _ => false,
                }) && args.get_text("branch").is_some()
                    && valid_limit(args.get_int("limit"))
            }
            Self::CommitDiff => {
                fields.iter().all(|(name, value)| match name.as_str() {
                    "ref" | "from" | "path" | "after" | "pinTo" | "pinFrom" => {
                        matches!(value, SdkValue::Text(_))
                    }
                    "hunks" | "pinned" => matches!(value, SdkValue::Bool(_)),
                    "limit" => matches!(value, SdkValue::Int(_)),
                    _ => false,
                }) && valid_limit(args.get_int("limit"))
            }
            Self::BranchList => {
                fields.iter().all(|(name, value)| match name.as_str() {
                    "name" | "prefix" | "excludePrefix" | "after" => {
                        matches!(value, SdkValue::Text(_))
                    }
                    "limit" => matches!(value, SdkValue::Int(_)),
                    _ => false,
                }) && valid_limit(args.get_int("limit"))
            }
            Self::ProjectStats => fields.iter().all(|(name, value)| match name.as_str() {
                "branch" | "commit" => matches!(value, SdkValue::Text(_)),
                _ => false,
            }),
            Self::StoreStats => fields.is_empty(),
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn valid_answer(self, value: &SdkValue) -> bool {
        match self {
            Self::File(inner) => inner.valid_answer(value),
            Self::FileGlob | Self::FileGrep => {
                value.get_text("kind") == Some("ok")
                    && matches!(value.get("items"), Some(SdkValue::List(_)))
                    && value.get("at").is_some()
            }
            Self::FileHistory => {
                matches!(value.get("items"), Some(SdkValue::List(_)))
                    && value.get_text("path").is_some()
            }
            Self::FileBlame => {
                matches!(value.get("lines"), Some(SdkValue::List(_)))
                    && value.get_text("path").is_some()
            }
            Self::CommitGet => {
                value.get_text("commit").is_some() && value.get_text("root").is_some()
            }
            Self::CommitList | Self::BranchList => {
                matches!(value.get("items"), Some(SdkValue::List(_)))
            }
            Self::CommitDiff => {
                matches!(value.get("items"), Some(SdkValue::List(_)))
                    && value.get_text("to").is_some()
            }
            Self::ProjectStats => {
                value.get_int("files").is_some() && value.get_int("directories").is_some()
            }
            Self::StoreStats => matches!(value, SdkValue::Map(_)),
        }
    }
}

/// Whether read request `args` passes [`serve`]'s checks of the request
/// alone: six fields, a method this route serves, its accepted `fields`
/// and non-empty Store, login revision and password texts (and non-empty
/// project text except for Store-wide `store.stats`, whose project is `""`).
/// The host worker checks it before it hands a read to its PostgreSQL lane,
/// so a held read is small. [`serve`] refuses whatever fails it, before
/// any session is taken.
pub fn checks(args: &SdkValue) -> bool {
    let text = |name| args.get_text(name).is_some_and(|text| !text.is_empty());
    let Some(method) = args.get_text("method").and_then(read_method) else {
        return false;
    };
    let project_ok = match method.store_wide() {
        true => args.get_text("project") == Some(""),
        false => text("project"),
    };
    matches!(args, SdkValue::Map(envelope) if envelope.len() == 6)
        && args.get("fields").is_some_and(|fields| method.accepts(fields))
        && project_ok
        && ["store", "login_revision", "password"]
            .into_iter()
            .all(text)
}

/// `method`'s argument and answer checks when this route serves it.
fn read_method(method: &str) -> Option<PgReadMethod> {
    PgReadMethod::of(method)
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(crate) fn routed(
    home: &Path,
    target: &Target,
    method: &str,
    fields: &[(String, SdkValue)],
) -> Option<Outcome> {
    use layerfs_machine::route::HostPaths;

    if !crate::admin::host_worker::read::cli() || layerfs_machine::in_process().is_none() {
        return None;
    }
    let StoreRef::Postgres { .. } = &target.store_ref else {
        return None;
    };
    let checked = read_method(method)?;
    let fields = SdkValue::Map(fields.to_vec());
    // a record connected before login revisions stays direct
    let revision = target.record.login_revision()?;
    if !checked.accepts(&fields)
        || layerfs_machine::record::machine::MachineRecord::admit_host(
            home,
            layerfs_home::names::HOST_MACHINE,
        )
        .is_err()
    {
        // a stopped host machine keeps PostgreSQL calls direct (§8.1)
        return None;
    }
    let saved = match crate::backend::postgresql::login::saved(&target.record) {
        Ok(saved) => saved,
        Err(refusal) => return Some(Err(refusal)),
    };
    let args = SdkValue::map([
        ("method", SdkValue::text(method)),
        ("store", SdkValue::text(&target.store)),
        ("project", SdkValue::text(&target.project)),
        ("fields", fields),
        ("login_revision", SdkValue::text(revision)),
        ("password", SdkValue::text(saved.password())),
    ]);
    let paths = match HostPaths::new(home) {
        Ok(paths) => paths,
        Err(error) => {
            layerfs_home::secret::wipe::value(args);
            return Some(Err(error));
        }
    };
    if !paths.request_fits(OP, &args) {
        // it goes direct: the copy of the password it carries goes now
        layerfs_home::secret::wipe::value(args);
        return None;
    }
    // None: no ready worker, so the read goes direct (#833); the copy of
    // the password the request held went with it
    paths.call_validated(OP, args, |value| checked.valid_answer(value))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(crate) fn routed(
    _home: &Path,
    _target: &Target,
    _method: &str,
    _fields: &[(String, SdkValue)],
) -> Option<Outcome> {
    None
}

/// Runs one authenticated PostgreSQL read request on the host worker.
pub fn serve(home: &Path, request: &SdkValue) -> Outcome {
    harden();
    let invalid = || refused("InvalidInput", "invalid host PostgreSQL read request");
    let SdkValue::Map(envelope) = request else {
        return Err(invalid());
    };
    if envelope.len() != 6 {
        return Err(invalid());
    }
    let method = request.get_text("method").ok_or_else(invalid)?;
    let allowed = read_method(method).ok_or_else(|| {
        refused(
            "Unsupported",
            "the host worker only serves file read, stat and list",
        )
    })?;
    let Some(fields @ SdkValue::Map(_)) = request.get("fields").filter(|f| allowed.accepts(f))
    else {
        return Err(refused(
            "InvalidInput",
            "invalid or unbounded PostgreSQL read arguments",
        ));
    };
    let (store, revision, mut open, fields) =
        prepared(home, request, fields, &invalid, allowed.store_wide())?;
    let outcome = crate::backend::postgresql::pool::run(home, &store, revision, &open, |service| {
        // the lease only once a session is in hand, the record checked again
        let lease = admit(home, &store, revision)?;
        let outcome = crate::admin::open::service::dispatch(service, method, fields);
        drop(lease);
        outcome
    });
    wipe_dial(&mut open);
    outcome
}

/// Runs one authenticated PostgreSQL write request (#819 P-B writes / #274 WS1) on
/// the host worker, its header already checked
/// ([`crate::admin::host_worker::write::header`]): `method` with `fields`, its content or
/// changes read from `source` when the request streams them. It is
/// admitted as a read is, on a held write session, and runs once. Admitting
/// removals (`branch.remove`, `project.hide_path`) install the home's bounded
/// place view before dispatch, identically to direct calls.
pub(crate) fn serve_write(
    home: &Path,
    request: &SdkValue,
    (method, fields): (&str, &SdkValue),
    source: Option<&mut dyn layerfs_store_service::methods::Source>,
) -> Outcome {
    harden();
    let invalid = || refused("InvalidInput", "invalid host PostgreSQL write request");
    let (store, revision, mut open, fields) = prepared(home, request, fields, &invalid, false)?;
    let run_call = |service: &layerfs_store_service::StoreService| {
        let lease = admit(home, &store, revision)?;
        let call = || match source {
            Some(source) => {
                crate::admin::open::service::dispatch_streamed(service, method, fields, source)
            }
            None => crate::admin::open::service::dispatch(service, method, fields),
        };
        let outcome = match crate::admin::route::place_view::admits(method) {
            true => crate::admin::route::place_view::scoped(&open, call),
            false => call(),
        };
        drop(lease);
        outcome
    };
    let outcome =
        crate::backend::postgresql::pool::run_write(home, &store, revision, &open, run_call);
    wipe_dial(&mut open);
    outcome
}

/// What a PostgreSQL request names, checked: its Store, its login
/// revision, the open arguments with the address dialled with the login it
/// sent, and `fields` with its project (omitted for Store-wide `store.stats`),
/// once the Store's record admitted it ([`admitted`]).
fn prepared<'a>(
    home: &Path,
    request: &'a SdkValue,
    fields: &SdkValue,
    invalid: &dyn Fn() -> SdkRefusal,
    store_wide: bool,
) -> Result<(StoreName, &'a str, OpenArgs, SdkValue), SdkRefusal> {
    let text = |name: &str| request.get_text(name).filter(|text| !text.is_empty());
    let store = text("store")
        .ok_or_else(invalid)
        .and_then(StoreName::parse)?;
    let revision = text("login_revision").ok_or_else(invalid)?;
    let password = text("password").ok_or_else(invalid)?;
    let SdkValue::Map(fields) = fields else {
        return Err(invalid());
    };
    if store_wide {
        if request.get_text("project") != Some("") {
            return Err(invalid());
        }
        let record = admitted(home, &store, revision)?;
        let dial = crate::backend::postgresql::login::dial_sent(&record, password)?;
        let selection = crate::backend::postgresql::connect::selection_at(&record, dial);
        let mut open = OpenArgs::dialled(home, &store, &record, selection);
        open.home = Some(home.to_path_buf());
        return Ok((store, revision, open, SdkValue::Map(fields.clone())));
    }
    let project = text("project")
        .ok_or_else(invalid)
        .and_then(ProjectName::parse)?;
    resolve::target(home, &format!("{store}/{project}"))?;
    let record = admitted(home, &store, revision)?;
    let dial = crate::backend::postgresql::login::dial_sent(&record, password)?;
    let selection = crate::backend::postgresql::connect::selection_at(&record, dial);
    let mut open = OpenArgs::dialled(home, &store, &record, selection).with_project(&project);
    open.home = Some(home.to_path_buf());
    let mut fields = fields.clone();
    fields.retain(|(name, _)| name != "project");
    fields.push(("project".to_owned(), SdkValue::text(project.as_str())));
    Ok((store, revision, open, SdkValue::Map(fields)))
}

/// Overwrites the address in `open`, which holds the password.
fn wipe_dial(open: &mut OpenArgs) {
    if let Some(url) = open
        .postgresql
        .as_mut()
        .and_then(|selection| selection.url.take())
    {
        layerfs_home::secret::wipe::text(url);
    }
}

/// The record of Store `store`, read under the Store's lock, when it admits
/// a read at login revision `revision`: present, unblocked, PostgreSQL, at
/// that revision, and the host machine admitted.
fn admitted(
    home: &Path,
    store: &str,
    revision: &str,
) -> Result<StoreRecord, layerfs_protocol::sdk::SdkRefusal> {
    let _lock = store::lock(home, store)?;
    checked(home, store, revision)
}

fn checked(
    home: &Path,
    store: &str,
    revision: &str,
) -> Result<StoreRecord, layerfs_protocol::sdk::SdkRefusal> {
    let record = StoreRecord::of(home, store)?;
    record.unblocked()?;
    let StoreRef::Postgres { .. } = record.store_ref()? else {
        return Err(refused(
            "Unsupported",
            format!("Store {store} is not a PostgreSQL Store"),
        ));
    };
    if record.login_revision() != Some(revision) {
        return Err(refused(
            "Conflict",
            format!("Store {store}'s login changed after this call read it; nothing was run"),
        ));
    }
    layerfs_machine::record::machine::MachineRecord::admit_host(
        home,
        layerfs_home::names::HOST_MACHINE,
    )?;
    Ok(record)
}

/// This call's lease, taken under the Store's lock with the record checked
/// there again, once its session is in hand: a read waiting for a session
/// or for the server's login holds none, so maintenance is not blocked by
/// it.
fn admit(
    home: &Path,
    store: &str,
    revision: &str,
) -> Result<lease::Lease, layerfs_protocol::sdk::SdkRefusal> {
    let _lock = store::lock(home, store)?;
    checked(home, store, revision)?;
    lease::claim_unblocked_locked(home, store)
}

/// Overwrites a PostgreSQL read `request`, which carries a password, once
/// its answer is written or it is dropped unrun.
pub fn wipe_request(request: SdkValue) {
    layerfs_home::secret::wipe::value(request);
}

/// Answers the management request that retires login revision `revision`
/// of Store `store`'s held sessions, unless it is the record's current one:
/// `{ closed }`, how many idle sessions closed.
pub fn retire_request(home: &Path, request: &SdkValue) -> Outcome {
    let invalid = || refused("InvalidInput", "a retire names its Store and revision");
    let store = request
        .get_text("store")
        .ok_or_else(invalid)
        .and_then(StoreName::parse)?;
    let revision = (request.get_text("revision"))
        .filter(|revision| !revision.is_empty())
        .ok_or_else(invalid)?;
    let closed = crate::backend::postgresql::pool::retire(home, &store, revision)?;
    Ok(SdkValue::map([("closed", SdkValue::Int(closed as i64))]))
}

/// After a `store connect`, `store upgrade` or `disconnect` replaced or removed login
/// revision `revision` of Store `store`, and with the Store's locks
/// dropped: asks a running host worker of `home` to retire it. It never
/// starts a worker, and its failure changes nothing: a call at the old
/// revision is refused when it is admitted or when it meets the sessions.
pub fn retire(home: &Path, store: &str, revision: Option<&str>) {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    if let (Some(revision), Some(_)) = (revision, layerfs_machine::in_process()) {
        if let Ok(paths) = layerfs_machine::route::HostPaths::new(home) {
            let args = SdkValue::map([
                ("store", SdkValue::text(store)),
                ("revision", SdkValue::text(revision)),
            ]);
            let _ = paths.call_existing(true, RETIRE, args);
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let _ = (home, store, revision);
}

/// No core file from this process: the host worker sets it before it reads
/// its first request, since any request may carry a PostgreSQL password.
pub fn limit_core_dumps() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        #[cfg(unix)]
        if let Err(error) =
            nix::sys::resource::setrlimit(nix::sys::resource::Resource::RLIMIT_CORE, 0, 0)
        {
            let _ = std::io::Write::write_all(
                &mut std::io::stderr(),
                format!("layerfs host worker: core dumps not limited: {error}\n").as_bytes(),
            );
        }
    });
}

/// Keeps a held password out of core dumps and, on Linux, out of reach of
/// the user's other processes: no core file, and a process no other process
/// of its user may read or trace (`PR_SET_DUMPABLE` 0), set once, as soon as
/// a PostgreSQL request is decoded and before any session holds its
/// password. A worker that served no PostgreSQL call stays observable by
/// its user (`/proc/<pid>/environ`), which proves its cleared environment.
/// macOS has no non-dumpable flag: there only the core file limit is set.
pub fn harden() {
    limit_core_dumps();
    #[cfg(target_os = "linux")]
    {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            if let Err(error) = nix::sys::prctl::set_dumpable(false) {
                let _ = std::io::Write::write_all(
                    &mut std::io::stderr(),
                    format!("layerfs host worker: process left dumpable: {error}\n").as_bytes(),
                );
            }
        });
    }
}


#[cfg(test)]
mod tests {
    use super::PgReadMethod;
    use layerfs_protocol::sdk::SdkValue;

    #[test]
    fn ws1_read_methods_cover_all_thirteen_and_reject_writes() {
        for name in [
            "file.read",
            "file.stat",
            "file.list",
            "file.glob",
            "file.grep",
            "file.history",
            "file.blame",
            "commit.get",
            "commit.list",
            "commit.diff",
            "branch.list",
            "project.stats",
            "store.stats",
        ] {
            assert!(PgReadMethod::of(name).is_some(), "missing read method {name}");
        }
        for write_name in [
            "file.write",
            "file.edit",
            "branch.fork",
            "branch.remove",
            "branch.merge",
            "branch.publish",
            "project.hide_path",
        ] {
            assert!(
                PgReadMethod::of(write_name).is_none(),
                "write method must not enter read allowlist: {write_name}"
            );
        }
    }

    #[test]
    fn ws1_read_method_args_validation() {
        let grep = PgReadMethod::of("file.grep").unwrap();
        assert!(grep.accepts(&SdkValue::map([
            ("branch", SdkValue::text("main")),
            ("pattern", SdkValue::text("needle")),
            ("extended", SdkValue::Bool(true)),
            ("ignoreCase", SdkValue::Bool(false)),
            ("pageSize", SdkValue::Int(50)),
        ])));
        assert!(!grep.accepts(&SdkValue::map([
            ("branch", SdkValue::text("main")),
            ("pattern", SdkValue::text("needle")),
            ("unexpectedField", SdkValue::Bool(true)),
        ])));

        let glob = PgReadMethod::of("file.glob").unwrap();
        assert!(glob.accepts(&SdkValue::map([
            ("branch", SdkValue::text("main")),
            ("pattern", SdkValue::text("**/*.txt")),
        ])));

        let commit_get = PgReadMethod::of("commit.get").unwrap();
        assert!(!commit_get.accepts(&SdkValue::map([("branch", SdkValue::text("main"))])));
        assert!(commit_get.accepts(&SdkValue::map([("commit", SdkValue::text("abc123"))])));
        assert!(!commit_get.accepts(&SdkValue::map([])));

        let store_stats = PgReadMethod::of("store.stats").unwrap();
        assert!(store_stats.store_wide());
        assert!(store_stats.accepts(&SdkValue::map([])));
        assert!(!store_stats.accepts(&SdkValue::map([("extra", SdkValue::Int(1))])));
    }
}
