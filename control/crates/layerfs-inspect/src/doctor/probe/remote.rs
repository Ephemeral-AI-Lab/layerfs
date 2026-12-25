//! `doctor.sandbox`, both sides (layerfs-project#227 §2.2, from
//! `sandbox/remote.rs` and `worker_diagnose` in `sandbox/doctor.rs`). A
//! Sandbox whose calls run in a worker (docker, Lima, Apple Container) is
//! probed inside that worker by one request with a deadline: the Sandbox,
//! its daemons and their Workspaces (from the
//! worker root's records, and those a daemon lists that no record names),
//! with the Sandbox, daemon and Workspace probes run there from the
//! worker's own root. Its answer is their node verdicts. Its daemons are
//! the Stores the caller's home records for it (`stores`: the worker's
//! record names none, the home alone writing `daemons`) with those whose
//! folder the worker's Sandbox folder holds (`daemon/<store>/`); one the
//! worker has no folder of is `daemon.ended` (`daemon.rs`), never lost.
//!
//! - A Sandbox whose calls run here (`host`/`native`, or behind its saved
//!   forward) is not asked of a worker: [`remote`] is None.
//! - A daemon or Workspace probed on its own (a doctor's root, or a
//!   dependency the walk probes alone) is asked of the worker by one request
//!   scoped to it (`node: <id>`), within its own budget ([`node`]); the
//!   daemon and Workspace probes do so themselves.
//! - A machine with no worker record, a worker that refuses the saved
//!   secret or a worker of another build: the Sandbox is `not_checked`,
//!   `blocked_by` its worker.
//! - A node the worker did not reach before its deadline comes back
//!   `not_checked`, reason `timeout`; a worker that does not answer in time
//!   is the Sandbox's `timeout`; an answer that cannot be read is `lost`.
//!
//! The wire form ([`encode`], [`decode`]) is a list, in tree order (the
//! Sandbox, then each daemon followed by its Workspaces), of
//! `{ <kind>: <name>, id, fields: { .. }, depends: [<id>], status, check,
//! message, evidence, no_fix_reason, blocked_by, reason }`, each of the
//! last six only when the verdict has it. The node's own fields are kept
//! under `fields` because they carry `state` with its companions (`reason`,
//! `blocked_by`), which would collide with the verdict's. No remedy
//! travels: none is proven for these three kinds (an answer carrying one
//! does not decode).
use super::{budget, daemon, sandbox, workspace, Options, Probe};
use crate::doctor::verdict::{Blocked, Reason, Status, Verdict};
use crate::node::kind::{Id, Kind};
use crate::node::Node;
use layerfs_home::reply::outcome::{refused, Outcome};
use layerfs_machine::route::{diagnostic_connect, DiagnosticOperation, Endpoint};
use layerfs_protocol::sdk::SdkValue;
use layerfs_sandbox::record::SandboxRecord;
use std::path::Path;
use std::time::{Duration, Instant};

/// How long the worker has for one Sandbox's subtree: the Sandbox's
/// budget, then its daemons (in parallel) and each daemon's list.
pub const WINDOW: Duration = Duration::from_secs(12);
/// What the caller adds to [`WINDOW`] for connecting and the answer's way
/// back.
pub const MARGIN: Duration = Duration::from_secs(2);
/// The most nodes one answer may hold (a Sandbox, up to 64 daemons, 256
/// Workspaces each, and those listed without a record).
pub const MOST: usize = 1 + 64 * 257;

/// For a Sandbox node whose calls run in a worker: its own verdict and
/// those of its daemons and Workspaces, each with its node, in tree order.
/// None when the Sandbox's calls run in this process (`host`, `native`, a
/// forwarded one) or its record cannot be read (its probe says so).
pub fn remote(probe: &Probe<'_>) -> Option<Result<Vec<(Node, Verdict)>, Reason>> {
    if probe.node.id.kind != Kind::Sandbox {
        return None;
    }
    let machine = match placed(probe.home, &probe.node.id.name)? {
        Ok(machine) => machine,
        Err(reason) => return Some(Err(reason)),
    };
    if probe.cancelled() {
        return Some(Err(Reason::Cancelled));
    }
    let name = &probe.node.id.name;
    let deadline = Instant::now() + WINDOW;
    let asked = match request(probe.home, &machine, name, None, deadline) {
        Ok(Asked::Answer(answer)) => answer,
        Ok(Asked::Blocked(by)) => {
            return Some(Ok(vec![(probe.node.clone(), Verdict::blocked(by))]))
        }
        Err(reason) => return Some(Err(reason)),
    };
    let Ok(mut nodes) = decode(name, &asked) else {
        return Some(Err(Reason::Lost));
    };
    // the caller's node, as its records describe it, keeps the Sandbox's
    // verdict
    nodes[0].0 = probe.node.clone();
    Some(Ok(nodes))
}

