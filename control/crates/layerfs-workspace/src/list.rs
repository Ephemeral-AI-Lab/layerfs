//! `workspace.list` (call surface 2.0): every mounted Workspace, or one
//! Sandbox's, from Workspace records alone; it asks no daemon. A Sandbox on
//! `native` keeps its Workspace records in the home
//! (`sandbox/<name>/workspace/<id>.json`); every other Sandbox's are kept
//! by its machine's worker, asked once per ready machine with the names of
//! that machine's Sandboxes ([`OP`], [`in_worker`]). A machine that is not
//! ready is not contacted: its Sandboxes are named in `not_listed` with
//! `blocked_by`, as is a Sandbox that is not ready itself (with `--project`
//! or `--by`, only one that may hold a Workspace they select: not one
//! whose records, kept in the home, all belong to others); a worker that
//! does not answer names them with `reason` (`timeout`, `busy`, `lost`, or
//! `refused` with its refusal in `message`). Rows are ordered by Sandbox,
//! then name, and paged by cursor: a cursor carries the `--sandbox` filter
//! and the last row's place.
mod index;

use index::Projected;
use layerfs_home::disk::paths;
use layerfs_home::json;
use layerfs_home::reply::outcome::{refused, Outcome};
use layerfs_home::reply::state::State;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_sandbox::record::discovery;
use layerfs_sandbox::record::{sandboxes, SandboxRecord};
use layerfs_store::admin::route::executor::{self, Executor};
use std::collections::BTreeMap;
use std::path::Path;

type Result<T> = std::result::Result<T, SdkRefusal>;

/// The worker operation that lists the Workspace records of named Sandboxes.
pub const OP: &str = "workspace.list";
/// Rows in a page when the caller names no limit.
const DEFAULT_LIMIT: i64 = 100;
/// The most rows in one page.
const MAX_LIMIT: i64 = 1000;
/// A page ends early, with a cursor, past this many bytes of rows.
const PAGE_BYTES: usize = 65536;
/// What a cursor of this call says it is for.
const CURSOR_FOR: &str = "workspace.list";

/// `workspace.list({ sandbox, project, by, limit, cursor })`.
#[derive(Clone, Debug, Default)]
pub struct ListRequest {
    /// Only this Sandbox's Workspaces.
    pub sandbox: Option<String>,
    /// Only Workspaces of this project, `<store>/<project>`.
    pub project: Option<String>,
    /// Only Workspaces these callers mounted, comma-separated: the whole
    /// caller, or a prefix ending in `_` which also matches the bare name.
    pub by: Option<String>,
    /// The most rows in one page, 1 to 1000.
    pub limit: Option<i64>,
    /// The `next_cursor` of the page before.
    pub cursor: Option<String>,
}

/// The rows `--project` and `--by` select, filtered before the page budget
/// at each record owner.
struct Select<'a> {
    project: Option<&'a str>,
    by: Option<&'a str>,
}

impl Select<'_> {
    fn record(&self, record: &Projected) -> bool {
        if let Some(project) = self.project {
            if record.qualified.as_deref() != Some(project) {
                return false;
            }
        }
        if let Some(by) = self.by {
            if !layerfs_home::log::calls::by_matches(by, record.caller.as_deref()) {
                return false;
            }
        }
        true
    }

    /// Whether `--project` or `--by` was given.
    fn filters(&self) -> bool {
        self.project.is_some() || self.by.is_some()
    }

    /// The same test on a row's value form, as a worker of an earlier
    /// build sends it (no `caller` key: its rows match no `--by`).
    fn value(&self, value: &SdkValue) -> bool {
        if let Some(project) = self.project {
            if value.get_text("project") != Some(project) {
                return false;
            }
        }
        if let Some(by) = self.by {
            if !layerfs_home::log::calls::by_matches(by, value.get_text("caller")) {
                return false;
            }
        }
        true
    }
}

