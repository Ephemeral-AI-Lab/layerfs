//! The Sandbox probe (`sandbox.runtime`, `sandbox.network`; the cases of
//! today's `live_runtime.rs` on fixtures: a gone runtime, a reused forward
//! pid, a missing worker record, a worker that refuses), and
//! `doctor.sandbox` (`remote.rs`): which Sandboxes are asked of a worker,
//! the worker's side over a fixture root, the answer's wire form both ways,
//! and an answer that is lost, unreadable or from a worker of another
//! build.
use crate::probe_daemon::fake::{self, home, id, local_record, probe_of, recorded, serve, t};
use layerfs_home::disk::{paths, write_entity, write_record};
use layerfs_home::record::process;
use layerfs_inspect::doctor::probe::{daemon, remote, sandbox, workspace, Options, Probe};
use layerfs_inspect::doctor::verdict::{Blocked, Reason, Status, Verdict};
use layerfs_inspect::node::kind::{Id, Kind};
use layerfs_inspect::node::Node;
use layerfs_protocol::sdk::SdkValue;
use std::net::TcpListener;
use std::path::Path;
use std::time::{Duration, Instant};

fn probe(home: &Path) -> Verdict {
    probe_of(home, Kind::Sandbox, "sb", None, sandbox::probe)
}

fn runtime(verdict: &Verdict) {
    assert_eq!(verdict.status, Status::Error, "{verdict:?}");
    assert_eq!(verdict.check, Some("sandbox.runtime"), "{verdict:?}");
    assert!(verdict.message.is_some(), "{verdict:?}");
    assert!(verdict.remedy.is_none(), "{verdict:?}");
    assert!(verdict.no_fix_reason.is_some(), "{verdict:?}");
}

/// Machine `vm1`, a Lima VM that runs, whose calls run in its worker.
fn vm1(home: &Path) {
    write_entity(
        &paths::machine_record(home, "vm1"),
        &SdkValue::map([
            ("platform", t("lima")),
            ("vm_name", t("layerfs-test-vm1")),
            ("state", t("running")),
        ]),
    )
    .unwrap();
}

/// A forward on `vm1` to `address`, carried by this process with start
/// time `start`.
fn forwarded(home: &Path, address: &str, start: &str) {
    vm1(home);
    let (_, boot) = process::me().unwrap();
    fake::sandbox(
        home,
        "vm1",
        SdkValue::map([(
            "forward",
            SdkValue::map([
                ("address", t(address)),
                ("machine", t("vm1")),
                ("pid", SdkValue::Int(std::process::id().into())),
                ("pid_start", t(start)),
                ("pid_boot", t(&format!("{boot:032x}"))),
            ]),
        )]),
    );
}

#[test]
fn a_runtime_that_is_the_recorded_process_is_ok() {
    let home = home();
    assert_eq!(probe(&home), Verdict::ok());
    // a native environment is folders only, with no process of its own
    fake::sandbox(
        &home,
        layerfs_home::names::HOST_MACHINE,
        SdkValue::map([("runtime", t("process"))]),
    );
    assert_eq!(probe(&home), Verdict::ok());
}

#[test]
fn a_gone_runtime_is_sandbox_runtime_and_says_what_removing_it_loses() {
    let home = home();
    // a real process that has ended: its pid is recorded, nothing runs there
    let mut child = std::process::Command::new("true").spawn().unwrap();
    let pid = child.id();
    child.wait().unwrap();
    let (_, boot) = process::me().unwrap();
    fake::sandbox(
        &home,
        layerfs_home::names::HOST_MACHINE,
        SdkValue::map([
            ("runtime", t("process")),
            ("pid", SdkValue::Int(pid.into())),
            ("start", t("1")),
            ("boot", t(&format!("{boot:032x}"))),
        ]),
    );
    recorded(&home, &id(1), "agent");
    let verdict = probe(&home);
    runtime(&verdict);
    let message = verdict.message.as_deref().unwrap();
    assert!(
        message.contains("loses the uncommitted changes of its 1 recorded Workspace(s)"),
        "{message}"
    );
    assert_eq!(verdict.evidence.get_int("pid"), Some(i64::from(pid)));
    assert_eq!(verdict.evidence.get_int("workspaces_recorded"), Some(1));
    assert_eq!(
        verdict.evidence.get_text("observed"),
        Some("ended_or_changed")
    );
}

