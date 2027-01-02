//! Answers: the short form (`{"ok":true}`, or the nested path to each node
//! that is not `ok` or `notice`, with its `fix` line), the long form's
//! fields per §3.2 (rollup counts, remedy, `no_fix_reason`, `blocked_by`,
//! `reason`, `workspaces_not_listed`, `observed_at`, `took_ms`), the
//! report's status, and every `--fail-on` against every status.
use layerfs_inspect::doctor::answer::{self, Argv, FailOn};
use layerfs_inspect::doctor::remedy::{Remedy, Safety, Step};
use layerfs_inspect::doctor::verdict::{Blocked, Reason, Rollup, Status, Verdict};
use layerfs_inspect::doctor::walk::{Report, Walked};
use layerfs_inspect::node::kind::{Id, Kind};
use layerfs_inspect::node::Node;
use layerfs_protocol::sdk::SdkValue;

fn id(text: &str) -> Id {
    Id::parse(text).unwrap_or_else(|| panic!("not an id: {text}"))
}

fn text(value: &str) -> SdkValue {
    SdkValue::text(value)
}

/// A walked node with `children`, its rollup made as the walk makes it.
fn walked(at: &str, verdict: Verdict, children: Vec<Walked>) -> Walked {
    unlisted(at, verdict, children, Vec::new())
}

/// The same, with kinds whose list could not be read: each counts as one
/// `not_checked` in its rollup.
fn unlisted(at: &str, verdict: Verdict, children: Vec<Walked>, not_listed: Vec<Kind>) -> Walked {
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
        node: Node::new(id(at)),
        verdict,
        rollup,
        children,
        not_listed,
    }
}

fn report(root: Walked) -> Report {
    Report {
        root,
        observed_at_ms: 1_796_292_902_000,
        took_ms: 96,
    }
}

/// A synthetic mixed-safety sequence to test quoting and safety rollup.
fn remedy() -> Remedy {
    Remedy {
        id: "test.drop_then_list",
        steps: vec![
            Step {
                call: "store.repair-mount-holders",
                args: SdkValue::map([
                    ("project", text("lab/app")),
                    ("branch", text("main")),
                    ("action", text("drop")),
                    ("op", text("op 1")),
                    ("expect_dead", SdkValue::Bool(true)),
                ]),
                safety: Safety::Disruptive,
            },
            Step {
                call: "store.repair-mount-holders",
                args: SdkValue::map([
                    ("project", text("lab/app")),
                    ("branch", text("main")),
                    ("action", text("list")),
                ]),
                safety: Safety::Safe,
            },
        ],
        impact: "ends admission op 1".to_owned(),
        proven_by: "test::drop_then_list",
    }
}

/// A fake call table: `store.repair-mount-holders` only.
fn argv(step: &Step) -> Option<Vec<String>> {
    if step.call != "store.repair-mount-holders" {
        return None;
    }
    let arg = |key: &str| step.args.get_text(key).map(str::to_owned);
    let mut words = vec![
        "layerfs".to_owned(),
        "store".to_owned(),
        "repair-mount-holders".to_owned(),
        arg("project")?,
        arg("branch")?,
        arg("action")?,
    ];
    if let Some(op) = arg("op") {
        words.extend(["--op".to_owned(), op, "--expect-dead".to_owned()]);
    }
    Some(words)
}

fn no_argv(_: &Step) -> Option<Vec<String>> {
    None
}

const FIX: &str = "layerfs store repair-mount-holders lab/app main drop --op 'op 1' --expect-dead \
                   && layerfs store repair-mount-holders lab/app main list";