/// One Workspace row: its Sandbox, name, value and the value's printed
/// bytes, the page budget it costs.
struct Row {
    sandbox: String,
    name: String,
    item: SdkValue,
    bytes: usize,
}

impl Row {
    fn new(sandbox: &str, name: &str, item: SdkValue) -> Self {
        Self {
            sandbox: sandbox.to_owned(),
            name: name.to_owned(),
            bytes: json::print(&item).len(),
            item,
        }
    }

    /// The row of Workspace record `record` of Sandbox `sandbox`, in Sandbox
    /// folder `dir`. A record from before every Workspace had a name is
    /// ordered by its path ([`Projected::key`]) and shown by its id, the
    /// handle its unmount takes (`<sandbox>:<id>`).
    fn of(sandbox: &str, dir: &Path, record: &Projected) -> Self {
        let name = record.key();
        let id = record.id.as_deref();
        let handle = record.name.as_deref().or(id).unwrap_or(name);
        let (running, commands) = commands(dir, id);
        let mounted = record.created.map_or(SdkValue::Null, |ms| {
            SdkValue::Text(layerfs_home::reply::time::iso(ms))
        });
        let item = SdkValue::map([
            ("workspace", SdkValue::Text(format!("{sandbox}:{handle}"))),
            ("branch", SdkValue::opt_text(record.branch.as_deref())),
            ("sandbox", SdkValue::text(sandbox)),
            ("project", SdkValue::opt_text(record.qualified.as_deref())),
            ("path", SdkValue::opt_text(record.path.as_deref())),
            ("mounted_at", mounted),
            ("caller", SdkValue::opt_text(record.caller.as_deref())),
            ("running", running),
            ("commands", commands),
            ("id", SdkValue::opt_text(id)),
        ]);
        Self::new(sandbox, name, item)
    }

    fn place(&self) -> (&str, &str) {
        (&self.sandbox, &self.name)
    }
}

/// A source contributes its ordered prefix and whether it saw another row.
/// The same byte accounting is used in the record owner and in the caller.
struct Page {
    limit: usize,
    bytes: usize,
    rows: Vec<Row>,
    more: bool,
}

impl Page {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            bytes: 0,
            rows: Vec::new(),
            more: false,
        }
    }

    /// Whether the page takes no more rows: the next one only shows there
    /// is another page.
    fn at_capacity(&self) -> bool {
        self.rows.len() == self.limit || self.bytes > PAGE_BYTES
    }

    fn push(&mut self, row: Row) -> bool {
        if self.at_capacity() {
            self.more = true;
            return false;
        }
        self.bytes += row.bytes;
        self.rows.push(row);
        true
    }

    fn sandbox(
        &mut self,
        name: &str,
        dir: &Path,
        after: Option<&(String, String)>,
        select: &Select<'_>,
    ) -> Result<()> {
        if self.more || after.is_some_and(|(at, _)| name < at.as_str()) {
            return Ok(());
        }
        let key = after
            .filter(|(at, _)| at == name)
            .map(|(_, key)| key.as_str());
        let remaining = match self.at_capacity() {
            true => 1,
            false => self.limit - self.rows.len() + 1,
        };
        let room = PAGE_BYTES - self.bytes.min(PAGE_BYTES);
        let filtered = |record: &Projected| select.record(record);
        // a record past a full page only shows there is another: no row is
        // built and no command record read for it
        index::visit(dir, (key, remaining, room), &filtered, |record| {
            if self.at_capacity() {
                self.more = true;
                return false;
            }
            self.push(Row::of(name, dir, &record))
        })
    }

    /// Merges `other`, a worker's rows, into this page's: both are in page
    /// order (a worker of an earlier build may send its rows unordered).
    fn merge(&mut self, mut other: Vec<Row>, more: bool) {
        if !other.is_sorted_by(|a, b| a.place() <= b.place()) {
            other.sort_unstable_by(|a, b| a.place().cmp(&b.place()));
        }
        let mut mine = std::mem::take(&mut self.rows).into_iter().peekable();
        let mut other = other.into_iter().peekable();
        self.bytes = 0;
        self.more |= more;
        loop {
            let row = match (mine.peek(), other.peek()) {
                (Some(a), Some(b)) if b.place() < a.place() => other.next(),
                (Some(_), _) => mine.next(),
                (None, _) => other.next(),
            };
            if !row.is_some_and(|row| self.push(row)) {
                break;
            }
        }
    }
}