#[test]
fn a_runtime_with_no_complete_identity_is_not_checked() {
    let home = home();
    fake::sandbox(
        &home,
        layerfs_home::names::HOST_MACHINE,
        SdkValue::map([("runtime", t("process")), ("pid", SdkValue::Int(1))]),
    );
    let verdict = probe(&home);
    assert_eq!(verdict.status, Status::NotChecked, "{verdict:?}");
    assert_eq!(verdict.reason, Some(Reason::Lost));
    assert_eq!(verdict.check, Some("sandbox.runtime"));
    assert_eq!(
        verdict.evidence.get("pid_present"),
        Some(&SdkValue::Bool(true))
    );
    assert_eq!(
        verdict.evidence.get("start_present"),
        Some(&SdkValue::Bool(false))
    );
}

#[test]
fn a_record_with_no_runtime_is_sandbox_runtime() {
    let home = home();
    fake::sandbox_with(
        &home,
        layerfs_home::names::HOST_MACHINE,
        local_record(),
        false,
    );
    let verdict = probe(&home);
    runtime(&verdict);
    assert_eq!(verdict.evidence.get_text("runtime"), Some("none_recorded"));
}

#[test]
fn a_sandbox_whose_machine_has_no_record_is_blocked_by_it() {
    let home = home();
    fake::sandbox(&home, "vm9", local_record());
    let verdict = probe(&home);
    assert_eq!(verdict.status, Status::NotChecked, "{verdict:?}");
    assert_eq!(
        verdict.blocked_by,
        Some(Blocked {
            by: Id::new(Kind::Machine, "vm9"),
            status: Status::Error,
        })
    );
}

#[test]
fn a_forward_is_checked_by_its_process_identity() {
    // its process runs: ok, and no worker is asked
    let home = home();
    let (start, _) = process::me().unwrap();
    forwarded(&home, "127.0.0.1:4001", &start.to_string());
    write_record(
        &paths::worker_record(&home, "vm1"),
        &SdkValue::map([("address", t("127.0.0.1:1")), ("secret", t("never-reveal"))]),
    )
    .unwrap();
    assert_eq!(probe(&home), Verdict::ok());
    // a reused pid: another start time
    forwarded(&home, "127.0.0.1:4001", &(start + 1).to_string());
    let verdict = probe(&home);
    runtime(&verdict);
    assert_eq!(verdict.evidence.get_text("cause"), Some("forward_process"));
    // a forward that names another machine
    let (_, boot) = process::me().unwrap();
    fake::sandbox(
        &home,
        "vm1",
        SdkValue::map([(
            "forward",
            SdkValue::map([
                ("address", t("127.0.0.1:4001")),
                ("machine", t("vm2")),
                ("pid_boot", t(&format!("{boot:032x}"))),
            ]),
        )]),
    );
    let verdict = probe(&home);
    runtime(&verdict);
    assert_eq!(
        verdict.evidence.get_text("cause"),
        Some("forward_incomplete")
    );
    assert!(!format!("{verdict:?}").contains("never-reveal"));
}

// ---------------------------------------------------------------- remote

/// [`remote::remote`] of Sandbox `sb` in `home`.
fn ask(home: &Path) -> Option<Result<Vec<(Node, Verdict)>, Reason>> {
    let node = Node::new(Id::new(Kind::Sandbox, "sb"));
    let options = Options::default();
    remote::remote(&Probe {
        home,
        node: &node,
        options: &options,
        deadline: Instant::now() + Duration::from_secs(2),
    })
}

/// A worker for `vm1` that authenticates with `protocol` and answers its
/// one request with `answer`; the request's arguments, when one came.
fn worker(
    home: &Path,
    protocol: Option<i64>,
    answer: SdkValue,
) -> std::thread::JoinHandle<Option<SdkValue>> {
    use layerfs_machine::route::{read_frame_within, write_frame, MAX_HELLO};
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    write_record(
        &paths::worker_record(home, "vm1"),
        &SdkValue::map([("address", t(&address)), ("secret", t("worker-secret"))]),
    )
    .unwrap();
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let timeout = Some(Duration::from_secs(2));
        stream.set_read_timeout(timeout).unwrap();
        stream.set_write_timeout(timeout).unwrap();
        assert!(read_frame_within(&mut stream, MAX_HELLO).unwrap().is_some());
        let hello = SdkValue::map([
            ("ready", SdkValue::Bool(true)),
            ("protocol", protocol.map_or(SdkValue::Null, SdkValue::Int)),
        ]);
        write_frame(&mut stream, &hello).unwrap();
        let Ok(Some(request)) = read_frame_within(&mut stream, 64 * 1024) else {
            return None;
        };
        assert_eq!(request.get_text("op"), Some("doctor.sandbox"));
        let args = request.get("args").unwrap();
        assert_eq!(args.get_text("name"), Some("sb"));
        assert!(args.get_int("timeout_ms").is_some_and(|ms| ms > 0));
        let args = args.clone();
        write_frame(&mut stream, &SdkValue::map([("value", answer)])).unwrap();
        Some(args)
    })
}