/// For a daemon or Workspace node of a Sandbox whose calls run in a worker
/// (when it is a doctor's root, or a dependency the walk probes on its
/// own): its verdict from one `doctor.sandbox` request scoped to it, with
/// its own budget as the worker's deadline. None when the Sandbox's calls
/// run here (its probe runs here) or its record cannot be read.
pub fn node(probe: &Probe<'_>) -> Option<Verdict> {
    let id = &probe.node.id;
    if !matches!(id.kind, Kind::Daemon | Kind::Workspace) {
        return None;
    }
    let (sandbox, _) = id.parts()?;
    let machine = match placed(probe.home, sandbox)? {
        Ok(machine) => machine,
        Err(reason) => return Some(Verdict::unchecked(reason, None)),
    };
    if probe.cancelled() {
        return Some(Verdict::unchecked(Reason::Cancelled, None));
    }
    match request(probe.home, &machine, sandbox, Some(id), probe.deadline) {
        Ok(Asked::Blocked(by)) => Some(Verdict::blocked(by)),
        Ok(Asked::Answer(answer)) => Some(match decode_node(id, &answer) {
            Ok(verdict) => verdict,
            Err(_) => Verdict::unchecked(Reason::Lost, None),
        }),
        Err(reason) => Some(Verdict::unchecked(reason, None)),
    }
}

/// The machine whose worker runs Sandbox `sandbox`'s calls; None when they
/// run here (`host`, `native`, behind its saved forward) or its record
/// cannot be read; `lost` when its machine's placement cannot be told.
fn placed(home: &Path, sandbox: &str) -> Option<Result<String, Reason>> {
    let record = SandboxRecord::read(home, sandbox).ok()??;
    if record.daemon().and_then(|d| d.forward()).is_some() {
        return None;
    }
    let machine = record.machine();
    match layerfs_machine::runs_here(home, machine) {
        Ok(true) => None,
        Ok(false) => Some(Ok(machine.to_owned())),
        Err(_) => Some(Err(Reason::Lost)),
    }
}

/// What a worker request came to.
enum Asked {
    /// Its answer.
    Answer(SdkValue),
    /// Nothing was sent: no worker record, a refused secret, or a worker
    /// of another build (§2.2).
    Blocked(Blocked),
}

/// One `doctor.sandbox` request to machine `machine`'s worker for Sandbox
/// `sandbox` (scoped to `scope` when given), which has until `deadline`;
/// the caller waits [`MARGIN`] more.
fn request(
    home: &Path,
    machine: &str,
    sandbox: &str,
    scope: Option<&Id>,
    deadline: Instant,
) -> Result<Asked, Reason> {
    let worker_blocked = || {
        Ok(Asked::Blocked(Blocked {
            by: Id::new(Kind::Worker, machine),
            status: Status::Error,
        }))
    };
    let endpoint = match layerfs_home::secret::keys::worker_secret(home, machine) {
        Ok(Some(saved)) => Endpoint {
            address: saved.address,
            secret: saved.secret,
        },
        _ => return worker_blocked(),
    };
    let window = deadline.saturating_duration_since(Instant::now());
    if window.is_zero() {
        return Err(Reason::Timeout);
    }
    let waited = deadline + MARGIN;
    let late = || match Instant::now() >= waited {
        true => Reason::Timeout,
        false => Reason::Lost,
    };
    let worker = match diagnostic_connect(&endpoint, waited) {
        Ok(worker) => worker,
        Err(refusal) if refusal.code == "Denied" => return worker_blocked(),
        Err(refusal) if refusal.code == "Timeout" => return Err(Reason::Timeout),
        Err(_) => return Err(late()),
    };
    // a worker of another build is sent nothing (§2.2)
    if worker.hello.expected().is_some() {
        return worker_blocked();
    }
    let millis = i64::try_from(window.as_millis()).unwrap_or(i64::MAX).max(1);
    let mut args = vec![
        ("name", SdkValue::text(sandbox)),
        ("timeout_ms", SdkValue::Int(millis)),
    ];
    if let Some(id) = scope {
        args.push(("node", SdkValue::text(id.to_string())));
    }
    // the Stores this home records daemons of: the worker's record names
    // none
    let stores = SandboxRecord::read(home, sandbox).ok().flatten();
    let stores = stores.as_ref().map_or_else(Vec::new, SandboxRecord::stores);
    args.push((
        "stores",
        SdkValue::List(stores.iter().map(SdkValue::text).collect()),
    ));
    let args = SdkValue::Map((args.into_iter()).map(|(k, v)| (k.to_owned(), v)).collect());
    let answer = worker
        .diagnose(DiagnosticOperation::Sandbox, args, &mut |_| Ok(()))
        .map_err(|_| late())?;
    Ok(Asked::Answer(answer))
}