/// home ok
///   machine:docker   warning, no remedy
///     sandbox:sb     ok
///       daemon:sb/lab  error with a remedy; workspaces not listed
///     sandbox:sc     not_checked, blocked by worker:docker
///   machine:native   ok, with record fields
///   store:lab        notice
///     project:lab/app  not_checked, busy
///   bucket:b         ok
fn tree() -> Report {
    let daemon = unlisted(
        "daemon:sb/lab",
        Verdict::found(
            Status::Error,
            "daemon.store_session",
            "its Store session is stale",
        )
        .evidence(SdkValue::map([
            ("store", text("lab")),
            ("session", text("stale")),
        ]))
        .remedy(Some(remedy()), "unused"),
        Vec::new(),
        vec![Kind::Workspace],
    );
    let sandbox = walked("sandbox:sb", Verdict::ok(), vec![daemon]);
    let blocked = walked(
        "sandbox:sc",
        Verdict::blocked(Blocked {
            by: id("worker:docker"),
            status: Status::Error,
        }),
        Vec::new(),
    );
    let docker = walked(
        "machine:docker",
        Verdict::found(
            Status::Warning,
            "machine.daemon",
            "the daemon is of another build",
        )
        .evidence(SdkValue::map([("build", text("abc"))]))
        .no_fix("no proven call replaces it yet"),
        vec![sandbox, blocked],
    );
    let mut native = walked("machine:native", Verdict::ok(), Vec::new());
    native.node.fields = vec![
        ("machine".to_owned(), text("native")),
        ("kind".to_owned(), text("native")),
        ("state".to_owned(), text("ready")),
        ("reason".to_owned(), text("from the record")),
    ];
    let project = walked(
        "project:lab/app",
        Verdict::unchecked(Reason::Busy, Some("project.manifest")),
        Vec::new(),
    );
    let store = walked(
        "store:lab",
        Verdict::found(Status::Notice, "store.backup", "bucket b is behind")
            .evidence(SdkValue::map([("bucket", text("b"))])),
        vec![project],
    );
    let bucket = walked("bucket:b", Verdict::ok(), Vec::new());
    report(walked(
        "home",
        Verdict::ok(),
        vec![docker, native, store, bucket],
    ))
}

fn keys(value: &SdkValue) -> Vec<&str> {
    match value {
        SdkValue::Map(fields) => fields.iter().map(|(key, _)| key.as_str()).collect(),
        other => panic!("not a map: {other:?}"),
    }
}

fn entry<'a>(value: &'a SdkValue, list: &str, at: usize) -> &'a SdkValue {
    match value.get(list) {
        Some(SdkValue::List(items)) => &items[at],
        other => panic!("no list {list}: {other:?}"),
    }
}

// ---- short ----

#[test]
fn short_is_ok_when_every_node_is_ok_or_notice() {
    let report = report(walked(
        "store:lab",
        Verdict::ok(),
        vec![walked(
            "project:lab/app",
            Verdict::found(Status::Notice, "project.listed", "a stray entry"),
            Vec::new(),
        )],
    ));
    let expected = SdkValue::map([("ok", SdkValue::Bool(true))]);
    assert_eq!(answer::short(&report, &argv), expected);
}

#[test]
fn short_is_the_path_to_each_node_that_is_not() {
    let daemon = SdkValue::map([
        ("daemon", text("sb/lab")),
        ("id", text("daemon:sb/lab")),
        ("status", text("error")),
        ("check", text("daemon.store_session")),
        ("message", text("its Store session is stale")),
        ("fix", text(FIX)),
        ("workspaces_not_listed", SdkValue::Bool(true)),
    ]);
    let blocked = SdkValue::map([
        ("sandbox", text("sc")),
        ("id", text("sandbox:sc")),
        ("status", text("not_checked")),
        (
            "blocked_by",
            SdkValue::map([("worker", text("docker")), ("status", text("error"))]),
        ),
    ]);
    let docker = SdkValue::map([
        ("machine", text("docker")),
        ("id", text("machine:docker")),
        ("status", text("warning")),
        ("check", text("machine.daemon")),
        ("message", text("the daemon is of another build")),
        (
            "sandboxes",
            SdkValue::List(vec![
                SdkValue::map([
                    ("sandbox", text("sb")),
                    ("id", text("sandbox:sb")),
                    ("daemons", SdkValue::List(vec![daemon])),
                ]),
                blocked,
            ]),
        ),
    ]);
    let project = SdkValue::map([
        ("project", text("lab/app")),
        ("id", text("project:lab/app")),
        ("status", text("not_checked")),
        ("check", text("project.manifest")),
        ("reason", text("busy")),
    ]);
    let store = SdkValue::map([
        ("store", text("lab")),
        ("id", text("store:lab")),
        ("projects", SdkValue::List(vec![project])),
    ]);
    let expected = SdkValue::map([
        ("id", text("home")),
        ("machines", SdkValue::List(vec![docker])),
        ("stores", SdkValue::List(vec![store])),
    ]);
    assert_eq!(answer::short(&tree(), &argv), expected);
}