fn on_vm1(home: &Path) {
    vm1(home);
    fake::sandbox(home, "vm1", SdkValue::Null);
}

#[test]
fn sandboxes_whose_calls_run_here_are_not_asked_of_a_worker() {
    let home = home();
    assert!(ask(&home).is_none());
    forwarded(&home, "127.0.0.1:4001", "0");
    assert!(ask(&home).is_none());
}

#[test]
fn no_worker_record_or_a_worker_of_another_build_blocks_the_sandbox() {
    let home = home();
    on_vm1(&home);
    let by = Some(Blocked {
        by: Id::new(Kind::Worker, "vm1"),
        status: Status::Error,
    });
    let nodes = ask(&home).unwrap().unwrap();
    assert_eq!(nodes.len(), 1);
    assert_eq!(nodes[0].0.id, Id::new(Kind::Sandbox, "sb"));
    assert_eq!(nodes[0].1.blocked_by, by);
    // another protocol: nothing is sent
    let server = worker(&home, Some(0), SdkValue::Null);
    let nodes = ask(&home).unwrap().unwrap();
    assert_eq!(nodes[0].1.blocked_by, by);
    assert!(
        server.join().unwrap().is_none(),
        "a request reached a worker of another build"
    );
}

#[test]
fn a_worker_that_does_not_answer_or_answers_unreadably_leaves_the_sandbox_lost() {
    let home = home();
    on_vm1(&home);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    drop(listener);
    write_record(
        &paths::worker_record(&home, "vm1"),
        &SdkValue::map([("address", t(&address)), ("secret", t("s"))]),
    )
    .unwrap();
    assert_eq!(ask(&home), Some(Err(Reason::Lost)));
    // today's report shape is not node verdicts
    let old = SdkValue::map([
        ("checks", SdkValue::List(Vec::new())),
        ("listing", t("not_asked")),
        ("workspaces", SdkValue::List(Vec::new())),
    ]);
    let protocol = Some(layerfs_machine::route::PROTOCOL);
    let server = worker(&home, protocol, old);
    assert_eq!(ask(&home), Some(Err(Reason::Lost)));
    assert!(server.join().unwrap().is_some());
}

#[test]
fn a_worker_s_node_verdicts_are_the_sandbox_s_subtree() {
    let home = home();
    on_vm1(&home);
    let daemon = Node::new(Id::new(Kind::Daemon, "sb/s"));
    let answer = remote::encode(&[
        (Node::new(Id::new(Kind::Sandbox, "sb")), Verdict::ok()),
        (
            daemon.clone(),
            Verdict::found(Status::Error, "daemon.store_session", "quarantined").no_fix("none"),
        ),
    ]);
    let protocol = Some(layerfs_machine::route::PROTOCOL);
    let server = worker(&home, protocol, answer);
    let nodes = ask(&home).unwrap().unwrap();
    let args = server.join().unwrap().unwrap();
    assert_eq!(
        args.get("node"),
        None,
        "a Sandbox's request is its whole subtree"
    );
    // with the Stores this home records daemons of
    assert_eq!(args.get("stores"), Some(&SdkValue::List(vec![t("s")])));
    assert_eq!(nodes.len(), 2);
    assert_eq!(nodes[1].0, daemon);
    assert_eq!(nodes[1].1.check, Some("daemon.store_session"));
}

