//! The Workspace probe (layerfs-project#227 §2.3, from
//! `sandbox/workspace.rs`): Workspace `<sandbox>:<workspace>` against its
//! daemon's whole `sandbox.doctor_workspaces` list (pages of at most 32
//! rows under one generation, 5 s for the list) and the Sandbox folder's
//! Workspace records (on `native` and for a direct Sandbox the home's, on
//! a worker machine the worker's own, where this probe runs inside the
//! `doctor.sandbox` request, scoped to it when it is the node asked). It is named by its record's `name`, else by
//! its id.
//!
//! - `workspace.listed` (error): recorded but not listed by its daemon, or
//!   listed but not recorded.
//! - `workspace.root` (error): its daemon holds it, but its root is not
//!   mounted: the daemon's own observation of its kernel mount (`mounted`,
//!   its mount phase `Ready`), not a `stat` of the root, which would block
//!   past any deadline on a mount that does not answer. A mount being made
//!   or removed (`binding`, `attaching`, `closing`) is not a finding.
//! - `workspace.activity` (error): a broken Workspace (its uncommitted
//!   changes are lost), or an uncertain outcome or a local failure whose
//!   custody its daemon retains; it carries `no_fix_reason`.
//!
//! A list with no verdict never reads as `ok` (Ephemeral-AI-Lab/layerfs#747:
//! a `Busy` or lost list used to leave the Sandbox `ok`): the Workspace is
//! `not_checked` with its reason (`busy`, `timeout`, `lost`), which the
//! walk's rollup makes its Sandbox's `not_checked` too. A daemon that does
//! not answer leaves it `not_checked`, `blocked_by` that daemon.
use super::daemon::{self, Session};
use super::Probe;
use crate::doctor::verdict::{Blocked, Reason, Status, Verdict};
use crate::node::kind::{Id, Kind};
use layerfs_protocol::daemon::{DaemonPhase, Reply, Request};
use layerfs_protocol::sdk::{SdkCall, SdkValue};
use layerfs_sandbox::record::{SandboxRecord, WorkspaceRecord};
use std::path::{Path, PathBuf};
use std::time::Instant;

/// `workspace.listed`.
pub const LISTED: &str = "workspace.listed";
/// `workspace.root`.
pub const ROOT: &str = "workspace.root";
/// `workspace.activity`.
pub const ACTIVITY: &str = "workspace.activity";

/// The most rows one page of the list holds.
pub const PAGE: usize = 32;

/// Why no remedy is given for a Workspace its daemon does not hold as
/// recorded, or whose mount is gone.
const NO_FIX: &str = "no proven remedy: `workspace unmount --discard --force` is not proven to \
                      clear it";
/// Why none is given for a broken Workspace: the discarding forced unmount
/// loses its uncommitted changes, so it stays a manual call.
const NO_FIX_BROKEN: &str = "the discarding forced unmount loses uncommitted changes, so the \
                             doctor does not run it automatically: run `layerfs workspace \
                             unmount <ws> --discard --force` by hand";
/// Why none is given for retained custody.
const NO_FIX_CUSTODY: &str = "no call gives up custody: `workspace unmount --discard --force` is \
                              refused while its daemon retains it \
                              (Ephemeral-AI-Lab/layerfs#747)";

/// One row of a daemon's Workspace list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    /// Its id, 64 hex digits.
    pub id: String,
    /// Its activity: `binding`, `idle`, `attaching`, `committing`,
    /// `closing`, `uncertain`, `failed` or `local_failure`.
    pub activity: String,
    /// Whether its kernel mount is ready.
    pub mounted: bool,
    /// Why it is broken; None when it is not, and from a daemon that does
    /// not say.
    pub broken: Option<String>,
}