/// The worker's side of `doctor.sandbox` `{ name, timeout_ms, node?,
/// stores? }`, from its fixed root `root`: the node verdicts of Sandbox
/// `name`'s subtree (its daemons those of `stores`, each a Store name, and
/// those its folder records), or of its one daemon or Workspace `node`,
/// [`encode`]d. No Store route, lease or caller-controlled path.
pub fn in_worker(root: &Path, args: SdkValue) -> Outcome {
    let name = (args.get_text("name"))
        .ok_or_else(|| refused("InvalidInput", "sandbox diagnostic name"))?;
    layerfs_home::names::SandboxName::parse(name)?;
    let millis = (args.get_int("timeout_ms"))
        .filter(|n| *n > 0)
        .ok_or_else(|| refused("InvalidInput", "sandbox diagnostic timeout"))?;
    let deadline = Instant::now() + Duration::from_millis(millis.unsigned_abs());
    let mut stores = Vec::new();
    match args.get("stores") {
        None | Some(SdkValue::Null) => {}
        Some(SdkValue::List(items)) => {
            for item in items {
                let SdkValue::Text(store) = item else {
                    return Err(refused("InvalidInput", "sandbox diagnostic stores"));
                };
                layerfs_home::names::StoreName::parse(store)?;
                stores.push(store.to_owned());
            }
        }
        Some(_) => return Err(refused("InvalidInput", "sandbox diagnostic stores")),
    }
    let Some(scope) = args.get_text("node") else {
        return Ok(encode(&subtree_of(root, name, &stores, deadline)));
    };
    let id = (Id::parse(scope))
        .filter(|id| id.parts().is_some_and(|(on, _)| on == name))
        .ok_or_else(|| refused("InvalidInput", "sandbox diagnostic node"))?;
    let run: super::ProbeFn = match id.kind {
        Kind::Daemon => daemon::in_worker,
        Kind::Workspace => workspace::local,
        _ => return Err(refused("InvalidInput", "sandbox diagnostic node")),
    };
    let node = Node::new(id);
    let verdict = probed(root, &node, deadline, run);
    Ok(encode(&[(node, verdict)]))
}

/// The probe of `node` under `home`, within its kind's budget and
/// `deadline`; `timeout` once `deadline` has passed.
fn probed(home: &Path, node: &Node, deadline: Instant, run: super::ProbeFn) -> Verdict {
    let start = Instant::now();
    if start >= deadline {
        return Verdict::unchecked(Reason::Timeout, None);
    }
    let options = Options::default();
    run(&Probe {
        home,
        node,
        options: &options,
        deadline: (start + budget(node.id.kind)).min(deadline),
    })
}

/// The local daemon and its Workspace verdicts from the same session.
pub(crate) fn local_daemon(probe: &Probe<'_>) -> Option<Vec<(Node, Verdict)>> {
    let (sandbox, store) = probe.node.id.parts()?;
    if placed(probe.home, sandbox).is_some() {
        return None;
    }
    let recorded = workspace::recorded(&workspace::folder(probe.home, sandbox));
    Some(daemon_subtree(
        probe.home,
        (sandbox, store),
        None,
        &recorded,
        probe.deadline,
        true,
    ))
}

/// Sandbox `name`'s subtree under its worker's root `home`, probed by
/// `deadline`, in tree order.
pub fn subtree(home: &Path, name: &str, deadline: Instant) -> Vec<(Node, Verdict)> {
    subtree_of(home, name, &[], deadline)
}

