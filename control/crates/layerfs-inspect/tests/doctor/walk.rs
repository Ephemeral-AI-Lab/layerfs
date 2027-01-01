//! Walk: dependencies and blocking, rollup, order of parallel results,
//! the at-most-4 machines at once, `doctor.sandbox` answers, cancel and
//! progress, through a fake seam (layerfs-project#227 §1.2, §2.2, §8.1);
//! machines no thread walks, under a real kernel refusal.
use crate::thread_limit;
use layerfs_home::reply::events::Events;
use layerfs_inspect::doctor::answer::{self, FailOn};
use layerfs_inspect::doctor::probe::{Options, Probe};
use layerfs_inspect::doctor::verdict::{Blocked, Reason, Status, Verdict};
use layerfs_inspect::doctor::walk::{run_with, Report, Seam, Walked};
use layerfs_inspect::node::kind::{Id, Kind};
use layerfs_inspect::node::{Children, Node};
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn id(text: &str) -> Id {
    Id::parse(text).unwrap_or_else(|| panic!("not an id: {text}"))
}

fn node(text: &str, depends: &[&str]) -> Node {
    Node {
        id: id(text),
        fields: Vec::new(),
        depends: depends.iter().map(|depends| id(depends)).collect(),
    }
}

/// Counts machine probes running at once; each waits (at most 2 s) until
/// four have been seen together, so a walk that runs fewer at once shows.
#[derive(Default)]
struct Gate {
    inside: AtomicUsize,
    most: AtomicUsize,
}

impl Gate {
    fn pass(&self) {
        let now = self.inside.fetch_add(1, Ordering::SeqCst) + 1;
        self.most.fetch_max(now, Ordering::SeqCst);
        let until = Instant::now() + Duration::from_secs(2);
        while self.most.load(Ordering::SeqCst) < 4 && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(1));
        }
        std::thread::sleep(Duration::from_millis(5));
        self.inside.fetch_sub(1, Ordering::SeqCst);
    }
}

/// A made-up home: nodes, what is under each, verdicts (`ok` unless set),
/// `doctor.sandbox` answers, and logs of what the walk asked.
#[derive(Default)]
struct Fake {
    nodes: HashMap<Id, Node>,
    under: HashMap<Id, Vec<Id>>,
    not_listed: HashMap<Id, Vec<Kind>>,
    verdicts: HashMap<Id, Verdict>,
    remote: HashMap<Id, Result<Vec<(Node, Verdict)>, Reason>>,
    delay: HashMap<Id, Duration>,
    cancel_at: Option<(Id, Arc<AtomicBool>)>,
    gate: Option<Gate>,
    probed: Mutex<Vec<Id>>,
    listed: Mutex<Vec<Id>>,
    asked: Mutex<Vec<Id>>,
}

impl Fake {
    fn add(&mut self, parent: Option<&str>, node: Node) -> &mut Self {
        if let Some(parent) = parent {
            self.under
                .entry(id(parent))
                .or_default()
                .push(node.id.clone());
        }
        self.nodes.insert(node.id.clone(), node);
        self
    }

    fn verdict(&mut self, at: &str, verdict: Verdict) -> &mut Self {
        self.verdicts.insert(id(at), verdict);
        self
    }

    fn probed(&self) -> Vec<String> {
        let probed = self.probed.lock().unwrap();
        probed.iter().map(Id::to_string).collect()
    }

    fn listed(&self) -> Vec<String> {
        let listed = self.listed.lock().unwrap();
        listed.iter().map(Id::to_string).collect()
    }
}

impl Seam for Fake {
    fn locate(&self, _: &Path, id: &Id) -> Result<Node, SdkRefusal> {
        self.nodes.get(id).cloned().ok_or_else(|| SdkRefusal {
            code: "NotFound".to_owned(),
            message: format!("{id} is not there"),
            detail: SdkValue::Null,
        })
    }

    fn children(&self, _: &Path, node: &Node) -> Children {
        self.listed.lock().unwrap().push(node.id.clone());
        let ids = self.under.get(&node.id).cloned().unwrap_or_default();
        Children {
            nodes: ids.iter().map(|id| self.nodes[id].clone()).collect(),
            not_listed: (self.not_listed.get(&node.id).cloned()).unwrap_or_default(),
        }
    }

    fn probe(&self, probe: &Probe<'_>) -> Verdict {
        let at = &probe.node.id;
        self.probed.lock().unwrap().push(at.clone());
        assert!(!probe.expired(), "{at} was handed a spent budget");
        if let (Some(gate), Kind::Machine) = (&self.gate, at.kind) {
            gate.pass();
        }
        if let Some(delay) = self.delay.get(at) {
            std::thread::sleep(*delay);
        }
        if let Some((when, flag)) = &self.cancel_at {
            if when == at {
                flag.store(true, Ordering::SeqCst);
            }
        }
        self.verdicts.get(at).cloned().unwrap_or_else(Verdict::ok)
    }