/// The records a Sandbox folder `dir` holds, each `{ name, id, project,
/// branch, path, created, caller, running, commands }`.
fn records_in(dir: &Path) -> Result<Vec<SdkValue>> {
    let found = discovery::workspaces(dir)?;
    Ok((found.iter())
        .map(|(_, record)| {
            let (running, commands) = commands(dir, record.id());
            SdkValue::map([
                ("name", SdkValue::opt_text(record.name())),
                ("id", SdkValue::opt_text(record.id())),
                ("project", SdkValue::opt_text(record.qualified())),
                ("branch", SdkValue::opt_text(record.branch())),
                ("path", SdkValue::opt_text(record.path())),
                (
                    "created",
                    record.created().map_or(SdkValue::Null, SdkValue::Int),
                ),
                ("caller", SdkValue::opt_text(record.caller())),
                ("running", running),
                ("commands", commands),
            ])
        })
        .collect())
}

/// The `running` and `commands` of Workspace `id`, from its own command
/// records in Sandbox folder `dir`: both null (unknown) when they could not
/// be read, as in `sandbox.get`.
fn commands(dir: &Path, id: Option<&str>) -> (SdkValue, SdkValue) {
    let live = match id {
        Some(id) => layerfs_sandbox::record::exec::running(dir, Some(id)),
        None => Some(Vec::new()),
    };
    let Some(live) = live else {
        return (SdkValue::Null, SdkValue::Null);
    };
    let running = (live.iter())
        .map(|command| SdkValue::text(&command.id))
        .collect();
    let commands = (live.into_iter())
        .map(|command| {
            SdkValue::map([
                ("exec", SdkValue::Text(command.id)),
                (
                    "started_at",
                    SdkValue::text(layerfs_home::reply::time::iso(command.started)),
                ),
                ("program", SdkValue::opt_text(command.program)),
                ("tag", SdkValue::opt_text(command.tag)),
                ("caller", SdkValue::opt_text(command.caller)),
            ])
        })
        .collect();
    (SdkValue::List(running), SdkValue::List(commands))
}

/// Answers an ordered group of Sandboxes from this worker's records. A paged
/// request carries the exclusive cursor and row budget; an earlier caller
/// that sends only Sandbox names receives the original grouped record reply.
pub fn in_worker(root: &Path, args: &SdkValue) -> Outcome {
    let names = match args.get("sandboxes") {
        Some(SdkValue::List(names)) => names.clone(),
        _ => {
            return Err(refused(
                "InvalidInput",
                "workspace.list names its Sandboxes",
            ))
        }
    };
    // A worker paired with an earlier caller keeps its original reply shape.
    if let Some(limit) = args.get_int("limit") {
        if !(1..=MAX_LIMIT).contains(&limit) {
            return Err(refused(
                "InvalidInput",
                "workspace.list: invalid worker page limit",
            ));
        }
        let mut page = Page::new(limit as usize);
        let after = match (args.get_text("after_sandbox"), args.get_text("after_name")) {
            (Some(s), Some(n)) => Some((s.to_owned(), n.to_owned())),
            (None, None) => None,
            _ => {
                return Err(refused(
                    "InvalidInput",
                    "workspace.list: incomplete worker cursor",
                ))
            }
        };
        let select = Select {
            project: args.get_text("project"),
            by: args.get_text("by"),
        };
        // The caller groups its globally sorted Sandbox inventory by machine.
        for name in names {
            let SdkValue::Text(name) = name else { continue };
            let checked = layerfs_home::names::SandboxName::parse(&name)?;
            page.sandbox(
                &name,
                &paths::sandbox_dir(root, &checked),
                after.as_ref(),
                &select,
            )?;
            if page.more {
                break;
            }
        }
        return Ok(SdkValue::map([
            (
                "items",
                SdkValue::List(page.rows.into_iter().map(|row| row.item).collect()),
            ),
            ("more", SdkValue::Bool(page.more)),
        ]));
    }
    let mut answered = Vec::new();
    for name in names {
        let SdkValue::Text(name) = name else { continue };
        let name = layerfs_home::names::SandboxName::parse(&name)?;
        let dir = paths::sandbox_dir(root, &name);
        answered.push(SdkValue::map([
            ("sandbox", SdkValue::text(name.as_str())),
            ("workspaces", SdkValue::List(records_in(&dir)?)),
        ]));
    }
    Ok(SdkValue::map([("sandboxes", SdkValue::List(answered))]))
}