#[test]
fn short_has_no_fix_when_a_step_is_not_in_the_call_table() {
    let short = answer::short(&tree(), &no_argv);
    let docker = entry(&short, "machines", 0);
    let daemon = entry(entry(docker, "sandboxes", 0), "daemons", 0);
    assert_eq!(
        keys(daemon),
        [
            "daemon",
            "id",
            "status",
            "check",
            "message",
            "workspaces_not_listed"
        ]
    );
}

#[test]
fn short_of_a_bad_leaf_root() {
    let report = report(walked(
        "bucket:b",
        Verdict::found(Status::Error, "bucket.reach", "no answer"),
        Vec::new(),
    ));
    let expected = SdkValue::map([
        ("bucket", text("b")),
        ("id", text("bucket:b")),
        ("status", text("error")),
        ("check", text("bucket.reach")),
        ("message", text("no answer")),
    ]);
    assert_eq!(answer::short(&report, &argv), expected);
}

// ---- long ----

#[test]
fn long_root_has_rollup_observed_at_and_took_ms() {
    let long = answer::long(&tree(), &argv);
    assert_eq!(
        keys(&long),
        [
            "id",
            "status",
            "rollup",
            "observed_at",
            "took_ms",
            "machines",
            "stores",
            "buckets"
        ]
    );
    assert_eq!(long.get_text("status"), Some("ok"));
    // home, sb, native, bucket ok; store notice; docker warning; daemon
    // error; sc, the project and the daemon's unread Workspace list
    // not_checked; no zero counts
    let rollup = SdkValue::map([
        ("status", text("error")),
        ("ok", SdkValue::Int(4)),
        ("notice", SdkValue::Int(1)),
        ("warning", SdkValue::Int(1)),
        ("error", SdkValue::Int(1)),
        ("not_checked", SdkValue::Int(3)),
    ]);
    assert_eq!(long.get("rollup"), Some(&rollup));
    assert_eq!(long.get_text("observed_at"), Some("2026-12-03T10:15:02Z"));
    assert_eq!(long.get_int("took_ms"), Some(96));
    let sandbox = entry(entry(&long, "machines", 0), "sandboxes", 0);
    let rollup = SdkValue::map([
        ("status", text("error")),
        ("ok", SdkValue::Int(1)),
        ("error", SdkValue::Int(1)),
        ("not_checked", SdkValue::Int(1)),
    ]);
    assert_eq!(sandbox.get("rollup"), Some(&rollup));
    let daemon = entry(sandbox, "daemons", 0);
    let rollup = SdkValue::map([
        ("status", text("error")),
        ("error", SdkValue::Int(1)),
        ("not_checked", SdkValue::Int(1)),
    ]);
    assert_eq!(daemon.get("rollup"), Some(&rollup));
    assert_eq!(sandbox.get("observed_at"), None);
}