/// [`subtree`], its daemons those of `stores` (the caller's home records
/// them), of its record and of its folder's `daemon/<store>/` folders.
pub fn subtree_of(
    home: &Path,
    name: &str,
    stores: &[String],
    deadline: Instant,
) -> Vec<(Node, Verdict)> {
    let record = SandboxRecord::read(home, name).ok().flatten();
    let mut top = Node::new(Id::new(Kind::Sandbox, name));
    if let Some(record) = &record {
        top.fields
            .push(("machine".to_owned(), SdkValue::text(record.machine())));
        top.depends.push(Id::new(Kind::Machine, record.machine()));
    }
    let verdict = probed(home, &top, deadline, sandbox::in_worker);
    let mut stores = stores.to_vec();
    if let Some(record) = &record {
        stores.extend(record.stores());
        let folder = record.dir(home);
        stores
            .extend(layerfs_sandbox::record::discovery::daemon_stores(&folder).unwrap_or_default());
    }
    stores.sort();
    stores.dedup();
    let gate = (verdict.status.blocks()).then(|| Blocked {
        by: top.id.clone(),
        status: verdict.status,
    });
    let mut nodes = vec![(top, verdict)];
    let recorded = workspace::recorded(&workspace::folder(home, name));
    let daemons: Vec<Vec<(Node, Verdict)>> = std::thread::scope(|scope| {
        let runs: Vec<_> = (stores.iter())
            .map(|store| {
                let (gate, recorded) = (gate.clone(), &recorded);
                // a thread the OS refused starts no probe of that daemon
                std::thread::Builder::new()
                    .name("layerfs-doctor-daemon".into())
                    .spawn_scoped(scope, move || {
                        daemon_subtree(home, (name, store), gate, recorded, deadline, false)
                    })
                    .ok()
            })
            .collect();
        (runs.into_iter())
            .zip(&stores)
            .map(|(run, store)| {
                let id = || Id::new(Kind::Daemon, format!("{name}/{store}"));
                match run {
                    // a probe thread that panicked answers nothing: its
                    // daemon is lost, not ok
                    Some(run) => run.join().unwrap_or_else(|_| {
                        vec![(Node::new(id()), Verdict::unchecked(Reason::Lost, None))]
                    }),
                    None => vec![(Node::new(id()), Verdict::unchecked(Reason::Busy, None))],
                }
            })
            .collect()
    });
    nodes.extend(daemons.into_iter().flatten());
    nodes
}

/// Daemon `<sandbox>/<store>` and its Workspaces: blocked by `gate` when
/// its Sandbox blocks it (its Workspaces are then not listed), else probed,
/// and its Workspaces judged from one list of it.
fn daemon_subtree(
    home: &Path,
    (sandbox, store): (&str, &str),
    gate: Option<Blocked>,
    recorded: &Result<Vec<workspace::Recorded>, String>,
    deadline: Instant,
    emit_remedy: bool,
) -> Vec<(Node, Verdict)> {
    let mut node = Node::new(Id::new(Kind::Daemon, format!("{sandbox}/{store}")));
    node.fields = vec![
        ("sandbox".to_owned(), SdkValue::text(sandbox)),
        ("store".to_owned(), SdkValue::text(store)),
    ];
    node.depends.push(Id::new(Kind::Sandbox, sandbox));
    if let Some(by) = gate {
        return vec![(node, Verdict::blocked(by))];
    }
    let start = Instant::now();
    let (verdict, session) = match start >= deadline {
        true => (Verdict::unchecked(Reason::Timeout, None), None),
        false => daemon::check_with(
            &Probe {
                home,
                node: &node,
                options: &Options::default(),
                deadline: (start + budget(Kind::Daemon)).min(deadline),
            },
            emit_remedy,
        ),
    };
    let gate = (verdict.blocks(Kind::Workspace)).then(|| Blocked {
        by: node.id.clone(),
        status: verdict.status,
    });
    // one list for every Workspace of it, through the probe's own session
    let listed = session.and_then(|mut session| {
        let rows = gate
            .is_none()
            .then(|| workspace::rows_of(&mut session, &node.id));
        session.end();
        rows
    });
    let mine: Vec<&workspace::Recorded> = match recorded {
        Ok(all) => (all.iter())
            .filter(|one| one.store.as_deref() == Some(store))
            .collect(),
        Err(_) => Vec::new(),
    };
    if recorded.is_err() || (gate.is_none() && !matches!(listed, Some(Ok(_)))) {
        node.fields
            .push(("workspaces_not_listed".to_owned(), SdkValue::Bool(true)));
    }
    let owner = node.id.clone();
    let mut out = vec![(node, verdict)];
    let entry = |name: &str, one: Option<&workspace::Recorded>| {
        let mut node = Node::new(Id::new(Kind::Workspace, format!("{sandbox}:{name}")));
        node.fields = vec![
            ("sandbox".to_owned(), SdkValue::text(sandbox)),
            ("store".to_owned(), SdkValue::text(store)),
        ];
        if let Some(one) = one {
            for (key, value) in [("project", &one.project), ("branch", &one.branch)] {
                if let Some(value) = value {
                    node.fields.push((key.to_owned(), SdkValue::text(value)));
                }
            }
        }
        node.depends.push(owner.clone());
        node
    };
    if let Err(why) = recorded {
        // the recorded set is unknown, not empty: nothing can be named but
        // what the daemon lists, and those cannot be told recorded
        let reason = Verdict {
            message: Some(format!(
                "its Sandbox's Workspace records cannot be read: {why}"
            )),
            ..Verdict::unchecked(Reason::Lost, Some(workspace::LISTED))
        };
        if let Some(Ok(rows)) = &listed {
            out.extend(
                rows.iter()
                    .map(|row| (entry(&row.id, None), reason.clone())),
            );
        }
        return out;
    }
    for one in &mine {
        let verdict = match (&gate, &listed) {
            (Some(by), _) => Verdict::blocked(by.clone()),
            (None, Some(Ok(rows))) => {
                workspace::judge(&one.id, true, rows.iter().find(|row| row.id == one.id))
            }
            (None, Some(Err(verdict))) => (**verdict).clone(),
            (None, None) => Verdict::unchecked(Reason::Lost, Some(workspace::LISTED)),
        };
        out.push((entry(&one.name, Some(one)), verdict));
    }
    if let (None, Some(Ok(rows))) = (&gate, &listed) {
        let known = |id: &str| mine.iter().any(|one| one.id == id);
        for row in rows.iter().filter(|row| !known(&row.id)) {
            out.push((
                entry(&row.id, None),
                workspace::judge(&row.id, false, Some(row)),
            ));
        }
    }
    // tree order: the daemon, then its Workspaces by name
    out[1..].sort_by(|a, b| a.0.id.name.cmp(&b.0.id.name));
    out
}