/// One Workspace record of a Sandbox, as the probe names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Recorded {
    /// Its id, 64 hex digits.
    pub id: String,
    /// Its name in the node id: its record's `name`, else its id.
    pub name: String,
    /// The Store whose daemon serves it.
    pub store: Option<String>,
    /// Its project in that Store.
    pub project: Option<String>,
    /// Its Branch.
    pub branch: Option<String>,
}

impl Recorded {
    fn of(record: &WorkspaceRecord) -> Option<Self> {
        let id = record.id()?.to_owned();
        Some(Recorded {
            name: record.name().unwrap_or(&id).to_owned(),
            id,
            store: record.store().map(str::to_owned),
            project: record.project().map(str::to_owned),
            branch: record.branch().map(str::to_owned),
        })
    }
}

/// The folder of Sandbox `sandbox` under `home`: its record's, else the
/// layout's.
pub(crate) fn folder(home: &Path, sandbox: &str) -> PathBuf {
    match SandboxRecord::read(home, sandbox) {
        Ok(Some(record)) => record.dir(home),
        _ => layerfs_home::disk::paths::sandbox_dir(home, sandbox),
    }
}

/// The Workspaces Sandbox folder `dir` records, ordered by name; Err when
/// the folder cannot be read (the recorded set is unknown, not empty).
pub(crate) fn recorded(dir: &Path) -> Result<Vec<Recorded>, String> {
    let records = layerfs_sandbox::record::discovery::workspaces(dir).map_err(|r| r.message)?;
    let mut found: Vec<Recorded> = (records.iter())
        .filter_map(|(_, record)| Recorded::of(record))
        .collect();
    found.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(found)
}

/// The probe of `workspace:<sandbox>:<workspace>`: asked of its Sandbox's
/// worker when the Sandbox's calls run in one (`remote::node`), else
/// [`local`].
pub fn probe(probe: &Probe<'_>) -> Verdict {
    match super::remote::node(probe) {
        Some(verdict) => verdict,
        None => local(probe),
    }
}

/// The probe of `workspace:<sandbox>:<workspace>` from this side's
/// records: here for a Sandbox whose calls run here, inside the worker
/// otherwise.
pub fn local(probe: &Probe<'_>) -> Verdict {
    let Some((sandbox, name)) = probe.node.id.parts() else {
        return unchecked(Reason::Lost, "its name is not <sandbox>:<workspace>");
    };
    let all = match recorded(&folder(probe.home, sandbox)) {
        Ok(all) => all,
        Err(why) => {
            return unchecked(
                Reason::Lost,
                &format!("its Sandbox's Workspace records cannot be read: {why}"),
            )
        }
    };
    let mine = all.iter().find(|one| one.name == name || one.id == name);
    // a Workspace no record names is one a daemon of its Sandbox lists by id
    let stores: Vec<String> = match mine.and_then(|one| one.store.clone()) {
        Some(store) => vec![store],
        None if mine.is_some() => return unchecked(Reason::Lost, "its record names no Store"),
        None => match SandboxRecord::read(probe.home, sandbox) {
            Ok(Some(record)) => record.stores(),
            _ => Vec::new(),
        },
    };
    let id = mine.map_or(name, |one| one.id.as_str());
    let mut listed = None;
    for store in &stores {
        match list(probe.home, sandbox, store, probe.deadline) {
            Ok(rows) => {
                if let Some(row) = rows.into_iter().find(|row| row.id == id) {
                    listed = Some(row);
                    break;
                }
            }
            Err(verdict) => return *verdict,
        }
    }
    judge(id, mine.is_some(), listed.as_ref())
}

