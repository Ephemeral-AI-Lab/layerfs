//! The native CLI worker's bounded, read-only Store protocol.
use layerfs_home::names::{ProjectName, StoreName};
use layerfs_home::reply::outcome::{refused, Outcome};
use layerfs_protocol::sdk::SdkValue;
use std::cell::Cell;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::admin::route::resolve::{self, Target};
use crate::data::file::{MAX_LINES, MAX_SAFE};

/// One native worker call asks for one Store method.
pub const OP: &str = "store.call";

/// Why a CLI Store call eligible for host-worker inspection took the direct route.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DirectReason {
    NoLoginRevision,
    ArgumentsRejected,
    HostStopped,
    EnvelopeExceeded,
    MissingProject,
    MethodNotAllowlisted,
    StoreNotHostRoutable,
    InputMaterialized,
    UnexpectedDeferredInput,
    SpoolFailed,
    ChangesExceedBudget,
}

impl DirectReason {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::NoLoginRevision => "no login_revision",
            Self::ArgumentsRejected => "arguments not allowlisted",
            Self::HostStopped => "host machine stopped",
            Self::EnvelopeExceeded => "request exceeds host envelope",
            Self::MissingProject => "missing project",
            Self::MethodNotAllowlisted => "method not allowlisted",
            Self::StoreNotHostRoutable => "store not host-routable",
            Self::InputMaterialized => "input already materialized",
            Self::UnexpectedDeferredInput => "unexpected deferred input",
            Self::SpoolFailed => "spool failed",
            Self::ChangesExceedBudget => "changes exceed worker budget",
        }
    }
}

/// Process-wide host-worker route counts by outcome and direct-fallback reason.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RouteCounts {
    /// Calls that returned a successful host-worker reply.
    pub worker: u64,
    /// Direct fallbacks because a PostgreSQL Store record lacked `login_revision`.
    pub direct_no_login_revision: u64,
    /// Direct fallbacks because arguments fell outside the bounded allowlist.
    pub direct_arguments_rejected: u64,
    /// Direct fallbacks because the host machine was stopped.
    pub direct_host_stopped: u64,
    /// Direct fallbacks because the request exceeded the host envelope limit.
    pub direct_envelope_exceeded: u64,
    /// Direct fallbacks because a project-scoped read had an empty project.
    pub direct_missing_project: u64,
    /// Direct fallbacks because the Store method is not host-worker allowlisted.
    pub direct_method_not_allowlisted: u64,
    /// Direct fallbacks because the Store is not routable on this host.
    pub direct_store_not_host_routable: u64,
    /// Direct fallbacks because a `file.write`/`file.apply` input was already materialized.
    pub direct_input_materialized: u64,
    /// Direct fallbacks because a non-streaming write carried a deferred input.
    pub direct_unexpected_deferred_input: u64,
    /// Direct fallbacks because spooling a streamed input failed.
    pub direct_spool_failed: u64,
    /// Direct fallbacks because a `file.apply` list exceeded the worker budget.
    pub direct_changes_exceed_budget: u64,
    /// Direct fallbacks because no ready host worker was available (#833).
    pub direct_worker_unavailable: u64,
}

struct AtomicRouteCounts {
    worker: AtomicU64,
    direct_no_login_revision: AtomicU64,
    direct_arguments_rejected: AtomicU64,
    direct_host_stopped: AtomicU64,
    direct_envelope_exceeded: AtomicU64,
    direct_missing_project: AtomicU64,
    direct_method_not_allowlisted: AtomicU64,
    direct_store_not_host_routable: AtomicU64,
    direct_input_materialized: AtomicU64,
    direct_unexpected_deferred_input: AtomicU64,
    direct_spool_failed: AtomicU64,
    direct_changes_exceed_budget: AtomicU64,
    direct_worker_unavailable: AtomicU64,
}