    fn remote(&self, probe: &Probe<'_>) -> Option<Result<Vec<(Node, Verdict)>, Reason>> {
        let answer = self.remote.get(&probe.node.id)?;
        self.asked.lock().unwrap().push(probe.node.id.clone());
        Some(answer.clone())
    }
}

fn walk(fake: &Fake, root: &str, full: bool) -> (Report, Vec<SdkValue>) {
    let options = Options {
        full,
        ..Options::default()
    };
    walk_with(fake, root, &options)
}

fn walk_with(fake: &Fake, root: &str, options: &Options) -> (Report, Vec<SdkValue>) {
    let mut seen = Vec::new();
    let report = {
        let mut sink = |event| seen.push(event);
        let mut events = Events::new(&mut sink);
        run_with(fake, Path::new("/no/home"), &id(root), options, &mut events)
    };
    (report.unwrap(), seen)
}

fn search<'a>(walked: &'a Walked, at: &Id) -> Option<&'a Walked> {
    if walked.node.id == *at {
        return Some(walked);
    }
    walked.children.iter().find_map(|child| search(child, at))
}

fn find<'a>(walked: &'a Walked, at: &str) -> &'a Walked {
    search(walked, &id(at)).unwrap_or_else(|| panic!("{at} was not walked"))
}

fn walked(walked: &Walked, at: &str) -> bool {
    search(walked, &id(at)).is_some()
}

fn children(walked: &Walked) -> Vec<String> {
    (walked.children.iter())
        .map(|child| child.node.id.to_string())
        .collect()
}

fn blocked(by: &str, status: Status) -> Verdict {
    Verdict::blocked(Blocked { by: id(by), status })
}

// ---- dependencies ----

#[test]
fn sqlite_store_under_stopped_machine_is_blocked_by_machine_without_probe() {
    // the real shape: a stopped machine is a notice, and its worker's probe
    // answers `not_checked` blocked by the machine; the Store names the
    // root of the block
    let stopped = Verdict::found(Status::Notice, "machine.provider", "stopped");
    let mut fake = Fake::default();
    fake.add(None, node("home", &[]))
        .add(Some("home"), node("machine:box", &[]))
        .add(Some("machine:box"), node("worker:box", &["machine:box"]))
        .add(
            Some("home"),
            node("store:lite", &["machine:box", "worker:box"]),
        )
        .add(
            Some("store:lite"),
            node("project:lite/app", &["store:lite"]),
        )
        .verdict("machine:box", stopped)
        .verdict("worker:box", blocked("machine:box", Status::Notice));

    let (report, _) = walk(&fake, "home", true);
    let store = find(&report.root, "store:lite");
    assert_eq!(store.verdict, blocked("machine:box", Status::Notice));
    assert!(store.children.is_empty(), "a blocked node lists nothing");
    assert!(!fake.probed().contains(&"store:lite".to_owned()));
    assert!(!fake.listed().contains(&"store:lite".to_owned()));
    let worker = find(&report.root, "worker:box");
    assert_eq!(worker.verdict, blocked("machine:box", Status::Notice));

    // the machine and worker are outside `store doctor`'s subtree: walked
    // first, not shown
    let fake = Fake {
        nodes: fake.nodes.clone(),
        under: fake.under.clone(),
        verdicts: fake.verdicts.clone(),
        ..Fake::default()
    };
    let (report, events) = walk(&fake, "store:lite", false);
    assert_eq!(report.root.verdict, blocked("machine:box", Status::Notice));
    assert!(report.root.children.is_empty());
    assert_eq!(report.root.rollup, None);
    assert_eq!(fake.probed(), ["machine:box", "worker:box"]);
    assert_eq!(
        events.len(),
        1,
        "a dependency outside the subtree sends nothing"
    );
}

#[test]
fn blocked_by_names_the_root_of_the_block() {
    // the walk blocks the worker itself (machine error): the Store names
    // the machine, and neither worker nor Store is probed
    let mut fake = Fake::default();
    fake.add(None, node("machine:box", &[]))
        .add(None, node("worker:box", &["machine:box"]))
        .add(None, node("store:lite", &["machine:box", "worker:box"]))
        .add(None, node("store:other", &["worker:box"]))
        .verdict(
            "machine:box",
            Verdict::found(Status::Error, "machine.provider", "the VM is missing"),
        );
    let (report, _) = walk(&fake, "store:lite", false);
    assert_eq!(report.root.verdict, blocked("machine:box", Status::Error));
    let (report, _) = walk(&fake, "store:other", false);
    assert_eq!(report.root.verdict, blocked("machine:box", Status::Error));
    // one walk each: the machine alone was probed, once per walk
    assert_eq!(fake.probed(), ["machine:box", "machine:box"]);
}