/// The verdict on Workspace `id`, `recorded` or not, from its daemon's
/// whole list, in which it is `listed` or not.
pub fn judge(id: &str, recorded: bool, listed: Option<&Row>) -> Verdict {
    let Some(row) = listed else {
        if !recorded {
            return unchecked(
                Reason::Lost,
                "no record names it and its daemon does not list it",
            );
        }
        return Verdict::found(
            Status::Error,
            LISTED,
            "on record, but its daemon does not list it",
        )
        .evidence(SdkValue::map([
            ("id", SdkValue::text(id)),
            ("recorded", SdkValue::Bool(true)),
            ("listed", SdkValue::Bool(false)),
        ]))
        .no_fix(NO_FIX);
    };
    let facts = |listed_only: bool| {
        let mut facts = vec![
            ("id", SdkValue::text(&row.id)),
            ("activity", SdkValue::text(&row.activity)),
            ("mounted", SdkValue::Bool(row.mounted)),
        ];
        if let Some(cause) = &row.broken {
            facts.push(("broken", SdkValue::text(cause)));
        }
        if listed_only {
            facts.push(("recorded", SdkValue::Bool(false)));
        }
        SdkValue::Map(
            (facts.into_iter())
                .map(|(key, value)| (key.to_owned(), value))
                .collect(),
        )
    };
    if !recorded {
        return Verdict::found(
            Status::Error,
            LISTED,
            "its daemon lists it, but no record names it",
        )
        .evidence(facts(true))
        .no_fix(NO_FIX);
    }
    let moving = matches!(row.activity.as_str(), "binding" | "attaching" | "closing");
    if !row.mounted && !moving {
        return Verdict::found(
            Status::Error,
            ROOT,
            "its daemon holds it, but its root is not mounted",
        )
        .evidence(facts(false))
        .no_fix(NO_FIX);
    }
    if let Some(cause) = &row.broken {
        return Verdict::found(
            Status::Error,
            ACTIVITY,
            format!(
                "it is broken ({cause}): its uncommitted changes are lost, and \
                 `workspace unmount --discard --force` ends it"
            ),
        )
        .evidence(facts(false))
        .no_fix(NO_FIX_BROKEN);
    }
    let why = match row.activity.as_str() {
        "uncertain" => {
            "the outcome of an operation on it is not known, and its daemon retains custody"
        }
        "failed" | "local_failure" => {
            "a local failure stopped its writes, and its daemon retains custody"
        }
        _ => return Verdict::ok(),
    };
    Verdict::found(Status::Error, ACTIVITY, why)
        .evidence(facts(false))
        .no_fix(NO_FIX_CUSTODY)
}

/// `not_checked` for `reason` on `workspace.listed`, with `message`.
fn unchecked(reason: Reason, message: &str) -> Verdict {
    Verdict {
        message: Some(message.to_owned()),
        ..Verdict::unchecked(reason, Some(LISTED))
    }
}

/// The whole list of Sandbox `sandbox`'s daemon of Store `store` under
/// `home`, by `deadline`; the Workspace's verdict when there is none:
/// `not_checked`, `blocked_by` the daemon when it does not answer, or
/// with the list's reason.
pub(crate) fn list(
    home: &Path,
    sandbox: &str,
    store: &str,
    deadline: Instant,
) -> Result<Vec<Row>, Box<Verdict>> {
    let daemon = Id::new(Kind::Daemon, format!("{sandbox}/{store}"));
    let mut session = match daemon::open(home, sandbox, store, deadline) {
        Ok(session) => session,
        Err(verdict) => {
            return Err(Box::new(Verdict::blocked(Blocked {
                by: daemon,
                status: verdict.status,
            })))
        }
    };
    let listed = rows_of(&mut session, &daemon);
    session.end();
    listed
}

/// The whole list through `session` with daemon `daemon`; the
/// Workspace's verdict when there is none.
pub(crate) fn rows_of(session: &mut Session, daemon: &Id) -> Result<Vec<Row>, Box<Verdict>> {
    match session.status.phase {
        DaemonPhase::ControlReady => pages(session),
        DaemonPhase::Retained => Err(Box::new(Verdict::blocked(Blocked {
            by: daemon.clone(),
            status: Status::Error,
        }))),
        // the reserved slot serves no Workspace list, so none is asked for
        DaemonPhase::Recovery => Err(Box::new(unchecked(
            Reason::Busy,
            "other calls hold every ordinary control slot of its daemon",
        ))),
        _ => Err(Box::new(unchecked(
            Reason::Busy,
            "its daemon is still starting",
        ))),
    }
}