static ROUTE_COUNTS: AtomicRouteCounts = AtomicRouteCounts {
    worker: AtomicU64::new(0),
    direct_no_login_revision: AtomicU64::new(0),
    direct_arguments_rejected: AtomicU64::new(0),
    direct_host_stopped: AtomicU64::new(0),
    direct_envelope_exceeded: AtomicU64::new(0),
    direct_missing_project: AtomicU64::new(0),
    direct_method_not_allowlisted: AtomicU64::new(0),
    direct_store_not_host_routable: AtomicU64::new(0),
    direct_input_materialized: AtomicU64::new(0),
    direct_unexpected_deferred_input: AtomicU64::new(0),
    direct_spool_failed: AtomicU64::new(0),
    direct_changes_exceed_budget: AtomicU64::new(0),
    direct_worker_unavailable: AtomicU64::new(0),
};

/// Snapshot of process-wide host-worker route counts.
pub fn route_counts() -> RouteCounts {
    let load = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
    RouteCounts {
        worker: load(&ROUTE_COUNTS.worker),
        direct_no_login_revision: load(&ROUTE_COUNTS.direct_no_login_revision),
        direct_arguments_rejected: load(&ROUTE_COUNTS.direct_arguments_rejected),
        direct_host_stopped: load(&ROUTE_COUNTS.direct_host_stopped),
        direct_envelope_exceeded: load(&ROUTE_COUNTS.direct_envelope_exceeded),
        direct_missing_project: load(&ROUTE_COUNTS.direct_missing_project),
        direct_method_not_allowlisted: load(&ROUTE_COUNTS.direct_method_not_allowlisted),
        direct_store_not_host_routable: load(&ROUTE_COUNTS.direct_store_not_host_routable),
        direct_input_materialized: load(&ROUTE_COUNTS.direct_input_materialized),
        direct_unexpected_deferred_input: load(&ROUTE_COUNTS.direct_unexpected_deferred_input),
        direct_spool_failed: load(&ROUTE_COUNTS.direct_spool_failed),
        direct_changes_exceed_budget: load(&ROUTE_COUNTS.direct_changes_exceed_budget),
        direct_worker_unavailable: load(&ROUTE_COUNTS.direct_worker_unavailable),
    }
}

pub(crate) fn record_worker(outcome: &Outcome) {
    if outcome.is_ok() {
        ROUTE_COUNTS.worker.fetch_add(1, Ordering::Relaxed);
    }
}

pub(crate) fn record_worker_unavailable() {
    ROUTE_COUNTS
        .direct_worker_unavailable
        .fetch_add(1, Ordering::Relaxed);
}

pub(crate) fn record_direct(worker: &str, op: &str, reason: DirectReason) {
    let counter = match reason {
        DirectReason::NoLoginRevision => &ROUTE_COUNTS.direct_no_login_revision,
        DirectReason::ArgumentsRejected => &ROUTE_COUNTS.direct_arguments_rejected,
        DirectReason::HostStopped => &ROUTE_COUNTS.direct_host_stopped,
        DirectReason::EnvelopeExceeded => &ROUTE_COUNTS.direct_envelope_exceeded,
        DirectReason::MissingProject => &ROUTE_COUNTS.direct_missing_project,
        DirectReason::MethodNotAllowlisted => &ROUTE_COUNTS.direct_method_not_allowlisted,
        DirectReason::StoreNotHostRoutable => &ROUTE_COUNTS.direct_store_not_host_routable,
        DirectReason::InputMaterialized => &ROUTE_COUNTS.direct_input_materialized,
        DirectReason::UnexpectedDeferredInput => &ROUTE_COUNTS.direct_unexpected_deferred_input,
        DirectReason::SpoolFailed => &ROUTE_COUNTS.direct_spool_failed,
        DirectReason::ChangesExceedBudget => &ROUTE_COUNTS.direct_changes_exceed_budget,
    };
    counter.fetch_add(1, Ordering::Relaxed);
    layerfs_home::log::trace::route(worker, op, "direct", reason.as_str());
}

thread_local! {
    static CLI: Cell<bool> = const { Cell::new(false) };
}

/// Whether this thread runs a checked operation of the CLI executable.
pub(crate) fn cli() -> bool {
    CLI.get()
}