/// Whether Sandbox `record`, which is not ready, may hold a Workspace
/// `select` takes: false only when its Workspace records are kept in the
/// home (a Sandbox on this host), were read, and none
/// matches. A worker keeps the others' records, and a Sandbox that is not
/// ready is not asked, so those may.
fn may_hold(home: &Path, record: &SandboxRecord, select: &Select<'_>) -> bool {
    let local = matches!(
        executor::on_machine_read(home, record.machine()),
        Ok(Executor::Local)
    );
    if !local {
        return true;
    }
    match discovery::workspaces(&record.dir(home)) {
        Ok(found) => found
            .iter()
            .any(|(_, kept)| select.record(&Projected::of(kept))),
        Err(_) => true,
    }
}

/// One `not_listed` entry: `{ sandbox, blocked_by, reason, message }`.
fn not_listed(
    sandbox: &str,
    by: Option<SdkValue>,
    reason: Option<&str>,
    message: String,
) -> SdkValue {
    SdkValue::map([
        ("sandbox", SdkValue::text(sandbox)),
        ("blocked_by", by.unwrap_or_default()),
        ("reason", SdkValue::opt_text(reason)),
        ("message", SdkValue::Text(message)),
    ])
}

/// The cursor after row `(sandbox, name)` of a call with these filters.
fn cursor(filters: &Filters<'_>, last: &Row) -> String {
    let mut fields = vec![
        ("for".to_owned(), SdkValue::text(CURSOR_FOR)),
        (
            "after".to_owned(),
            SdkValue::List(vec![
                SdkValue::text(&last.sandbox),
                SdkValue::text(&last.name),
            ]),
        ),
    ];
    fields.extend(
        filters
            .sandbox
            .map(|sandbox| ("sandbox".to_owned(), SdkValue::text(sandbox))),
    );
    fields.extend(
        filters
            .project
            .map(|project| ("project".to_owned(), SdkValue::text(project))),
    );
    fields.extend(filters.by.map(|by| ("by".to_owned(), SdkValue::text(by))));
    json::base64(json::print(&SdkValue::Map(fields)).as_bytes())
        .trim_end_matches('=')
        .to_owned()
}

/// The filters a cursor carries and the call was given: `--sandbox`,
/// `--project` and `--by`. A filter left off continues as the cursor
/// carries it; one given again must be the same.
#[derive(Clone, Copy, Debug, Default)]
struct Filters<'a> {
    sandbox: Option<&'a str>,
    project: Option<&'a str>,
    by: Option<&'a str>,
}

/// A cursor's place, `(sandbox, workspace-name)`, and the filters it carries,
/// `(sandbox, project, by)`.
type CursorPlace = (String, String);
type CarriedFilters = (Option<String>, Option<String>, Option<String>);