/// The daemon's whole list, page by page under one generation; any page
/// that does not fit gives no verdict, and nothing is asked again.
fn pages(session: &mut Session) -> Result<Vec<Row>, Box<Verdict>> {
    let lost = || {
        unchecked(
            Reason::Lost,
            "its daemon's Workspace list did not come back whole",
        )
    };
    let timeout = || {
        unchecked(
            Reason::Timeout,
            "its time ran out while its daemon's list was read",
        )
    };
    let mut offset = 0i64;
    let mut generation: Option<String> = None;
    let mut rows: Vec<Row> = Vec::new();
    loop {
        if session.expired() {
            return Err(Box::new(timeout()));
        }
        let args = SdkValue::map([
            ("offset", SdkValue::Int(offset)),
            (
                "generation",
                generation.clone().map_or(SdkValue::Null, SdkValue::text),
            ),
        ]);
        let answer = session.call(Request::Sdk(SdkCall {
            method: "sandbox.doctor_workspaces".into(),
            args,
        }));
        let value = match answer {
            Ok(Reply::Sdk(value)) => value,
            // the registry's admission is held: no retry
            Ok(Reply::SdkRefused(refusal)) if refusal.code == "Busy" => {
                return Err(Box::new(unchecked(
                    Reason::Busy,
                    "its daemon's Workspace registry is held by an operation",
                )))
            }
            // the doctor's own deadline closed its socket
            Err(()) if session.expired() => return Err(Box::new(timeout())),
            // membership changed between pages, a daemon without the
            // diagnostic list, or a lost reply: no stable answer
            _ => return Err(Box::new(lost())),
        };
        let Some(SdkValue::List(page)) = value.get("workspaces") else {
            return Err(Box::new(lost()));
        };
        let Some(current) = (value.get_text("generation"))
            .filter(|s| s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        else {
            return Err(Box::new(lost()));
        };
        let moved = generation
            .as_deref()
            .is_some_and(|expected| expected != current);
        if moved || page.len() > PAGE {
            return Err(Box::new(lost()));
        }
        generation = Some(current.to_owned());
        for item in page {
            let row = row_of(item).ok_or_else(|| Box::new(lost()))?;
            // ids come in order, each once
            if rows.last().is_some_and(|last| last.id >= row.id) {
                return Err(Box::new(lost()));
            }
            rows.push(row);
        }
        let seen = i64::try_from(rows.len()).unwrap_or(i64::MAX);
        let read = i64::try_from(page.len()).unwrap_or(i64::MAX);
        match value.get("next_offset") {
            Some(SdkValue::Int(next)) if *next == offset + read && *next > offset => offset = *next,
            Some(SdkValue::Null) if value.get_int("total") == Some(seen) => return Ok(rows),
            _ => return Err(Box::new(lost())),
        }
    }
}

/// One row of a page; None when it is malformed.
fn row_of(item: &SdkValue) -> Option<Row> {
    let id = (item.get_text("workspace"))
        .filter(|id| id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()))?;
    let activity = item.get_text("activity")?;
    let known = [
        "binding",
        "idle",
        "attaching",
        "committing",
        "closing",
        "uncertain",
        "failed",
        "local_failure",
    ];
    if !known.contains(&activity) {
        return None;
    }
    let Some(SdkValue::Bool(mounted)) = item.get("mounted") else {
        return None;
    };
    let broken = match item.get("broken") {
        None | Some(SdkValue::Null) => None,
        Some(SdkValue::Text(cause)) => Some(cause.clone()),
        Some(_) => return None,
    };
    Some(Row {
        id: id.to_owned(),
        activity: activity.to_owned(),
        mounted: *mounted,
        broken,
    })
}
