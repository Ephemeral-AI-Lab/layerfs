//! The one walk of every doctor (layerfs-project#227 §2.2): locate, probe
//! the node within its budget, and with `full` every node below in
//! dependency order (a node whose dependency is `error` or `not_checked` is
//! `not_checked` with `blocked_by`, not probed, and its children are not
//! listed); without `full`, the node and its direct children. Machines are
//! walked in parallel, at most 4; inside a machine, in order. A Sandbox on
//! a worker machine is probed with its daemons and Workspaces by one
//! `doctor.sandbox` request. Every node with children gets a rollup.
//! Progress `{ phase, done, total, node }` per finished node, in completion
//! order; a cancel gives the partial tree with unfinished nodes
//! `not_checked, reason: cancelled`, and a node whose verdict came before
//! the cancel names every kind below it in `not_listed` (each one
//! `not_checked` in its rollup), so a cancelled walk never answers `ok`.
//!
//! Each node's verdict is made once per walk and kept by id. A dependency
//! is walked before the node that needs it, wherever it is: a later
//! sibling (a machine's `store_reach` before its Sandboxes' daemons), a
//! node of another branch of the tree (a Store under the home, walked from
//! a machine's thread), or a node outside the walked subtree (the machine
//! of `store doctor`'s sqlite Store). One outside the subtree is found with
//! `locate`, walked the same way (its own dependencies first) and kept for
//! blocking only: it is not shown and sends no progress. One that cannot
//! be found counts as `not_checked, reason: lost`, so it blocks.
//! `blocked_by` names the root of the block: when the blocking dependency
//! is itself blocked, its own `blocked_by` is carried (a sqlite Store whose
//! worker is blocked by its stopped machine is `blocked_by` the machine).
//! A kind whose list could not be read (`workspaces_not_listed`) counts as
//! one `not_checked` in the rollup of the node that has it.
//!
//! [`Seam`] is the fake-kind seam: tests hand [`run_with`] made-up nodes,
//! children and verdicts; [`Real`] is the product's.
use super::probe::{budget, Options, Probe};
use super::verdict::{Blocked, Reason, Rollup, Status, Verdict};
use crate::node::children::Reader;
use crate::node::kind::{Id, Kind};
use crate::node::{Children, Node};
use layerfs_home::reply::events::Events;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock, PoisonError};
use std::time::Instant;

/// One walked node.
#[derive(Clone, Debug, PartialEq)]
pub struct Walked {
    /// The node, as its records describe it.
    pub node: Node,
    /// Its own verdict.
    pub verdict: Verdict,
    /// The worst status below it and itself, with counts; on every node
    /// with children.
    pub rollup: Option<Rollup>,
    /// The nodes under it that were walked, ordered by kind, then name.
    pub children: Vec<Walked>,
    /// The kinds whose list could not be read (`workspaces_not_listed`).
    pub not_listed: Vec<crate::node::kind::Kind>,
}

/// A doctor's report, once made.
#[derive(Clone, Debug, PartialEq)]
pub struct Report {
    /// The named node and what was walked below it.
    pub root: Walked,
    /// When it was observed, milliseconds since 1970.
    pub observed_at_ms: i64,
    /// How long it took.
    pub took_ms: u64,
}

/// What the walk asks of the world; tests hand [`run_with`] a fake one.
pub trait Seam: Sync {
    /// Finds `id`; `NotFound` when absent.
    fn locate(&self, home: &Path, id: &Id) -> Result<Node, SdkRefusal>;
    /// Finds an explicitly requested PostgreSQL Store reach.
    fn reach(&self, home: &Path, id: &Id) -> Result<Node, SdkRefusal> {
        self.locate(home, id)
    }
    /// The nodes directly under `node`.
    fn children(&self, home: &Path, node: &Node) -> Children;
    /// Probes one node.
    fn probe(&self, probe: &Probe<'_>) -> Verdict;
    /// For a local daemon in a full walk, its verdict and its Workspace list.
    fn local_daemon(&self, _probe: &Probe<'_>) -> Option<Vec<(Node, Verdict)>> {
        None
    }
    /// For a Sandbox whose calls run in a worker: its subtree's verdicts
    /// from one `doctor.sandbox` request; None when they run here.
    fn remote(&self, probe: &Probe<'_>) -> Option<Result<Vec<(Node, Verdict)>, Reason>>;
}

/// The product's seam: the home's records, the real probes and workers.
pub struct Real<'a>(Reader<'a>);

impl Seam for Real<'_> {
    fn locate(&self, _home: &Path, id: &Id) -> Result<Node, SdkRefusal> {
        self.0.locate(id)
    }