/// The place `text` names and the filters it carries; refused
/// `InvalidInput` when it is no cursor of this call or a filter given
/// differs from the one it carries.
fn resume(text: &str, given: &Filters<'_>) -> Result<(CursorPlace, CarriedFilters)> {
    let wrong = || {
        refused(
            "InvalidInput",
            "workspace.list: `cursor` is not the `next_cursor` of a workspace.list page",
        )
    };
    let padded = format!("{text}{}", "=".repeat((4 - text.len() % 4) % 4));
    let made = json::unbase64(&padded)
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .and_then(|text| json::parse(&text).ok())
        .filter(|value| value.get_text("for") == Some(CURSOR_FOR))
        .ok_or_else(wrong)?;
    let carried = |name: &str| made.get_text(name).map(str::to_owned);
    let (sandbox, project, by) = (carried("sandbox"), carried("project"), carried("by"));
    for (name, carried) in [("sandbox", &sandbox), ("project", &project), ("by", &by)] {
        let given = match name {
            "sandbox" => given.sandbox,
            "project" => given.project,
            _ => given.by,
        };
        if given.is_some() && given != carried.as_deref() {
            return Err(refused(
                "InvalidInput",
                format!("workspace.list: the cursor was made with another --{name}"),
            ));
        }
    }
    let place = match made.get("after") {
        Some(SdkValue::List(pair)) => match pair.as_slice() {
            [SdkValue::Text(sandbox), SdkValue::Text(name)] => (sandbox.clone(), name.clone()),
            _ => return Err(wrong()),
        },
        _ => return Err(wrong()),
    };
    Ok((place, (sandbox, project, by)))
}