#[test]
fn long_fields_follow_the_status() {
    let long = answer::long(&tree(), &argv);
    let docker = entry(&long, "machines", 0);
    assert_eq!(
        keys(docker),
        [
            "machine",
            "id",
            "status",
            "rollup",
            "check",
            "message",
            "evidence",
            "remedy",
            "no_fix_reason",
            "sandboxes"
        ]
    );
    assert_eq!(docker.get("remedy"), Some(&SdkValue::Null));
    assert_eq!(
        docker.get_text("no_fix_reason"),
        Some("no proven call replaces it yet")
    );

    // ok: its record fields, but not the ones the doctor answers itself
    let native = entry(&long, "machines", 1);
    assert_eq!(keys(native), ["machine", "id", "kind", "state", "status"]);

    let daemon = entry(entry(docker, "sandboxes", 0), "daemons", 0);
    assert_eq!(
        keys(daemon),
        [
            "daemon",
            "id",
            "status",
            "rollup",
            "check",
            "message",
            "evidence",
            "remedy",
            "workspaces_not_listed"
        ]
    );
    assert_eq!(
        daemon.get("workspaces_not_listed"),
        Some(&SdkValue::Bool(true))
    );
    let words = |line: &str| {
        let words = line
            .split(' ')
            .map(|word| text(word.replace('_', " ").as_str()));
        SdkValue::List(words.collect())
    };
    let step = |action: &str, safety: &str| {
        let mut command = format!("layerfs store repair-mount-holders lab/app main {action}");
        let project = ("project", text("lab/app"));
        let branch = ("branch", text("main"));
        let verb = ("action", text(action));
        let args = if action == "drop" {
            command.push_str(" --op op_1 --expect-dead");
            SdkValue::map([
                project,
                branch,
                verb,
                ("op", text("op 1")),
                ("expect_dead", SdkValue::Bool(true)),
            ])
        } else {
            SdkValue::map([project, branch, verb])
        };
        SdkValue::map([
            ("call", text("store.repair-mount-holders")),
            ("args", args),
            ("argv", words(&command)),
            ("safety", text(safety)),
        ])
    };
    let expected = SdkValue::map([
        ("id", text("test.drop_then_list")),
        (
            "steps",
            SdkValue::List(vec![step("drop", "disruptive"), step("list", "safe")]),
        ),
        ("safety", text("disruptive")),
        ("impact", text("ends admission op 1")),
        ("proven_by", text("test::drop_then_list")),
    ]);
    assert_eq!(daemon.get("remedy"), Some(&expected));

    let blocked = entry(docker, "sandboxes", 1);
    assert_eq!(keys(blocked), ["sandbox", "id", "status", "blocked_by"]);

    let store = entry(&long, "stores", 0);
    assert_eq!(
        keys(store),
        ["store", "id", "status", "rollup", "check", "message", "evidence", "projects"]
    );
    let project = entry(store, "projects", 0);
    assert_eq!(
        keys(project),
        ["project", "id", "status", "check", "reason"]
    );
    assert_eq!(project.get_text("reason"), Some("busy"));

    let bucket = entry(&long, "buckets", 0);
    assert_eq!(keys(bucket), ["bucket", "id", "status"]);
}

#[test]
fn long_remedy_argv_is_null_without_the_call_table() {
    let long = answer::long(&tree(), &no_argv);
    let docker = entry(&long, "machines", 0);
    let daemon = entry(entry(docker, "sandboxes", 0), "daemons", 0);
    let remedy = daemon.get("remedy").unwrap();
    let step = entry(remedy, "steps", 0);
    assert_eq!(step.get("argv"), Some(&SdkValue::Null));
}

// ---- status and --fail-on ----

#[test]
fn status_is_the_root_rollup_or_its_own() {
    assert_eq!(answer::status(&tree()), Status::Error);
    let leaf = report(walked(
        "bucket:b",
        Verdict::found(Status::Warning, "bucket.credentials", "refused"),
        Vec::new(),
    ));
    assert_eq!(answer::status(&leaf), Status::Warning);
}

#[test]
fn fail_on_against_every_status() {
    use Status::{Error as E, NotChecked as NC, Notice as N, Ok as O, Warning as W};
    let fails: [(FailOn, &[Status]); 4] = [
        (FailOn::Never, &[]),
        (FailOn::Error, &[E]),
        (FailOn::Warning, &[E, W]),
        (FailOn::NotChecked, &[E, W, NC]),
    ];
    for (fail_on, failing) in fails {
        for status in [O, N, NC, W, E] {
            assert_eq!(
                fail_on.fails(status),
                failing.contains(&status),
                "--fail-on {} with {}",
                fail_on.word(),
                status.word()
            );
        }
        assert_eq!(FailOn::named(fail_on.word()), Some(fail_on));
    }
    assert_eq!(FailOn::default(), FailOn::Never);
    assert_eq!(FailOn::named("notice"), None);
}

/// `Argv` is the type the caller hands: a closure over its call table.
#[test]
fn argv_takes_a_closure() {
    let prefix = "layerfs".to_owned();
    let table = |step: &Step| Some(vec![prefix.clone(), step.call.replace('.', " ")]);
    let argv: &Argv<'_> = &table;
    let long = answer::long(&tree(), argv);
    let docker = entry(&long, "machines", 0);
    let daemon = entry(entry(docker, "sandboxes", 0), "daemons", 0);
    let step = entry(daemon.get("remedy").unwrap(), "steps", 1);
    let expected = SdkValue::List(vec![text("layerfs"), text("store repair-mount-holders")]);
    assert_eq!(step.get("argv"), Some(&expected));
}