#[test]
fn a_failed_store_session_keeps_workspace_custody_visible() {
    let mut fake = Fake::default();
    fake.add(None, node("daemon:sb/shop", &[]))
        .add(
            Some("daemon:sb/shop"),
            node("workspace:sb:work", &["daemon:sb/shop"]),
        )
        .verdict(
            "daemon:sb/shop",
            Verdict::found(Status::Error, "daemon.store_session", "quarantined"),
        )
        .verdict(
            "workspace:sb:work",
            Verdict::found(Status::Error, "workspace.activity", "retained custody"),
        );
    let (report, _) = walk(&fake, "daemon:sb/shop", true);
    let workspace = find(&report.root, "workspace:sb:work");
    assert_eq!(workspace.verdict.check, Some("workspace.activity"));
    assert_eq!(report.root.rollup.unwrap().count(Status::Error), 2);
}

#[test]
fn a_store_mount_holder_keeps_project_checks_and_an_explicit_reach_visible() {
    let mut fake = Fake::default();
    fake.add(None, node("store:pg", &[]))
        .add(Some("store:pg"), node("project:pg/app", &["store:pg"]))
        .add(None, node("store_reach:pg@vm", &[]))
        .verdict(
            "store:pg",
            Verdict::found(Status::Error, "store.mount_holders", "dead mount holder"),
        );
    let options = Options {
        machine: Some("vm".to_owned()),
        ..Options::default()
    };
    let (report, _) = walk_with(&fake, "store:pg", &options);
    assert_eq!(
        children(&report.root),
        ["store_reach:pg@vm", "project:pg/app"]
    );
    assert_eq!(report.root.children[0].verdict, Verdict::ok());
    assert_eq!(report.root.children[1].verdict, Verdict::ok());
}

#[test]
fn failed_reach_blocks_that_machines_daemons_of_that_store() {
    let mut fake = Fake::default();
    fake.add(None, node("home", &[]))
        .add(Some("home"), node("machine:docker", &[]))
        .add(
            Some("machine:docker"),
            node("worker:docker", &["machine:docker"]),
        )
        .add(
            Some("machine:docker"),
            node("sandbox:sb", &["machine:docker", "worker:docker"]),
        )
        .add(
            Some("sandbox:sb"),
            node("daemon:sb/pg", &["sandbox:sb", "store_reach:pg@docker"]),
        )
        .add(
            Some("sandbox:sb"),
            node(
                "daemon:sb/other",
                &["sandbox:sb", "store_reach:other@docker"],
            ),
        )
        .add(
            Some("daemon:sb/pg"),
            node("workspace:sb:w1", &["daemon:sb/pg"]),
        )
        .add(
            Some("daemon:sb/other"),
            node("workspace:sb:w2", &["daemon:sb/other"]),
        )
        // listed after the Sandboxes, walked before the daemons that need them
        .add(
            Some("machine:docker"),
            node(
                "store_reach:pg@docker",
                &["machine:docker", "worker:docker"],
            ),
        )
        .add(
            Some("machine:docker"),
            node(
                "store_reach:other@docker",
                &["machine:docker", "worker:docker"],
            ),
        )
        .add(Some("home"), node("machine:lima", &[]))
        .add(Some("machine:lima"), node("sandbox:lb", &["machine:lima"]))
        .add(
            Some("sandbox:lb"),
            node("daemon:lb/pg", &["sandbox:lb", "store_reach:pg@lima"]),
        )
        .add(
            Some("machine:lima"),
            node("store_reach:pg@lima", &["machine:lima"]),
        )
        .add(Some("home"), node("store:pg", &[]))
        .verdict(
            "store_reach:pg@docker",
            Verdict::found(Status::Error, "store_reach.connection", "refused"),
        );

    let (report, _) = walk(&fake, "home", true);
    let daemon = find(&report.root, "daemon:sb/pg");
    assert_eq!(
        daemon.verdict,
        blocked("store_reach:pg@docker", Status::Error)
    );
    assert!(daemon.children.is_empty());
    assert!(!walked(&report.root, "workspace:sb:w1"));
    let probed = fake.probed();
    assert!(!probed.contains(&"daemon:sb/pg".to_owned()));
    let reach = probed.iter().filter(|at| *at == "store_reach:pg@docker");
    assert_eq!(reach.count(), 1, "a dependency is probed once");

    // the same Store's daemon on another machine, and another Store's here
    assert_eq!(find(&report.root, "daemon:lb/pg").verdict, Verdict::ok());
    let other = find(&report.root, "daemon:sb/other");
    assert_eq!(other.verdict, Verdict::ok());
    assert_eq!(children(other), ["workspace:sb:w2"]);
    // the reach keeps its place in the machine's list
    assert_eq!(
        children(find(&report.root, "machine:docker")),
        [
            "worker:docker",
            "sandbox:sb",
            "store_reach:pg@docker",
            "store_reach:other@docker"
        ]
    );
    let docker = find(&report.root, "machine:docker").rollup.unwrap();
    assert_eq!(docker.status(), Status::Error);
    assert_eq!(docker.count(Status::NotChecked), 1);
}