    fn reach(&self, _home: &Path, id: &Id) -> Result<Node, SdkRefusal> {
        self.0.reach(id, true)
    }

    fn children(&self, _home: &Path, node: &Node) -> Children {
        self.0.children(node)
    }

    fn probe(&self, probe: &Probe<'_>) -> Verdict {
        super::probe::probe(probe)
    }

    fn local_daemon(&self, probe: &Probe<'_>) -> Option<Vec<(Node, Verdict)>> {
        super::probe::remote::local_daemon(probe)
    }

    fn remote(&self, probe: &Probe<'_>) -> Option<Result<Vec<(Node, Verdict)>, Reason>> {
        super::probe::remote::remote(probe)
    }
}

/// The doctor of `id` with the real seam.
pub fn run(
    home: &Path,
    id: &Id,
    options: &Options,
    events: &mut Events<'_>,
) -> Result<Report, SdkRefusal> {
    run_with(&Real(Reader::new(home)), home, id, options, events)
}

/// The doctor of `id` with `seam`; refused only when `id` cannot be found.
pub fn run_with(
    seam: &dyn Seam,
    home: &Path,
    id: &Id,
    options: &Options,
    events: &mut Events<'_>,
) -> Result<Report, SdkRefusal> {
    let started = Instant::now();
    let node = seam.locate(home, id)?;
    let reach = match &options.machine {
        Some(machine) if id.kind == Kind::Store => {
            let reach = Id::new(Kind::StoreReach, format!("{}@{machine}", id.name));
            Some(seam.reach(home, &reach)?)
        }
        _ => None,
    };
    let walk = Walk {
        seam,
        reach,
        home,
        options,
        verdicts: Mutex::new(HashMap::new()),
        observed: Mutex::new(HashMap::new()),
        total: AtomicUsize::new(1),
    };
    let expand = match options.full {
        true => Expand::Full,
        false => Expand::Children,
    };
    let mut progress = Progress { events, done: 0 };
    let root = walk.root(node, expand, &mut progress);
    Ok(Report {
        root,
        observed_at_ms: layerfs_home::disk::now_ms(),
        took_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
    })
}

/// At most this many machines are walked at once.
const MACHINES_AT_ONCE: usize = 4;

/// How far below a node the walk goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Expand {
    /// Every level below.
    Full,
    /// Its direct children, each probed and not expanded.
    Children,
    /// Itself only.
    Node,
}

impl Expand {
    /// How far below each of its children.
    fn below(self) -> Expand {
        match self {
            Expand::Full => Expand::Full,
            Expand::Children | Expand::Node => Expand::Node,
        }
    }
}

/// One finished node, as a progress event names it.
struct Finished {
    /// `self` for the named node, else its kind's list word.
    phase: &'static str,
    /// The node's short entry.
    node: SdkValue,
}

/// What a worker thread sends the walking thread.
enum Message {
    /// A node finished.
    Finished(Finished),
    /// A machine's subtree, for its place among the root's children.
    Walked(usize, Box<Walked>),
}

/// The progress stream, fed from the walking thread only.
struct Progress<'e, 'a> {
    events: &'e mut Events<'a>,
    done: usize,
}

impl Progress<'_, '_> {
    /// Sends one event: `done` counts finished nodes, `total` the nodes
    /// listed so far (it grows as a full walk lists deeper levels).
    fn send(&mut self, finished: Finished, listed: usize) {
        self.done += 1;
        let count = |n: usize| Some(i64::try_from(n).unwrap_or(i64::MAX));
        self.events.phase(
            finished.phase,
            count(self.done),
            count(listed.max(self.done)),
            vec![("node", finished.node)],
        );
    }
}

/// A `doctor.sandbox` answer: the subtree's verdicts, or why none came.
type Answer = Result<Vec<(Node, Verdict)>, Reason>;