/// A subtree with each verdict shape: ok, a finding with evidence, blocked,
/// not checked for a reason, and a node with fields and dependencies.
fn sample() -> Vec<(Node, Verdict)> {
    let mut daemon = Node::new(Id::new(Kind::Daemon, "sb/s"));
    daemon.fields = vec![
        ("sandbox".to_owned(), t("sb")),
        ("store".to_owned(), t("s")),
        // a node's own state companions beside the verdict's
        ("reason".to_owned(), t("lost")),
    ];
    daemon.depends = vec![Id::new(Kind::Sandbox, "sb")];
    let workspace = |name: &str| Node::new(Id::new(Kind::Workspace, format!("sb:{name}")));
    vec![
        (Node::new(Id::new(Kind::Sandbox, "sb")), Verdict::ok()),
        (
            daemon,
            Verdict::found(Status::Error, "daemon.store_session", "stale")
                .evidence(SdkValue::map([("session", t("stale"))]))
                .no_fix("no call reopens it"),
        ),
        (
            workspace("a"),
            Verdict::blocked(Blocked {
                by: Id::new(Kind::Daemon, "sb/s"),
                status: Status::Error,
            }),
        ),
        (
            workspace("b"),
            Verdict::unchecked(Reason::Timeout, Some("workspace.listed")),
        ),
        (
            workspace("c"),
            Verdict::found(Status::Warning, "daemon.phase", "x").no_fix("y"),
        ),
    ]
}

#[test]
fn the_answer_round_trips() {
    let mut nodes = sample();
    // a check of another kind does not decode: keep the round trip to
    // well-formed ones
    nodes.pop();
    let wire = remote::encode(&nodes);
    let printed = layerfs_home::json::print(&wire);
    let reread = layerfs_home::json::parse(&printed).unwrap();
    assert_eq!(remote::decode("sb", &reread).unwrap(), nodes);
}

#[test]
fn an_answer_of_no_known_shape_does_not_decode() {
    let nodes = sample();
    // a check code of another kind
    assert!(remote::decode("sb", &remote::encode(&nodes)).is_err());
    let good = &nodes[..4];
    assert!(remote::decode("sb", &remote::encode(good)).is_ok());
    // another Sandbox's answer, or a node of another Sandbox
    assert!(remote::decode("other", &remote::encode(good)).is_err());
    let mut foreign = good.to_vec();
    foreign.push((Node::new(Id::new(Kind::Workspace, "x:a")), Verdict::ok()));
    assert!(remote::decode("sb", &remote::encode(&foreign)).is_err());
    // not a list, empty, a code this build does not know, a remedy
    assert!(remote::decode("sb", &SdkValue::Null).is_err());
    assert!(remote::decode("sb", &SdkValue::List(Vec::new())).is_err());
    let edit = |key: &str, value: SdkValue| {
        let SdkValue::List(mut items) = remote::encode(good) else {
            unreachable!()
        };
        items[1] = layerfs_home::disk::with_field(items[1].clone(), key, value);
        SdkValue::List(items)
    };
    assert!(remote::decode("sb", &edit("check", t("daemon.later"))).is_err());
    assert!(remote::decode("sb", &edit("status", t("fine"))).is_err());
    assert!(remote::decode("sb", &edit("remedy", SdkValue::map([("id", t("x"))]))).is_err());
    // a not_checked with both blocked_by and reason
    let both = edit("reason", t("timeout"));
    let SdkValue::List(mut items) = both else {
        unreachable!()
    };
    items[1] = layerfs_home::disk::with_field(items[1].clone(), "status", t("not_checked"));
    items[1] = layerfs_home::disk::with_field(
        items[1].clone(),
        "blocked_by",
        SdkValue::map([("sandbox", t("sb")), ("status", t("error"))]),
    );
    assert!(remote::decode("sb", &SdkValue::List(items)).is_err());
}