#[test]
fn unchecked_workspace_makes_sandbox_rollup_not_checked() {
    let mut fake = Fake::default();
    fake.add(None, node("sandbox:sb", &[]))
        .add(Some("sandbox:sb"), node("daemon:sb/lab", &["sandbox:sb"]))
        .add(
            Some("daemon:sb/lab"),
            node("workspace:sb:w1", &["daemon:sb/lab"]),
        )
        .add(
            Some("daemon:sb/lab"),
            node("workspace:sb:w2", &["daemon:sb/lab"]),
        )
        .verdict("workspace:sb:w2", Verdict::unchecked(Reason::Busy, None));

    let (report, _) = walk(&fake, "sandbox:sb", true);
    assert_eq!(report.root.verdict.status, Status::Ok);
    let rollup = report.root.rollup.unwrap();
    assert_eq!(rollup.status(), Status::NotChecked);
    assert_eq!(rollup.count(Status::Ok), 3);
    assert_eq!(rollup.count(Status::NotChecked), 1);
    let daemon = find(&report.root, "daemon:sb/lab").rollup.unwrap();
    assert_eq!(daemon.status(), Status::NotChecked);
    assert_eq!(answer::status(&report), Status::NotChecked);
    assert!(FailOn::NotChecked.fails(answer::status(&report)));
    assert!(!FailOn::Warning.fails(answer::status(&report)));
}

#[test]
fn warning_and_notice_block_nothing() {
    let mut fake = Fake::default();
    fake.add(None, node("machine:m", &[]))
        .add(Some("machine:m"), node("worker:m", &["machine:m"]))
        .add(
            Some("machine:m"),
            node("sandbox:s", &["machine:m", "worker:m"]),
        )
        .add(Some("sandbox:s"), node("daemon:s/lab", &["sandbox:s"]))
        .verdict(
            "machine:m",
            Verdict::found(Status::Warning, "machine.disk", "1 GiB free"),
        )
        .verdict(
            "worker:m",
            Verdict::found(Status::Notice, "worker.retained", "2 write records"),
        );

    let (report, _) = walk(&fake, "machine:m", true);
    assert_eq!(
        fake.probed(),
        ["machine:m", "worker:m", "sandbox:s", "daemon:s/lab"]
    );
    assert_eq!(find(&report.root, "daemon:s/lab").verdict, Verdict::ok());
    assert_eq!(report.root.rollup.unwrap().status(), Status::Warning);
}

#[test]
fn not_listed_kind_rolls_up_not_checked() {
    let mut fake = Fake::default();
    fake.add(None, node("sandbox:sb", &[]))
        .add(Some("sandbox:sb"), node("daemon:sb/lab", &["sandbox:sb"]));
    (fake.not_listed).insert(id("daemon:sb/lab"), vec![Kind::Workspace]);
    let (report, _) = walk(&fake, "sandbox:sb", true);
    let daemon = find(&report.root, "daemon:sb/lab");
    assert_eq!(daemon.not_listed, [Kind::Workspace]);
    assert!(daemon.children.is_empty());
    // the list that could not be read counts as one not_checked (#747)
    let rollup = daemon.rollup.unwrap();
    assert_eq!(rollup.status(), Status::NotChecked);
    assert_eq!(rollup.count(Status::Ok), 1);
    assert_eq!(rollup.count(Status::NotChecked), 1);
    let sandbox = report.root.rollup.unwrap();
    assert_eq!(sandbox.status(), Status::NotChecked);
    assert_eq!(sandbox.count(Status::Ok), 2);
    assert_eq!(sandbox.count(Status::NotChecked), 1);
    assert_eq!(report.root.verdict.status, Status::Ok);
    assert!(FailOn::NotChecked.fails(answer::status(&report)));
    assert!(!FailOn::Warning.fails(answer::status(&report)));
}