/// One walk's shared state.
struct Walk<'a> {
    seam: &'a dyn Seam,
    home: &'a Path,
    options: &'a Options,
    reach: Option<Node>,
    /// Each node's verdict, made once, by id.
    verdicts: Mutex<HashMap<Id, Arc<OnceLock<Verdict>>>>,
    /// Verdicts from one remote Sandbox request or one local daemon session.
    observed: Mutex<HashMap<Id, Answer>>,
    /// The nodes listed so far, the named one included.
    total: AtomicUsize,
}

impl Walk<'_> {
    /// The named node and what is below it: machines in parallel, then
    /// its other children in order, all put back in the order listed.
    fn root(&self, node: Node, expand: Expand, progress: &mut Progress<'_, '_>) -> Walked {
        if self.options.cancelled() {
            return cancelled(node);
        }
        let verdict = self.verdict(&node);
        let entry = super::answer::entry(&node, &verdict);
        progress.send(
            Finished {
                phase: "self",
                node: entry,
            },
            self.listed(),
        );
        let Some(children) = self.list(&node, &verdict, expand) else {
            return finish(node, verdict, Vec::new(), Vec::new());
        };
        let below = expand.below();
        let mut slots: Vec<Option<Walked>> = vec![None; children.nodes.len()];
        let (machines, rest): (Vec<_>, Vec<_>) = (children.nodes.into_iter().enumerate())
            .partition(|(_, child)| child.id.kind == Kind::Machine);
        self.machines(machines, below, progress, &mut slots);
        for (at, child) in rest {
            let mut emit = |finished| progress.send(finished, self.listed());
            slots[at] = Some(self.walk(child, below, &mut emit));
        }
        let walked = slots.into_iter().flatten().collect();
        finish(node, verdict, walked, children.not_listed)
    }

    /// Walks `machines` on at most [`MACHINES_AT_ONCE`] threads, each
    /// machine's subtree in order on one of them; this thread sends their
    /// progress as it arrives and puts each subtree in its slot.
    fn machines(
        &self,
        machines: Vec<(usize, Node)>,
        expand: Expand,
        progress: &mut Progress<'_, '_>,
        slots: &mut [Option<Walked>],
    ) {
        if machines.is_empty() {
            return;
        }
        let next = AtomicUsize::new(0);
        let (sender, receiver) = mpsc::channel();
        std::thread::scope(|scope| {
            // a thread the OS refuses adds no worker: those started take the
            // machines left, and none left is added after a refusal
            let mut refused = false;
            for _ in 0..machines.len().min(MACHINES_AT_ONCE) {
                if refused {
                    break;
                }
                let (sender, next, machines) = (sender.clone(), &next, &machines);
                let started = std::thread::Builder::new()
                    .name("layerfs-doctor-machine".into())
                    .spawn_scoped(scope, move || {
                        while let Some((at, machine)) =
                            machines.get(next.fetch_add(1, Ordering::SeqCst))
                        {
                            let mut emit = |finished| {
                                let _ = sender.send(Message::Finished(finished));
                            };
                            let walked = self.walk(machine.clone(), expand, &mut emit);
                            let _ = sender.send(Message::Walked(*at, Box::new(walked)));
                        }
                    });
                refused = started.is_err();
            }
            drop(sender);
            // ends when every thread has finished and dropped its sender
            for message in receiver {
                match message {
                    Message::Finished(finished) => progress.send(finished, self.listed()),
                    Message::Walked(at, walked) => slots[at] = Some(*walked),
                }
            }
        });
        // a machine no thread walked is not checked, reason busy, and is
        // still a node of the walk
        for (at, machine) in &machines {
            if slots[*at].is_none() {
                let verdict = Verdict::unchecked(Reason::Busy, None);
                progress.send(
                    Finished {
                        phase: machine.id.kind.list(),
                        node: super::answer::entry(machine, &verdict),
                    },
                    self.listed(),
                );
                slots[*at] = Some(finish(machine.clone(), verdict, Vec::new(), Vec::new()));
            }
        }
    }

    /// One node below the named one and, as `expand` says, what is below it.
    fn walk(&self, node: Node, expand: Expand, emit: &mut dyn FnMut(Finished)) -> Walked {
        if self.options.cancelled() {
            return cancelled(node);
        }
        let verdict = self.verdict(&node);
        emit(Finished {
            phase: node.id.kind.list(),
            node: super::answer::entry(&node, &verdict),
        });
        let Some(children) = self.list(&node, &verdict, expand) else {
            return finish(node, verdict, Vec::new(), Vec::new());
        };
        let below = expand.below();
        let walked = (children.nodes.into_iter())
            .map(|child| self.walk(child, below, emit))
            .collect();
        finish(node, verdict, walked, children.not_listed)
    }

    /// The nodes under `node`, when they are to be walked: not past
    /// `expand`, not under a blocked node, not under a Sandbox whose worker
    /// gave no answer. After a cancel nothing is listed (listing a daemon
    /// asks its worker): every kind below is `not_listed`, so each counts
    /// as one `not_checked` and a cancelled walk never answers `ok`.
    fn list(&self, node: &Node, verdict: &Verdict, expand: Expand) -> Option<Children> {
        let silent = node.id.kind == Kind::Sandbox
            && matches!(self.answer(&node.id, &node.id), Some(Err(_)));
        if expand == Expand::Node || verdict.blocked_by.is_some() || silent {
            return None;
        }
        if self.options.cancelled() {
            return Some(Children {
                nodes: Vec::new(),
                not_listed: node.id.kind.children().to_vec(),
            });
        }
        let mut children = self.seam.children(self.home, node);
        if node.id.kind == Kind::Store {
            if let Some(reach) = &self.reach {
                children.nodes.push(reach.clone());
                children.nodes.sort_by(|a, b| a.id.cmp(&b.id));
            }
        }
        if node.id.kind == Kind::Daemon {
            self.include_observed_workspaces(node, &mut children);
        }
        self.total.fetch_add(children.nodes.len(), Ordering::SeqCst);
        Some(children)
    }

    /// The records list supplies link fields and dependencies. Include
    /// daemon-only Workspaces so a missing record can be reported.
    fn include_observed_workspaces(&self, daemon: &Node, children: &mut Children) {
        let Some(sandbox) = sandbox_of(&daemon.id) else {
            return;
        };
        let observed = self.observed.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(Ok(nodes)) = observed.get(&daemon.id).or_else(|| observed.get(&sandbox)) {
            for (node, _) in nodes {
                if node.id == daemon.id {
                    children.not_listed.retain(|kind| *kind != Kind::Workspace);
                    if node.field("workspaces_not_listed") == Some(&SdkValue::Bool(true)) {
                        children.not_listed.push(Kind::Workspace);
                    }
                }
                if node.id.kind == Kind::Workspace
                    && node.depends.contains(&daemon.id)
                    && !children.nodes.iter().any(|known| known.id == node.id)
                {
                    children.nodes.push(node.clone());
                }
            }
            children.nodes.sort_by(|a, b| a.id.cmp(&b.id));
        }
    }

    fn listed(&self) -> usize {
        self.total.load(Ordering::SeqCst)
    }

    /// The cell that holds `id`'s verdict once made.
    fn cell(&self, id: &Id) -> Arc<OnceLock<Verdict>> {
        let mut verdicts = self.verdicts.lock().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(verdicts.entry(id.clone()).or_default())
    }

    /// The verdict of a node of the tree: made now, or the one made when a
    /// node that depends on it was walked first.
    fn verdict(&self, node: &Node) -> Verdict {
        (self.cell(&node.id).get_or_init(|| self.make(node, &[]))).clone()
    }

    /// What blocks a node that depends on `id`, when anything does: `id`
    /// itself when it is `error` or `not_checked` of its own, else the root
    /// of the block `id` is under. Its verdict is made now when no node has
    /// made it yet. `chain` holds the nodes waiting on it: a dependency
    /// cycle blocks nothing.
    fn blocks(&self, id: &Id, dependent: Kind, chain: &[Id]) -> Option<Blocked> {
        if chain.contains(id) {
            return None;
        }
        let cell = self.cell(id);
        let made = cell.get_or_init(|| match self.seam.locate(self.home, id) {
            Ok(node) => self.make(&node, chain),
            Err(_) => Verdict::unchecked(Reason::Lost, None),
        });
        if !made.blocks(dependent) {
            return None;
        }
        Some(made.blocked_by.clone().unwrap_or_else(|| Blocked {
            by: id.clone(),
            status: made.status,
        }))
    }

    /// Makes one node's verdict: blocked by the first dependency that is
    /// `error` or `not_checked` (naming the root of the block), else probed
    /// within its budget (a Sandbox whose calls run in a worker by one
    /// `doctor.sandbox` request, whose answer then gives its daemons' and
    /// Workspaces' verdicts too).
    fn make(&self, node: &Node, chain: &[Id]) -> Verdict {
        let verdict = self.observe(node, chain);
        match node.id.kind {
            // what its side answered, beside this home's own records
            Kind::Daemon => super::probe::daemon::login(self.home, &node.id, verdict),
            _ => verdict,
        }
    }

    /// [`Walk::make`] as the node's own side gives it.
    fn observe(&self, node: &Node, chain: &[Id]) -> Verdict {
        if self.options.cancelled() {
            return Verdict::unchecked(Reason::Cancelled, None);
        }
        let chain = [chain, std::slice::from_ref(&node.id)].concat();
        for depends in node.depends.iter().filter(|id| **id != node.id) {
            let blocked = self.blocks(depends, node.id.kind, &chain);
            if self.options.cancelled() {
                return Verdict::unchecked(Reason::Cancelled, None);
            }
            if let Some(root) = blocked {
                return Verdict::blocked(root);
            }
        }
        let probe = Probe {
            home: self.home,
            node,
            options: self.options,
            deadline: Instant::now() + budget(node.id.kind),
        };
        if node.id.kind == Kind::Sandbox {
            if let Some(answer) = self.seam.remote(&probe) {
                return self.remember(&node.id, answer);
            }
        }
        let daemon = node.depends.iter().find(|id| id.kind == Kind::Daemon);
        let known = daemon
            .and_then(|daemon| self.answer(daemon, &node.id))
            .or_else(|| sandbox_of(&node.id).and_then(|sandbox| self.answer(&sandbox, &node.id)));
        if let Some(verdict) = known {
            return verdict.unwrap_or_else(|reason| Verdict::unchecked(reason, None));
        }
        if node.id.kind == Kind::Daemon && self.options.full {
            if let Some(nodes) = self.seam.local_daemon(&probe) {
                return self.remember(&node.id, Ok(nodes));
            }
        }
        self.seam.probe(&probe)
    }

    fn remember(&self, id: &Id, answer: Answer) -> Verdict {
        let verdict = from_answer(&answer, id);
        let mut observed = self.observed.lock().unwrap_or_else(PoisonError::into_inner);
        observed.insert(id.clone(), answer);
        verdict
    }

    fn answer(&self, holder: &Id, id: &Id) -> Option<Result<Verdict, Reason>> {
        let observed = self.observed.lock().unwrap_or_else(PoisonError::into_inner);
        observed.get(holder).map(|answer| match answer {
            Ok(_) => Ok(from_answer(answer, id)),
            Err(reason) => Err(*reason),
        })
    }
}