/// Enables planning for one checked operation of the CLI executable.
pub fn with_cli<T>(enabled: bool, call: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            CLI.set(self.0);
        }
    }
    let _restore = Restore(CLI.replace(enabled));
    call()
}

/// One allowlisted read method, shared with the PostgreSQL route
/// ([`crate::admin::host_worker::postgresql`]).
#[derive(Clone, Copy)]
pub(crate) enum Method {
    Read,
    Stat,
    List,
}

impl Method {
    pub(crate) fn of(name: &str) -> Option<Self> {
        match name {
            "file.read" => Some(Self::Read),
            "file.stat" => Some(Self::Stat),
            "file.list" => Some(Self::List),
            _ => None,
        }
    }

    // Check only the bounded transport contract. The engine still validates
    // names, paths, snapshot pins and operands exactly as for direct calls.
    pub(crate) fn accepts(self, args: &SdkValue) -> bool {
        let SdkValue::Map(fields) = args else {
            return false;
        };
        if !fields.iter().all(|(name, value)| match name.as_str() {
            "branch" | "path" | "commit" => matches!(value, SdkValue::Text(_)),
            "binary" => matches!(self, Self::Read) && value == &SdkValue::Bool(true),
            "startLine" | "endLine" => {
                matches!(self, Self::Read) && matches!(value, SdkValue::Int(_))
            }
            "startOffset" => {
                matches!(self, Self::Read) && matches!(value, SdkValue::Int(n) if *n >= 0)
            }
            "offsetProof" => {
                matches!(self, Self::Read) && matches!(value, SdkValue::Text(s) if s.len() == 64)
            }
            "pageSize" | "pagePos" => {
                matches!(self, Self::List) && matches!(value, SdkValue::Int(_))
            }
            "afterName" => {
                matches!(self, Self::List)
                    && matches!(value, SdkValue::Text(s) if !s.is_empty() && s.len() <= layerfs_content::filesystem::limits::MAXIMUM_NAME_BYTES)
            }
            _ => false,
        }) || args.get_text("path").is_none()
            || args.get_text("branch").is_none()
        {
            return false;
        }
        match self {
            Self::Read => match (args.get_int("startLine"), args.get_int("endLine")) {
                (Some(start), Some(end)) => {
                    // any window: the Store's reply budget bounds the answer
                    start >= 1
                        && start <= end
                        && end <= MAX_SAFE
                        && args.get_bool("binary")
                        && args
                            .get_int("startOffset")
                            .is_none_or(|offset| offset >= 0 && args.get_text("commit").is_some())
                        && (args.get_int("startOffset").is_some_and(|offset| offset > 0)
                            == args.get_text("offsetProof").is_some())
                }
                _ => false,
            },
            Self::Stat => true,
            Self::List => {
                args.get_int("pageSize").is_some_and(|size| {
                    (1..=layerfs_home::reply::cursor::MAX_LIMIT).contains(&size)
                }) && args.get_int("pagePos").is_none_or(|pos| pos >= 0)
            }
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub(crate) fn valid_answer(self, value: &SdkValue) -> bool {
        let Some(at) = value.get("at") else {
            return false;
        };
        let snapshot = value.get_text("kind") == Some("ok")
            && value.get_text("snapshot").is_some()
            && value.get_text("root").is_some()
            && value.get_text("path").is_some()
            && at.get_text("id").is_some()
            && matches!(at.get_text("kind"), Some("Commit" | "Layer"))
            && matches!(at.get("branch"), Some(SdkValue::Null | SdkValue::Text(_)))
            && at.get_text("root").is_some();
        snapshot
            && match self {
                Self::Read if value.get_bool("binary") => value.get_int("size").is_some(),
                Self::Read => {
                    matches!(value.get("binary"), None | Some(SdkValue::Bool(false)))
                        && value.get_text("text").is_some()
                        && value.get_int("size").is_some()
                        && value.get_int("startLine").is_some()
                        && nullable_int(value, "endLine")
                        && nullable_int(value, "nextLine")
                        && nullable_int(value, "nextOffset")
                        && (value.get_int("nextOffset").is_some()
                            == value
                                .get_text("nextOffsetProof")
                                .is_some_and(|tag| tag.len() == 64))
                        && matches!(value.get("lineTruncated"), Some(SdkValue::Bool(_)))
                }
                Self::Stat => {
                    inode(value)
                        && value.get_int("size").is_some()
                        && value.get_int("mode").is_some()
                        && value.get_int("modifiedMs").is_some()
                }
                Self::List => {
                    nullable_int(value, "nextPagePos")
                        && match value.get("nextAfterName") {
                            None | Some(SdkValue::Null) => true,
                            Some(SdkValue::Text(name)) => {
                                !name.is_empty()
                                    && name.len()
                                        <= layerfs_content::filesystem::limits::MAXIMUM_NAME_BYTES
                            }
                            _ => false,
                        }
                        && value.get_int("removed_count").is_some()
                        && matches!(value.get("items"), Some(SdkValue::List(items)) if items.iter().all(|row| {
                            row.get_text("name").is_some() && row.get_text("path").is_some() && inode(row)
                        }))
                }
            }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn nullable_int(value: &SdkValue, field: &str) -> bool {
    matches!(value.get(field), Some(SdkValue::Null | SdkValue::Int(_)))
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn inode(value: &SdkValue) -> bool {
    matches!(value.get_text("type"), Some("file" | "dir" | "symlink"))
        && value.get_int("inode").is_some()
}

/// All bounded read-only Store methods served by the host worker on both
/// SQLite and PostgreSQL sessions.
#[derive(Clone, Copy)]
pub(crate) enum ReadMethod {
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

impl ReadMethod {
    pub(crate) fn of(name: &str) -> Option<Self> {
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

    pub(crate) fn store_wide(self) -> bool {
        matches!(self, Self::StoreStats)
    }

    pub(crate) fn accepts(self, args: &SdkValue) -> bool {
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
                    "ignoreCase" | "omitHiddenCount" => matches!(value, SdkValue::Bool(_)),
                    "pageSize" | "pagePos" | "page" => matches!(value, SdkValue::Int(_)),
                    "afterPath" => matches!(value, SdkValue::Text(_)),
                    "patterns" => matches!(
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
                    "afterPath" | "afterRoot" => matches!(value, SdkValue::Text(_)),
                    "afterSkip" | "afterSkipped" | "afterOffset" => {
                        matches!(value, SdkValue::Int(n) if *n >= 0)
                    }
                    "afterLine" => matches!(value, SdkValue::Int(n) if *n >= 1),
                    "afterProof" => matches!(value, SdkValue::Text(tag) if tag.len() == 64),
                    "afterFollowing" => {
                        matches!(value, SdkValue::Int(n) if (0..=MAX_LINES).contains(n))
                    }
                    "afterDone" => matches!(value, SdkValue::Bool(_)),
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
                    && (args.get_int("afterOffset").is_some()
                        == args.get_text("afterProof").is_some())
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
                "branch" | "commit" | "path" => matches!(value, SdkValue::Text(_)),
                _ => false,
            }),
            Self::StoreStats => fields.is_empty(),
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub(crate) fn valid_answer(self, value: &SdkValue) -> bool {
        match self {
            Self::File(inner) => inner.valid_answer(value),
            Self::FileGlob | Self::FileGrep => {
                value.get_text("kind") == Some("ok")
                    && matches!(value.get("items"), Some(SdkValue::List(_)))
                    && value.get("at").is_some()
                    && (!matches!(self, Self::FileGrep)
                        || value.get("nextResume").is_none_or(|state| {
                            state.get_int("offset").is_none()
                                || state.get_text("proof").is_some_and(|tag| tag.len() == 64)
                        }))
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

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(crate) fn routed(
    home: &Path,
    target: &Target,
    method: &str,
    fields: &[(String, SdkValue)],
) -> Option<Outcome> {
    use crate::admin::record::store::StoreRef;
    use layerfs_machine::route::{HostPaths, HOST_MAX_REPLY, HOST_MAX_REQUEST};

    if !cli() {
        return None;
    }
    let StoreRef::Sqlite { machine, .. } = &target.store_ref else {
        return None;
    };
    if layerfs_machine::in_process() != Some(machine.as_str()) {
        return None;
    }
    let checked = ReadMethod::of(method)?;
    let fields = SdkValue::Map(fields.to_vec());
    if !checked.accepts(&fields) {
        record_direct(machine, method, DirectReason::ArgumentsRejected);
        return None;
    }
    if !checked.store_wide() && target.project.is_empty() {
        record_direct(machine, method, DirectReason::MissingProject);
        return None;
    }

    // The engine caps text and positional list responses at 48 KiB. List
    // rows copy the basename into both name and path. Allow six JSON bytes
    // per input byte, duplicated header fields, and fixed reply metadata.
    // The other routed reads answer within the engine's own reply budgets:
    // 48 KiB for glob, grep, history, blame and commit diff pages (128 KiB
    // for a commit diff page narrowed by `path`), 64 KiB for
    // commit and branch list pages (a message is at most 4 KiB), a few KiB
    // for commit get and the statistics, all far under this bound.
    const _: () = assert!(12 * 48 * 1024 + 2 * HOST_MAX_REQUEST + 4096 <= HOST_MAX_REPLY);
    // A commit diff page narrowed by `path` has its own, larger budget; its
    // rows are not duplicated, so six JSON bytes per budget byte.
    const _: () = assert!(
        6 * layerfs_store_service::filesystem::compare::diff::SCOPED_REPLY_BUDGET
            + 2 * HOST_MAX_REQUEST
            + 4096
            <= HOST_MAX_REPLY
    );
    let project = match checked.store_wide() {
        true => "",
        false => target.project.as_str(),
    };
    let args = SdkValue::map([
        ("method", SdkValue::text(method)),
        ("store", SdkValue::text(&target.store)),
        ("project", SdkValue::text(project)),
        ("fields", fields),
    ]);
    let paths = match HostPaths::new(home) {
        Ok(paths) => paths,
        Err(error) => return Some(Err(error)),
    };
    if !paths.request_fits(OP, &args) {
        record_direct(machine, method, DirectReason::EnvelopeExceeded);
        return None;
    }
    // None also when no worker is ready: the read goes direct (#833)
    match paths.call_validated(OP, args, |value| checked.valid_answer(value)) {
        Some(outcome) => {
            record_worker(&outcome);
            Some(outcome)
        }
        None => {
            record_worker_unavailable();
            None
        }
    }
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

/// Runs one authenticated request from the native worker's ordinary lane.
pub fn serve(home: &Path, request: &SdkValue) -> Outcome {
    let invalid = || refused("InvalidInput", "invalid native Store read request");
    let SdkValue::Map(envelope) = request else {
        return Err(invalid());
    };
    if envelope.len() != 4 {
        return Err(invalid());
    }
    let method = request.get_text("method").ok_or_else(invalid)?;
    let allowed = ReadMethod::of(method).ok_or_else(|| {
        refused(
            "Unsupported",
            "the host worker serves only its bounded Store reads",
        )
    })?;
    let store = request
        .get_text("store")
        .ok_or_else(invalid)
        .and_then(StoreName::parse)?;
    let fields = request.get("fields").ok_or_else(invalid)?;
    if !allowed.accepts(fields) {
        return Err(refused(
            "InvalidInput",
            "invalid or unbounded native Store read arguments",
        ));
    }
    if allowed.store_wide() {
        if request.get_text("project") != Some("") {
            return Err(invalid());
        }
        return crate::admin::open::host::run_host(
            home,
            store.as_str(),
            "",
            method,
            fields.clone(),
        );
    }
    let project = request
        .get_text("project")
        .ok_or_else(invalid)
        .and_then(ProjectName::parse)?;
    let resolved = resolve::target(home, &format!("{store}/{project}"))?;
    crate::admin::open::host::run_host(
        home,
        &resolved.store,
        &resolved.project,
        method,
        fields.clone(),
    )
}