#[test]
fn absent_node_is_refused() {
    let fake = Fake::default();
    let mut sink = |_| {};
    let mut events = Events::new(&mut sink);
    let refused = run_with(
        &fake,
        Path::new("/no/home"),
        &id("sandbox:gone"),
        &Options::default(),
        &mut events,
    )
    .unwrap_err();
    assert_eq!(refused.code, "NotFound");
}

#[test]
fn missing_dependency_blocks_as_lost() {
    let mut fake = Fake::default();
    fake.add(None, node("project:lab/app", &["store:lab"]));
    let (report, _) = walk(&fake, "project:lab/app", false);
    assert_eq!(
        report.root.verdict,
        blocked("store:lab", Status::NotChecked)
    );
    assert!(fake.probed().is_empty());
}

// ---- one level and full ----

fn small_home() -> Fake {
    let mut fake = Fake::default();
    fake.add(None, node("home", &[]))
        .add(Some("home"), node("machine:m", &[]))
        .add(Some("machine:m"), node("sandbox:s", &["machine:m"]))
        .add(
            Some("sandbox:s"),
            node("daemon:s/lab", &["sandbox:s", "store:lab"]),
        )
        .add(Some("home"), node("store:lab", &[]))
        .add(Some("store:lab"), node("project:lab/app", &["store:lab"]))
        .add(Some("home"), node("bucket:b", &[]));
    fake
}

#[test]
fn one_level_probes_the_node_and_its_children() {
    let fake = small_home();
    let (report, _) = walk(&fake, "home", false);
    assert_eq!(
        children(&report.root),
        ["machine:m", "store:lab", "bucket:b"]
    );
    for child in &report.root.children {
        assert!(child.children.is_empty(), "{} was expanded", child.node.id);
        assert_eq!(child.rollup, None);
    }
    assert_eq!(fake.listed(), ["home"]);
    assert_eq!(report.root.rollup.unwrap().count(Status::Ok), 4);
    let mut probed = fake.probed();
    probed.sort();
    assert_eq!(probed, ["bucket:b", "home", "machine:m", "store:lab"]);
}

#[test]
fn full_walks_every_level() {
    let fake = small_home();
    let (report, _) = walk(&fake, "home", true);
    let daemon = find(&report.root, "daemon:s/lab");
    assert_eq!(daemon.verdict, Verdict::ok());
    assert_eq!(
        children(find(&report.root, "store:lab")),
        ["project:lab/app"]
    );
    let machine = find(&report.root, "machine:m").rollup.unwrap();
    assert_eq!(machine.count(Status::Ok), 3);
    assert_eq!(report.root.rollup.unwrap().count(Status::Ok), 7);
    // the Store was probed once, for the daemon, though listed later
    let probed = fake.probed();
    assert_eq!(probed.iter().filter(|at| *at == "store:lab").count(), 1);
}

// ---- machines in parallel ----

#[test]
fn parallel_machines_come_back_in_order() {
    let mut fake = Fake::default();
    fake.add(None, node("home", &[]));
    let names = ["m1", "m2", "m3", "m4", "m5", "m6"];
    for (at, name) in names.iter().enumerate() {
        let machine = format!("machine:{name}");
        let sandbox = format!("sandbox:s{name}");
        fake.add(Some("home"), node(&machine, &[]))
            .add(Some(&machine), node(&sandbox, &[machine.as_str()]));
        let slower = u64::try_from(names.len() - at).unwrap();
        fake.delay
            .insert(id(&machine), Duration::from_millis(10 * slower));
    }
    fake.add(Some("home"), node("store:lab", &[]));

    let (report, events) = walk(&fake, "home", true);
    let mut expected: Vec<String> = names.iter().map(|m| format!("machine:{m}")).collect();
    expected.push("store:lab".to_owned());
    assert_eq!(children(&report.root), expected);
    for (machine, name) in report.root.children.iter().zip(names) {
        assert_eq!(children(machine), [format!("sandbox:s{name}")]);
    }
    assert_eq!(events.len(), 1 + 6 * 2 + 1);
}

#[test]
fn at_most_four_machines_at_once() {
    let mut fake = Fake {
        gate: Some(Gate::default()),
        ..Fake::default()
    };
    fake.add(None, node("home", &[]));
    for at in 1..=9 {
        fake.add(Some("home"), node(&format!("machine:m{at}"), &[]));
    }
    let (report, _) = walk(&fake, "home", false);
    assert_eq!(report.root.children.len(), 9);
    let gate = fake.gate.as_ref().unwrap();
    assert_eq!(gate.most.load(Ordering::SeqCst), 4);
}