#[test]
fn the_worker_side_probes_the_sandbox_its_daemons_and_workspaces_from_its_root() {
    // the root is the worker's: its records name the Workspaces
    let root = home();
    recorded(&root, &id(1), "agent");
    recorded(&root, &id(9), "gone");
    let fake = fake::Fake {
        list: fake::List::Rows(vec![(1, "idle", true), (3, "uncertain", true)]),
        ..fake::Fake::default()
    };
    let (_, server) = serve(&root, fake);
    let args = SdkValue::map([("name", t("sb")), ("timeout_ms", SdkValue::Int(5000))]);
    let answer = remote::in_worker(&root, args).unwrap();
    // one session: the daemon's probe and its one list
    assert_eq!(server.join().unwrap(), 1);
    let nodes = remote::decode("sb", &answer).unwrap();
    let ids: Vec<String> = nodes.iter().map(|(node, _)| node.id.to_string()).collect();
    let stray = format!("workspace:sb:{}", id(3));
    assert_eq!(
        ids,
        [
            "sandbox:sb",
            "daemon:sb/s",
            &stray,
            "workspace:sb:agent",
            "workspace:sb:gone"
        ]
    );
    let of = |at: usize| &nodes[at].1;
    assert_eq!(of(0), &Verdict::ok());
    assert_eq!(of(1), &Verdict::ok());
    assert_eq!(of(2).check, Some("workspace.listed"), "{:?}", of(2));
    assert_eq!(of(3), &Verdict::ok());
    assert_eq!(of(4).check, Some("workspace.listed"), "{:?}", of(4));
    assert_eq!(nodes[3].0.depends, [Id::new(Kind::Daemon, "sb/s")]);
    assert_eq!(nodes[3].0.text("branch"), Some("main"));
}

/// A worker's own record of a Sandbox names no daemon (the home alone
/// writes `daemons`): its daemons are those its folder records and those
/// the caller's home records (`stores`). One it has no folder of is
/// `daemon.ended`, never missing from the answer (which the caller reads
/// as lost).
#[test]
fn a_worker_probes_the_daemons_its_folders_and_the_caller_record() {
    let root = home();
    // the worker's record, as a worker writes it: no `daemons`
    write_entity(
        &paths::sandbox_record(&root, "sb"),
        &SdkValue::map([
            ("layout", SdkValue::Int(5)),
            ("machine", t(layerfs_home::names::HOST_MACHINE)),
            ("environment", local_record()),
            ("id", t("sb")),
        ]),
    )
    .unwrap();
    let (_, server) = serve(&root, fake::Fake::default());
    write_record(
        &fake::keys_file(&root).with_file_name("record.json"),
        &SdkValue::map([("store", t("s"))]),
    )
    .unwrap();
    let args = SdkValue::map([
        ("name", t("sb")),
        ("timeout_ms", SdkValue::Int(5000)),
        ("stores", SdkValue::List(vec![t("gone")])),
    ]);
    let nodes = remote::decode("sb", &remote::in_worker(&root, args).unwrap()).unwrap();
    server.join().unwrap();
    let ids: Vec<String> = nodes.iter().map(|(node, _)| node.id.to_string()).collect();
    assert_eq!(ids, ["sandbox:sb", "daemon:sb/gone", "daemon:sb/s"]);
    assert_eq!(nodes[1].1.check, Some("daemon.ended"), "{:?}", nodes[1].1);
    assert_eq!(nodes[1].1.status, Status::Notice);
    assert_eq!(nodes[2].1, Verdict::ok());
    // a Store name that is no name is refused
    let args = SdkValue::map([
        ("name", t("sb")),
        ("timeout_ms", SdkValue::Int(5000)),
        ("stores", SdkValue::List(vec![t("../x")])),
    ]);
    assert!(remote::in_worker(&root, args).is_err());
}

#[test]
fn nodes_past_the_worker_s_deadline_are_not_checked_timeout() {
    let root = home();
    recorded(&root, &id(1), "agent");
    let nodes = remote::subtree(&root, "sb", Instant::now());
    assert_eq!(nodes[0].1.reason, Some(Reason::Timeout), "{nodes:?}");
    // its daemon waits on it; a blocked daemon's Workspaces are not listed
    assert_eq!(nodes.len(), 2, "{nodes:?}");
    assert_eq!(
        nodes[1].1.blocked_by.as_ref().map(|b| b.by.clone()),
        Some(Id::new(Kind::Sandbox, "sb"))
    );
    // a request with no name or timeout is refused
    let refused = remote::in_worker(&root, SdkValue::map([("name", t("sb"))]));
    assert_eq!(refused.unwrap_err().code, "InvalidInput");
}