/// `workspace.list`: `{ items, next_cursor, not_listed }`.
pub fn list(home: &Path, request: &ListRequest) -> Outcome {
    let limit = request.limit.unwrap_or(DEFAULT_LIMIT);
    if !(1..=MAX_LIMIT).contains(&limit) {
        return Err(refused(
            "InvalidInput",
            format!("workspace.list: `limit` is 1 to {MAX_LIMIT}"),
        ));
    }
    let by = match request.by.as_deref() {
        Some(by) => Some(layerfs_home::log::calls::checked_by(by)?),
        None => None,
    };
    let given = Filters {
        sandbox: request.sandbox.as_deref(),
        project: request.project.as_deref(),
        by: by.as_deref(),
    };
    let (after, carried) = match request.cursor.as_deref() {
        Some(text) => {
            let (place, carried) = resume(text, &given)?;
            (Some(place), carried)
        }
        None => (
            None,
            (request.sandbox.clone(), request.project.clone(), by.clone()),
        ),
    };
    let filters = Filters {
        sandbox: carried.0.as_deref(),
        project: carried.1.as_deref(),
        by: carried.2.as_deref(),
    };
    let select = Select {
        project: filters.project,
        by: filters.by,
    };
    let filter = filters.sandbox.map(str::to_owned);
    let mut records = match &filter {
        Some(name) => vec![layerfs_sandbox::family::sandbox_of(home, name)?],
        None => sandboxes(home)?,
    };
    records.sort_by(|a, b| a.name().cmp(b.name()));
    records.retain(|record| {
        after
            .as_ref()
            .is_none_or(|(sandbox, _)| record.name() >= sandbox.as_str())
    });
    let mut page = Page::new(limit as usize);
    let mut skipped: Vec<(String, SdkValue)> = Vec::new();
    // the Sandboxes each ready machine's worker is asked for
    let mut asked: BTreeMap<String, Vec<&SandboxRecord>> = BTreeMap::new();
    for record in &records {
        let (name, machine) = (record.name(), record.machine());
        let blocked = layerfs_sandbox::status::state::machine_state(home, machine)?
            .blocks("machine", machine)
            .or_else(|| record.status(&State::Ready).blocks("sandbox", name));
        if let Some(State::Blocked(by)) = blocked {
            // a list filtered by project or caller names a Sandbox it
            // cannot read only when it may hold a Workspace the filter
            // selects: another caller's lost Sandbox is not this list's
            if select.filters() && !may_hold(home, record, &select) {
                continue;
            }
            let message = format!("{} {} is {}", by.thing, by.handle, by.reason);
            skipped.push((
                name.to_owned(),
                not_listed(name, Some(by.to_sdk()), None, message),
            ));
            continue;
        }
        let local = matches!(
            executor::on_machine_read(home, machine),
            Ok(Executor::Local)
        );
        if local {
            page.sandbox(name, &record.dir(home), after.as_ref(), &select)?;
        } else {
            asked.entry(machine.to_owned()).or_default().push(record);
        }
    }
    for (machine, held) in asked {
        let names = held
            .iter()
            .map(|record| SdkValue::text(record.name()))
            .collect();
        let mut fields = vec![
            ("sandboxes".to_owned(), SdkValue::List(names)),
            ("limit".to_owned(), SdkValue::Int(limit)),
        ];
        if let Some((sandbox, name)) = &after {
            fields.push(("after_sandbox".to_owned(), SdkValue::text(sandbox)));
            fields.push(("after_name".to_owned(), SdkValue::text(name)));
        }
        fields.extend(
            filters
                .project
                .map(|project| ("project".to_owned(), SdkValue::text(project))),
        );
        fields.extend(filters.by.map(|by| ("by".to_owned(), SdkValue::text(by))));
        let args = SdkValue::Map(fields);
        let answer = match executor::on_machine_read(home, &machine) {
            Ok(Executor::Worker(mut worker)) => {
                worker.read_observed(OP, args, executor::read_budget())
            }
            Ok(Executor::Local) => Err(executor::ReadFailure::route(refused(
                "Failed",
                "the machine runs here",
            ))),
            Err(refusal) => Err(executor::ReadFailure::route(refusal)),
        };
        let answer = match answer {
            Ok(answer) => answer,
            Err(failure) => {
                let reason = failure.reason();
                for record in held {
                    let entry = not_listed(
                        record.name(),
                        None,
                        Some(reason),
                        failure.refusal.message.clone(),
                    );
                    skipped.push((record.name().to_owned(), entry));
                }
                continue;
            }
        };
        let owns = |name: &str| held.binary_search_by(|r| r.name().cmp(name)).is_ok();
        let mut rows = Vec::new();
        if let Some(SdkValue::List(items)) = answer.get("items") {
            for item in items {
                let sandbox = item.get_text("sandbox").unwrap_or("");
                if !owns(sandbox) {
                    continue;
                }
                let name = item
                    .get_text("workspace")
                    .and_then(|w| w.strip_prefix(sandbox))
                    .and_then(|suffix| suffix.strip_prefix(':'))
                    .ok_or_else(|| {
                        refused("Failed", "workspace.list: missing worker row handle")
                    })?;
                rows.push(Row::new(sandbox, name, item.clone()));
            }
        }
        rows.retain(|r| {
            after
                .as_ref()
                .is_none_or(|(s, n)| r.place() > (s.as_str(), n.as_str()))
        });
        rows.retain(|r| select.value(&r.item));
        page.merge(rows, answer.get("more") == Some(&SdkValue::Bool(true)));
    }
    let Page {
        rows: page, more, ..
    } = page;
    let next = match (more, page.last()) {
        (true, Some(last)) => SdkValue::Text(cursor(&filters, last)),
        _ => SdkValue::Null,
    };
    // the Sandboxes this page reaches: all of them once it is the last
    let reached = |sandbox: &str| match (more, page.last()) {
        (true, Some(last)) => sandbox <= last.sandbox.as_str(),
        _ => true,
    };
    let skipped = (skipped.into_iter())
        .filter(|(sandbox, _)| reached(sandbox))
        .filter(|(sandbox, _)| {
            after
                .as_ref()
                .is_none_or(|(at, _)| sandbox.as_str() >= at.as_str())
        })
        .map(|(_, entry)| entry)
        .collect();
    Ok(SdkValue::map([
        (
            "items",
            SdkValue::List(page.into_iter().map(|row| row.item).collect()),
        ),
        ("next_cursor", next),
        ("not_listed", SdkValue::List(skipped)),
    ]))
}