// ---- doctor.sandbox answers ----

#[test]
fn remote_answer_gives_the_sandbox_subtree() {
    let mut fake = Fake::default();
    fake.add(None, node("machine:docker", &[]))
        .add(
            Some("machine:docker"),
            node("sandbox:sb", &["machine:docker"]),
        )
        .add(Some("sandbox:sb"), node("daemon:sb/lab", &["sandbox:sb"]))
        .add(
            Some("daemon:sb/lab"),
            node("workspace:sb:w1", &["daemon:sb/lab"]),
        )
        .add(
            Some("daemon:sb/lab"),
            node("workspace:sb:w2", &["daemon:sb/lab"]),
        )
        .add(
            Some("machine:docker"),
            node("sandbox:sc", &["machine:docker"]),
        )
        .add(Some("sandbox:sc"), node("daemon:sc/lab", &["sandbox:sc"]));
    let phase = Verdict::found(Status::Warning, "daemon.phase", "starting");
    let activity = Verdict::found(Status::Error, "workspace.activity", "uncertain outcome");
    fake.remote.insert(
        id("sandbox:sb"),
        Ok(vec![
            (node("sandbox:sb", &[]), Verdict::ok()),
            (node("daemon:sb/lab", &[]), phase.clone()),
            (node("workspace:sb:w1", &[]), activity.clone()),
            (
                node("workspace:sb:unrecorded", &["daemon:sb/lab"]),
                Verdict::found(Status::Error, "workspace.listed", "no record names it"),
            ),
        ]),
    );
    fake.remote.insert(id("sandbox:sc"), Err(Reason::Lost));

    let (report, _) = walk(&fake, "machine:docker", true);
    assert_eq!(fake.probed(), ["machine:docker"]);
    let asked = fake.asked.lock().unwrap().clone();
    assert_eq!(asked, [id("sandbox:sb"), id("sandbox:sc")]);
    assert_eq!(find(&report.root, "sandbox:sb").verdict, Verdict::ok());
    assert_eq!(find(&report.root, "daemon:sb/lab").verdict, phase);
    assert_eq!(find(&report.root, "workspace:sb:w1").verdict, activity);
    assert_eq!(
        find(&report.root, "workspace:sb:unrecorded").verdict.check,
        Some("workspace.listed")
    );
    assert_eq!(
        find(&report.root, "workspace:sb:w2").verdict,
        Verdict::unchecked(Reason::Lost, None)
    );
    let silent = find(&report.root, "sandbox:sc");
    assert_eq!(silent.verdict, Verdict::unchecked(Reason::Lost, None));
    assert!(silent.children.is_empty());
    assert!(!fake.listed().contains(&"sandbox:sc".to_owned()));
}

#[test]
fn a_complete_remote_workspace_list_clears_the_failed_record_list() {
    let mut fake = Fake::default();
    let sandbox = node("sandbox:sb", &[]);
    let daemon = node("daemon:sb/lab", &["sandbox:sb"]);
    let workspace = node("workspace:sb:w1", &["daemon:sb/lab"]);
    fake.add(None, sandbox.clone())
        .add(Some("sandbox:sb"), daemon.clone());
    fake.not_listed
        .insert(daemon.id.clone(), vec![Kind::Workspace]);
    fake.remote.insert(
        sandbox.id.clone(),
        Ok(vec![
            (sandbox, Verdict::ok()),
            (daemon, Verdict::ok()),
            (workspace, Verdict::ok()),
        ]),
    );

    let (report, _) = walk(&fake, "sandbox:sb", true);
    let daemon = find(&report.root, "daemon:sb/lab");
    assert_eq!(children(daemon), ["workspace:sb:w1"]);
    assert!(daemon.not_listed.is_empty());
    assert!(!FailOn::NotChecked.fails(answer::status(&report)));
}

// ---- cancel and progress ----