#[test]
fn a_daemon_or_workspace_on_a_worker_machine_is_asked_of_its_worker_alone() {
    // a doctor of the daemon or Workspace itself (or the walk probing one
    // on its own) sends one request scoped to it, within its budget
    let home = home();
    on_vm1(&home);
    let daemon_node = Node::new(Id::new(Kind::Daemon, "sb/s"));
    let found = Verdict::found(Status::Error, "daemon.store_session", "stale").no_fix("none");
    let answer = remote::encode(&[(daemon_node, found.clone())]);
    let protocol = Some(layerfs_machine::route::PROTOCOL);
    let server = worker(&home, protocol, answer);
    let verdict = probe_of(&home, Kind::Daemon, "sb/s", None, daemon::probe);
    assert_eq!(verdict, found);
    let args = server.join().unwrap().unwrap();
    assert_eq!(args.get_text("node"), Some("daemon:sb/s"));
    assert!(args.get_int("timeout_ms").is_some_and(|ms| ms <= 5000));
    // an answer about another node is lost, never taken for this one
    let other = remote::encode(&[(Node::new(Id::new(Kind::Workspace, "sb:x")), Verdict::ok())]);
    let server = worker(&home, protocol, other);
    let verdict = probe_of(&home, Kind::Workspace, "sb:agent", None, workspace::probe);
    assert_eq!(verdict.status, Status::NotChecked, "{verdict:?}");
    assert_eq!(verdict.reason, Some(Reason::Lost));
    let args = server.join().unwrap().unwrap();
    assert_eq!(args.get_text("node"), Some("workspace:sb:agent"));
    // no worker record: blocked by the worker, nothing dialled
    std::fs::remove_file(paths::worker_record(&home, "vm1")).unwrap();
    let verdict = probe_of(&home, Kind::Workspace, "sb:agent", None, workspace::probe);
    assert_eq!(
        verdict.blocked_by.map(|b| b.by),
        Some(Id::new(Kind::Worker, "vm1"))
    );
}

#[test]
fn the_worker_side_probes_one_node_when_asked_for_it() {
    let root = home();
    recorded(&root, &id(1), "agent");
    let fake = fake::Fake {
        list: fake::List::Rows(vec![(1, "uncertain", true)]),
        sessions: 2,
        ..fake::Fake::default()
    };
    let (_, server) = serve(&root, fake);
    let ask = |node: &str| {
        let args = SdkValue::map([
            ("name", t("sb")),
            ("timeout_ms", SdkValue::Int(5000)),
            ("node", t(node)),
        ]);
        remote::in_worker(&root, args).unwrap()
    };
    let daemon = Id::new(Kind::Daemon, "sb/s");
    assert_eq!(
        remote::decode_node(&daemon, &ask("daemon:sb/s")).unwrap(),
        Verdict::ok()
    );
    let agent = Id::new(Kind::Workspace, "sb:agent");
    let verdict = remote::decode_node(&agent, &ask("workspace:sb:agent")).unwrap();
    assert_eq!(verdict.check, Some("workspace.activity"), "{verdict:?}");
    assert_eq!(server.join().unwrap(), 1);
    // a node of another Sandbox, or a Sandbox, is refused
    for node in ["daemon:other/s", "sandbox:sb"] {
        let args = SdkValue::map([
            ("name", t("sb")),
            ("timeout_ms", SdkValue::Int(5000)),
            ("node", t(node)),
        ]);
        assert_eq!(
            remote::in_worker(&root, args).unwrap_err().code,
            "InvalidInput"
        );
    }
}
#[test]
fn a_worker_s_own_record_of_its_started_sandbox_is_ok_on_the_worker() {
    // the record the worker writes once the runtime started: a runtime id
    // and its place (a machine the worker's root has no record of), no `id`
    let root = home();
    let dir = paths::sandbox_dir(&root, "sb");
    std::fs::remove_file(paths::sandbox_record(&root, "sb")).unwrap();
    let environment = layerfs_sandbox::record::DaemonRecord::decode(&local_record()).unwrap();
    let facts = ["process".to_owned(), "fuse".to_owned(), "0".repeat(64)];
    let place = ("docker".to_owned(), "g".to_owned());
    layerfs_sandbox::record::discovery::write_started(
        &dir,
        "sb",
        (facts, environment),
        (Some(&place), true),
    )
    .unwrap();
    let on_worker = || probe_of(&root, Kind::Sandbox, "sb", None, sandbox::in_worker);
    assert_eq!(on_worker(), Verdict::ok());
    // a runtime that ended (its `id` null) is still none there
    let record = layerfs_sandbox::record::SandboxRecord::read(&root, "sb")
        .unwrap()
        .unwrap();
    record.ended().write(&root).unwrap();
    let verdict = on_worker();
    runtime(&verdict);
    assert_eq!(verdict.evidence.get_text("runtime"), Some("none_recorded"));
}