/// The wire form of `nodes` (the module's doc).
pub fn encode(nodes: &[(Node, Verdict)]) -> SdkValue {
    SdkValue::List(
        nodes
            .iter()
            .map(|(node, verdict)| item(node, verdict))
            .collect(),
    )
}

fn item(node: &Node, verdict: &Verdict) -> SdkValue {
    debug_assert!(
        verdict.remedy.is_none(),
        "no remedy travels in doctor.sandbox"
    );
    let mut map = vec![
        node.id.key(),
        ("id".to_owned(), SdkValue::text(node.id.to_string())),
        ("fields".to_owned(), SdkValue::Map(node.fields.clone())),
        (
            "depends".to_owned(),
            SdkValue::List(
                node.depends
                    .iter()
                    .map(|id| SdkValue::text(id.to_string()))
                    .collect(),
            ),
        ),
        ("status".to_owned(), SdkValue::text(verdict.status.word())),
    ];
    let mut put = |key: &str, value: SdkValue| map.push((key.to_owned(), value));
    if let Some(check) = verdict.check {
        put("check", SdkValue::text(check));
    }
    if let Some(message) = &verdict.message {
        put("message", SdkValue::text(message));
    }
    if verdict.evidence != SdkValue::Null {
        put("evidence", verdict.evidence.clone());
    }
    if let Some(why) = &verdict.no_fix_reason {
        put("no_fix_reason", SdkValue::text(why));
    }
    if let Some(by) = &verdict.blocked_by {
        put("blocked_by", by.to_sdk());
    }
    if let Some(reason) = verdict.reason {
        put("reason", SdkValue::text(reason.word()));
    }
    SdkValue::Map(map)
}