#[test]
fn cancel_gives_partial_tree() {
    let flag = Arc::new(AtomicBool::new(false));
    let mut fake = Fake {
        cancel_at: Some((id("sandbox:a"), Arc::clone(&flag))),
        ..Fake::default()
    };
    fake.add(None, node("machine:m", &[]));
    for name in ["a", "b", "c"] {
        let sandbox = format!("sandbox:{name}");
        fake.add(Some("machine:m"), node(&sandbox, &["machine:m"]))
            .add(
                Some(&sandbox),
                node(&format!("daemon:{name}/lab"), &[sandbox.as_str()]),
            );
    }
    let options = Options {
        full: true,
        cancel: Some(flag),
        ..Options::default()
    };
    let (report, events) = walk_with(&fake, "machine:m", &options);
    assert_eq!(fake.probed(), ["machine:m", "sandbox:a"]);
    assert_eq!(
        children(&report.root),
        ["sandbox:a", "sandbox:b", "sandbox:c"]
    );
    // sandbox:a was probed before the cancel: its daemons were never
    // listed, so they count as one not_checked below it
    let a = find(&report.root, "sandbox:a");
    assert_eq!(a.verdict, Verdict::ok());
    assert!(a.children.is_empty());
    assert_eq!(a.not_listed, [Kind::Daemon]);
    assert_eq!(a.rollup.as_ref().unwrap().count(Status::NotChecked), 1);
    let cancelled = Verdict::unchecked(Reason::Cancelled, None);
    assert_eq!(find(&report.root, "sandbox:b").verdict, cancelled);
    assert_eq!(find(&report.root, "sandbox:c").verdict, cancelled);
    assert_eq!(
        report
            .root
            .rollup
            .as_ref()
            .unwrap()
            .count(Status::NotChecked),
        3
    );
    assert_eq!(answer::status(&report), Status::NotChecked);
    assert_eq!(events.len(), 2, "cancelled nodes send no progress");
}

#[test]
fn cancel_during_the_root_probe_is_not_ok() {
    let flag = Arc::new(AtomicBool::new(false));
    let mut fake = Fake {
        cancel_at: Some((id("sandbox:a"), Arc::clone(&flag))),
        ..Fake::default()
    };
    fake.add(None, node("sandbox:a", &[]))
        .add(Some("sandbox:a"), node("daemon:a/lab", &["sandbox:a"]));
    let options = Options {
        full: true,
        cancel: Some(flag),
        ..Options::default()
    };
    let (report, _) = walk_with(&fake, "sandbox:a", &options);
    assert_eq!(fake.probed(), ["sandbox:a"]);
    assert_eq!(report.root.verdict, Verdict::ok());
    assert_eq!(report.root.not_listed, [Kind::Daemon]);
    assert_eq!(answer::status(&report), Status::NotChecked);
}

#[test]
fn one_progress_event_per_finished_node_in_order() {
    let mut fake = Fake::default();
    fake.add(None, node("machine:m", &[]))
        .add(Some("machine:m"), node("worker:m", &["machine:m"]))
        .add(
            Some("machine:m"),
            node("sandbox:s", &["machine:m", "worker:m"]),
        )
        .add(Some("sandbox:s"), node("daemon:s/lab", &["sandbox:s"]))
        .add(
            Some("daemon:s/lab"),
            node("workspace:s:w", &["daemon:s/lab"]),
        )
        .verdict(
            "workspace:s:w",
            Verdict::found(Status::Error, "workspace.root", "silent"),
        );
    let (_, events) = walk(&fake, "machine:m", true);
    let progress: Vec<&SdkValue> = (events.iter())
        .map(|event| event.get("progress").expect("a progress event"))
        .collect();
    let phases: Vec<&str> = (progress.iter())
        .map(|event| event.get_text("phase").unwrap())
        .collect();
    assert_eq!(
        phases,
        ["self", "workers", "sandboxes", "daemons", "workspaces"]
    );
    let done: Vec<i64> = progress
        .iter()
        .map(|e| e.get_int("done").unwrap())
        .collect();
    assert_eq!(done, [1, 2, 3, 4, 5]);
    for event in &progress {
        assert!(event.get_int("total").unwrap() >= event.get_int("done").unwrap());
    }
    assert_eq!(progress[4].get_int("total"), Some(5));
    let last = progress[4].get("node").unwrap();
    assert_eq!(last.get_text("id"), Some("workspace:s:w"));
    assert_eq!(last.get_text("workspace"), Some("s:w"));
    assert_eq!(last.get_text("status"), Some("error"));
    assert_eq!(last.get_text("check"), Some("workspace.root"));
}

// ---- a thread the OS refused ----

/// In the copy: the walk under the limit, then the same once the limit is
/// gone.
fn machines_copy(copy: &thread_limit::Copy) {
    let fake = three_machines();
    copy.ready();
    let (report, events) = walk(&fake, "home", true);
    copy.limited(format!(
        "{} probed={} events={}",
        machines(&report),
        fake.probed().len(),
        events.len()
    ));
    let (report, events) = walk(&fake, "home", true);
    copy.restored(format!(
        "{} probed={} events={}",
        machines(&report),
        fake.probed().len(),
        events.len()
    ));
}