fn sandbox_of(id: &Id) -> Option<Id> {
    match id.kind {
        Kind::Daemon | Kind::Workspace => id
            .parts()
            .map(|(sandbox, _)| Id::new(Kind::Sandbox, sandbox)),
        _ => None,
    }
}

/// `id`'s verdict in a `doctor.sandbox` answer: `lost` when the answer
/// lacks it, the answer's reason when none came.
fn from_answer(answer: &Answer, id: &Id) -> Verdict {
    match answer {
        Ok(verdicts) => (verdicts.iter())
            .find(|(node, _)| node.id == *id)
            .map_or_else(
                || Verdict::unchecked(Reason::Lost, None),
                |(_, verdict)| verdict.clone(),
            ),
        Err(reason) => Verdict::unchecked(*reason, None),
    }
}

/// A node the walk did not reach before a cancel.
fn cancelled(node: Node) -> Walked {
    finish(
        node,
        Verdict::unchecked(Reason::Cancelled, None),
        Vec::new(),
        Vec::new(),
    )
}

/// A walked node; with children (or a list that could not be read), its
/// rollup: itself, every node below, and one `not_checked` per kind whose
/// list could not be read.
fn finish(node: Node, verdict: Verdict, children: Vec<Walked>, not_listed: Vec<Kind>) -> Walked {
    let below = !children.is_empty() || !not_listed.is_empty();
    let rollup = below.then(|| {
        let mut rollup = Rollup::default();
        rollup.add(verdict.status);
        for _ in &not_listed {
            rollup.add(Status::NotChecked);
        }
        for child in &children {
            match &child.rollup {
                Some(below) => rollup.merge(below),
                None => rollup.add(child.verdict.status),
            }
        }
        rollup
    });
    Walked {
        node,
        verdict,
        rollup,
        children,
        not_listed,
    }
}