/// An answer that is not a well-formed `doctor.sandbox` answer for its
/// Sandbox.
#[derive(Debug, PartialEq, Eq)]
pub struct Unreadable(pub &'static str);

/// The node verdicts of Sandbox `sandbox`'s answer `answer`: the Sandbox
/// first, then daemons of it and Workspaces of it, each with a check code
/// of its own kind.
pub fn decode(sandbox: &str, answer: &SdkValue) -> Result<Vec<(Node, Verdict)>, Unreadable> {
    let SdkValue::List(items) = answer else {
        return Err(Unreadable("not a list"));
    };
    if items.is_empty() || items.len() > MOST {
        return Err(Unreadable("no node, or too many"));
    }
    let nodes = items.iter().map(one).collect::<Result<Vec<_>, _>>()?;
    let first = Id::new(Kind::Sandbox, sandbox);
    if nodes[0].0.id != first {
        return Err(Unreadable("its first node is not the Sandbox"));
    }
    let under = |id: &Id| match (id.kind, id.parts()) {
        (Kind::Daemon | Kind::Workspace, Some((on, _))) => on == sandbox,
        _ => false,
    };
    if !nodes[1..].iter().all(|(node, _)| under(&node.id)) {
        return Err(Unreadable("a node is not of the Sandbox"));
    }
    Ok(nodes)
}

/// The verdict of node `id` from a scoped answer: one node, `id` itself.
pub fn decode_node(id: &Id, answer: &SdkValue) -> Result<Verdict, Unreadable> {
    let SdkValue::List(items) = answer else {
        return Err(Unreadable("not a list"));
    };
    let [item] = items.as_slice() else {
        return Err(Unreadable("not one node"));
    };
    let (node, verdict) = one(item)?;
    match node.id == *id {
        true => Ok(verdict),
        false => Err(Unreadable("another node")),
    }
}

fn one(item: &SdkValue) -> Result<(Node, Verdict), Unreadable> {
    let id = (item.get_text("id"))
        .and_then(Id::parse)
        .ok_or(Unreadable("an id"))?;
    if item.get_text(id.kind.word()) != Some(id.name.as_str()) {
        return Err(Unreadable("a kind key that is not its id's"));
    }
    if item.get("remedy").is_some() {
        return Err(Unreadable("a remedy"));
    }
    let fields = match item.get("fields") {
        Some(SdkValue::Map(fields)) => fields.clone(),
        _ => return Err(Unreadable("fields")),
    };
    let depends = match item.get("depends") {
        Some(SdkValue::List(ids)) => (ids.iter())
            .map(|id| text_of(id).and_then(Id::parse))
            .collect::<Option<Vec<Id>>>()
            .ok_or(Unreadable("depends"))?,
        _ => return Err(Unreadable("depends")),
    };
    let status = (item.get_text("status"))
        .and_then(Status::named)
        .ok_or(Unreadable("a status"))?;
    let check = match item.get_text("check") {
        None => None,
        Some(code) => {
            let check = super::check_of(code).filter(|check| check.kind == id.kind);
            Some(
                check
                    .ok_or(Unreadable("a check code of another build"))?
                    .code,
            )
        }
    };
    let reason = match item.get_text("reason") {
        None => None,
        Some(word) => Some(
            (Reason::ALL.into_iter())
                .find(|reason| reason.word() == word)
                .ok_or(Unreadable("a reason"))?,
        ),
    };
    let blocked_by = match item.get("blocked_by") {
        None => None,
        Some(value) => Some(blocked_of(value).ok_or(Unreadable("blocked_by"))?),
    };
    let text = |key: &str| item.get_text(key).map(str::to_owned);
    let verdict = Verdict {
        status,
        check,
        message: text("message"),
        evidence: item.get("evidence").cloned().unwrap_or(SdkValue::Null),
        remedy: None,
        no_fix_reason: text("no_fix_reason"),
        blocked_by,
        reason,
    };
    let finding = matches!(status, Status::Notice | Status::Warning | Status::Error);
    let shaped = match status {
        Status::Ok => verdict.check.is_none() && verdict.message.is_none(),
        Status::NotChecked => verdict.blocked_by.is_some() != verdict.reason.is_some(),
        _ => finding && verdict.check.is_some() && verdict.message.is_some(),
    };
    if !shaped {
        return Err(Unreadable("a verdict of no known shape"));
    }
    Ok((
        Node {
            id,
            fields,
            depends,
        },
        verdict,
    ))
}

/// `{ <kind>: <name>, status }`.
fn blocked_of(value: &SdkValue) -> Option<Blocked> {
    let SdkValue::Map(map) = value else {
        return None;
    };
    let status = value.get_text("status").and_then(Status::named)?;
    let (word, name) = map.iter().find(|(key, _)| key != "status")?;
    let kind = Kind::named(word)?;
    let id = Id::new(kind, text_of(name)?);
    id.valid().then_some(Blocked { by: id, status })
}

/// The text `value` holds, when it is text.
fn text_of(value: &SdkValue) -> Option<&str> {
    match value {
        SdkValue::Text(text) => Some(text),
        _ => None,
    }
}