/// A home with three machines, each with a worker.
fn three_machines() -> Fake {
    let mut fake = Fake::default();
    fake.add(None, node("home", &[]));
    for name in ["one", "two", "three"] {
        let machine = format!("machine:{name}");
        fake.add(Some("home"), node(&machine, &[]))
            .add(Some(&machine), node(&format!("worker:{name}"), &[&machine]));
    }
    fake
}

/// The home's three machines, each its status (and reason when it has no
/// verdict), then how many of their workers were walked.
fn machines(report: &Report) -> String {
    let mut said = Vec::new();
    let mut workers = 0;
    for name in ["one", "two", "three"] {
        let machine = find(&report.root, &format!("machine:{name}"));
        said.push(match &machine.verdict.reason {
            Some(reason) => format!("{:?}:{reason:?}", machine.verdict.status),
            None => format!("{:?}", machine.verdict.status),
        });
        workers += usize::from(walked(&report.root, &format!("worker:{name}")));
    }
    format!("machines={} workers={workers}", said.join(","))
}

#[test]
fn thread_limit_machines_no_thread_walks_are_not_checked_busy_and_walked_once_threads_are_admitted()
{
    if let Some(copy) = thread_limit::copy("doctor-machines") {
        return machines_copy(&copy);
    }
    let token = std::env::temp_dir().join(format!("layerfs-doctor-threads-{}", std::process::id()));
    std::fs::create_dir_all(&token).unwrap();
    let Some(mut parent) = thread_limit::Parent::start(
        "doctor-machines",
        "walk::thread_limit_machines_no_thread_walks_are_not_checked_busy_and_walked_once_threads_are_admitted",
        &token,
    ) else {
        eprintln!("NOT_RUN thread_limit: only Linux, through prlimit, denies a copy its threads");
        let _ = std::fs::remove_dir_all(&token);
        return;
    };
    parent.deny();
    let line = parent.limited();
    assert_eq!(
        line,
        "machines=NotChecked:Busy,NotChecked:Busy,NotChecked:Busy workers=0 probed=1 events=4",
        "{line}"
    );
    let line = parent.restored();
    assert_eq!(
        line, "machines=Ok,Ok,Ok workers=3 probed=8 events=7",
        "{line}"
    );
    parent.finish();
    let _ = std::fs::remove_dir_all(&token);
}

/// layerfs-project#542: `daemon.login` is retired. A daemon that is fine
/// stays fine, whether it was probed here or its Sandbox's worker answered
/// for it, even when the home's records still hold the retired
/// `dial_revision` of an earlier build.
#[test]
fn a_daemon_beside_a_retired_dial_revision_is_fine() {
    let t = SdkValue::text;
    let home = std::env::temp_dir().join(format!("doctor-walk-login-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    layerfs_home::disk::private_dir(&home).unwrap();
    let store = SdkValue::map([
        ("kind", t("postgresql")),
        ("url", t("postgresql://db.test/app")),
        ("user", t("alice")),
        ("dial_revision", t("r1")),
    ]);
    let daemon = SdkValue::map([("store", t("shop")), ("state", t("started"))]);
    let sandbox = SdkValue::map([
        ("layout", SdkValue::Int(5)),
        ("machine", t("docker")),
        ("id", t("sb")),
        ("daemons", SdkValue::List(vec![daemon])),
    ]);
    let paths = [
        (
            layerfs_home::disk::paths::store_record(&home, "shop"),
            store,
        ),
        (
            layerfs_home::disk::paths::sandbox_record(&home, "sb"),
            sandbox,
        ),
    ];
    for (path, record) in &paths {
        layerfs_home::disk::write_entity(path, record).unwrap();
    }
    for remote in [false, true] {
        let (sandbox, daemon) = (node("sandbox:sb", &[]), node("daemon:sb/shop", &[]));
        let mut fake = Fake::default();
        fake.add(None, sandbox.clone())
            .add(Some("sandbox:sb"), daemon.clone());
        if remote {
            let answer = vec![(sandbox.clone(), Verdict::ok()), (daemon, Verdict::ok())];
            fake.remote.insert(sandbox.id, Ok(answer));
        }
        let mut sink = |_| {};
        let mut events = Events::new(&mut sink);
        let options = Options {
            full: true,
            ..Options::default()
        };
        let report = run_with(&fake, &home, &id("sandbox:sb"), &options, &mut events).unwrap();
        let verdict = &find(&report.root, "daemon:sb/shop").verdict;
        let found = (verdict.status, verdict.check);
        assert_eq!(found, (Status::Ok, None), "{remote}");
    }
    std::fs::remove_dir_all(home).unwrap();
}
