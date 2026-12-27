//! The home probe (layerfs-project#227 §2.3): `home.layout`,
//! `home.record` and `home.disk`, with fixture homes. Rewritten from
//! `records.rs`, `host.rs` and `host_legacy_home.rs`: their detection
//! assertions are kept; their free-text fix assertions are now
//! `no_fix_reason` assertions (no remedy is proven, D6); the record
//! fingerprint cases are gone with the fingerprint (§2.3); warnings for
//! what LayerFS sweeps (stale leases, partial copies, leftover run roots,
//! stale command records) are no finding. The probe writes nothing and
//! dials nothing.
use layerfs_home::disk::{paths, private_dir, write_entity, write_record};
use layerfs_home::names::HOST_MACHINE;
use layerfs_home::record::intent::Op;
use layerfs_inspect::doctor::probe::{self, Options, Probe};
use layerfs_inspect::doctor::verdict::{Reason, Status, Verdict};
use layerfs_inspect::node::kind::{Id, Kind};
use layerfs_inspect::node::Node;
use layerfs_protocol::sdk::SdkValue;
use std::collections::BTreeMap;
use std::net::TcpListener;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

static NEXT: AtomicU64 = AtomicU64::new(0);

/// A path for a new home (not made yet).
fn new_home(tag: &str) -> PathBuf {
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "layerfs-probe-home-{tag}-{}-{n}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn t(s: &str) -> SdkValue {
    SdkValue::text(s)
}

/// The home probe's verdict within `budget`.
fn within(home: &Path, budget: Duration) -> Verdict {
    let node = Node::new(Id::home());
    let options = Options::default();
    let probe = Probe {
        home,
        node: &node,
        options: &options,
        deadline: Instant::now() + budget,
    };
    probe::probe(&probe)
}

/// The home probe's verdict, which writes nothing in the home.
fn verdict(home: &Path) -> Verdict {
    let before = home.exists().then(|| tree(home));
    let found = within(home, probe::budget(Kind::Home));
    assert_eq!(
        before,
        home.exists().then(|| tree(home)),
        "the probe wrote in the home"
    );
    shape(&found);
    found
}

/// A verdict keeps the contract: ok has nothing else; a finding names a
/// check of the home, a message and evidence, and an error or warning has
/// no remedy (none is proven) and a `no_fix_reason`.
fn shape(found: &Verdict) {
    match found.status {
        Status::Ok => {
            assert_eq!(found.check, None, "{found:?}");
            assert_eq!(found.evidence, SdkValue::Null, "{found:?}");
        }
        Status::NotChecked => assert!(found.reason.is_some(), "{found:?}"),
        _ => {
            let check = found.check.unwrap();
            assert_eq!(
                probe::check_of(check).unwrap().kind,
                Kind::Home,
                "{found:?}"
            );
            assert!(probe::check_of(check)
                .unwrap()
                .statuses
                .contains(&found.status));
            assert!(found
                .message
                .as_deref()
                .is_some_and(|m| !m.is_empty() && !m.contains('\n')));
            assert_ne!(found.evidence, SdkValue::Null, "{found:?}");
            assert!(found.remedy.is_none(), "{found:?}");
            let reason = found.no_fix_reason.as_deref().unwrap_or_default();
            assert!(!reason.is_empty(), "{found:?}");
        }
    }
}

/// Asserts `found` is check `check` at `status`.
fn is(found: &Verdict, status: Status, check: &str) {
    assert_eq!(
        (found.status, found.check),
        (status, Some(check)),
        "{found:?}"
    );
}

/// The `home.record` findings: `(kind, name, message)`.
fn problems(found: &Verdict) -> Vec<(String, String, String)> {
    is(found, Status::Error, "home.record");
    let Some(SdkValue::List(items)) = found.evidence.get("problems") else {
        panic!("{found:?}")
    };
    let count = found.evidence.get_int("problems_count").unwrap();
    assert_eq!(count as usize, items.len(), "{found:?}");
    let text = |v: &SdkValue, k: &str| v.get_text(k).unwrap_or("").to_owned();
    (items.iter())
        .map(|p| (text(p, "kind"), text(p, "name"), text(p, "message")))
        .collect()
}

/// Every path under `dir` with its size, mtime and mode.
fn tree(dir: &Path) -> BTreeMap<PathBuf, (u64, i64, i64, u32)> {
    let mut found = BTreeMap::new();
    let mut stack = vec![dir.to_owned()];
    while let Some(path) = stack.pop() {
        let meta = std::fs::symlink_metadata(&path).unwrap();
        found.insert(
            path.clone(),
            (meta.len(), meta.mtime(), meta.mtime_nsec(), meta.mode()),
        );
        if meta.is_dir() {
            for entry in std::fs::read_dir(&path).unwrap() {
                stack.push(entry.unwrap().path());
            }
        }
    }
    found
}

fn sqlite(name: &str, machine: &str) -> Vec<(&'static str, SdkValue)> {
    vec![
        ("name", t(name)),
        ("kind", t("sqlite")),
        ("machine", t(machine)),
    ]
}

fn store(home: &Path, name: &str, fields: Vec<(&'static str, SdkValue)>) {
    let value = SdkValue::Map(fields.into_iter().map(|(n, v)| (n.to_owned(), v)).collect());
    write_entity(&paths::store_record(home, name), &value).unwrap();
}

fn host_machine(home: &Path, fields: Vec<(&'static str, SdkValue)>) {
    let mut all = vec![("name", t(HOST_MACHINE)), ("platform", t("host"))];
    all.extend(fields);
    let value = SdkValue::Map(all.into_iter().map(|(n, v)| (n.to_owned(), v)).collect());
    write_entity(&paths::machine_record(home, HOST_MACHINE), &value).unwrap();
}

fn op(uncertain: bool) -> SdkValue {
    SdkValue::map([
        ("id", t("op-00000000000000aa")),
        ("name", t("store.remove")),
        ("phase", t("retire")),
        ("args", SdkValue::Null),
        // a process id no kernel gives: its owner is gone
        ("owner", SdkValue::map([("pid", SdkValue::Int(0))])),
        ("started", SdkValue::Int(1)),
        ("updated", SdkValue::Int(1)),
        ("uncertain", SdkValue::Bool(uncertain)),
    ])
}

/// A home with `layerfs.json` of `layout` and a fixed id.
fn marked(layout: i64) -> PathBuf {
    let home = new_home("marked");
    private_dir(&home).unwrap();
    write_marker(&home, layout, "0123456789abcdef0123456789abcdef");
    home
}

fn write_marker(home: &Path, layout: i64, id: &str) {
    let file = SdkValue::map([("layout", SdkValue::Int(layout)), ("id", t(id))]);
    write_record(&home.join("layerfs.json"), &file).unwrap();
}

#[test]
fn a_clean_home_is_ok_and_unwritten() {
    let home = new_home("clean");
    layerfs_home::disk::open(&home).unwrap();
    store(&home, "shop", sqlite("shop", HOST_MACHINE));
    let project = SdkValue::map([("name", t("api"))]);
    write_entity(&paths::project_record(&home, "shop", "api"), &project).unwrap();
    let sandbox = SdkValue::map([
        ("name", t("sb")),
        ("project", t("shop/api")),
        ("machine", t(HOST_MACHINE)),
        ("id", t("sb")),
    ]);
    write_entity(&paths::sandbox_record(&home, "sb"), &sandbox).unwrap();
    host_machine(&home, vec![]);
    assert_eq!(verdict(&home), Verdict::ok());
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn a_home_that_does_not_exist_is_ok_and_stays_absent() {
    let home = new_home("absent");
    assert_eq!(verdict(&home), Verdict::ok());
    assert!(!home.exists());
}

/// The run root's ancestors are 0700, or 0701 once a namespaces Sandbox's
/// commands pass through them (layerfs-project#180); a folder its group
/// or others may list is an error naming both modes, with no chmod fix.
#[test]
fn a_home_folder_is_0700_or_0701_and_the_message_names_both() {
    let home = new_home("modes");
    layerfs_home::disk::open(&home).unwrap();
    host_machine(&home, vec![]);
    let run = paths::run_root(&home);
    std::fs::create_dir(&run).unwrap();
    std::fs::set_permissions(&run, std::fs::Permissions::from_mode(0o755)).unwrap();
    let ancestors = [
        home.join("machine"),
        paths::machine_dir(&home, HOST_MACHINE),
    ];
    for mode in [0o700, 0o701] {
        for folder in &ancestors {
            std::fs::set_permissions(folder, std::fs::Permissions::from_mode(mode)).unwrap();
        }
        assert_eq!(verdict(&home), Verdict::ok(), "{mode:o}");
    }
    std::fs::set_permissions(&ancestors[0], std::fs::Permissions::from_mode(0o755)).unwrap();
    let found = verdict(&home);
    let listed = problems(&found);
    assert_eq!(listed.len(), 1, "{found:?}");
    let message = found.message.as_deref().unwrap();
    for part in ["mode 0755", "0700", "0701"] {
        assert!(message.contains(part), "{part}: {message}");
    }
    assert!(!found
        .no_fix_reason
        .as_deref()
        .unwrap()
        .contains("chmod g-rwx"));
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn a_store_folder_others_may_pass_through_is_an_error() {
    // #534: the daemon refuses a Store folder with any group or other bit
    let home = new_home("store-0701");
    layerfs_home::disk::open(&home).unwrap();
    store(&home, "shop", sqlite("shop", HOST_MACHINE));
    host_machine(&home, vec![]);
    let dir = paths::store_dir(&home, "shop");
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o701)).unwrap();
    std::fs::set_permissions(home.join("store"), std::fs::Permissions::from_mode(0o701)).unwrap();
    let found = verdict(&home);
    let listed = problems(&found);
    assert_eq!(listed.len(), 1, "{found:?}");
    assert_eq!(
        (listed[0].0.as_str(), listed[0].1.as_str()),
        ("store", "shop")
    );
    assert_eq!(found.evidence.get_text("kind"), Some("store"));
    assert_eq!(found.evidence.get_text("name"), Some("shop"));
    assert!(listed[0].2.contains("0701"), "{found:?}");
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(verdict(&home), Verdict::ok());
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn a_symlinked_store_folder_is_an_error_that_does_not_change_the_target() {
    let home = new_home("store-link");
    layerfs_home::disk::open(&home).unwrap();
    let elsewhere = new_home("store-link-target");
    std::fs::create_dir(&elsewhere).unwrap();
    std::fs::set_permissions(&elsewhere, std::fs::Permissions::from_mode(0o700)).unwrap();
    let store = home.join("store");
    let _ = std::fs::remove_dir_all(&store);
    std::os::unix::fs::symlink(&elsewhere, &store).unwrap();
    let found = verdict(&home);
    let listed = problems(&found);
    assert_eq!(listed.len(), 1, "{found:?}");
    assert_eq!(listed[0].0, "home");
    assert!(listed[0].2.contains("symlink"), "{found:?}");
    assert_eq!(std::fs::metadata(&elsewhere).unwrap().mode() & 0o777, 0o700);
    std::fs::remove_file(&store).unwrap();
    std::fs::remove_dir_all(&elsewhere).unwrap();
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn a_symlinked_store_entry_is_an_error_that_does_not_change_the_target() {
    let home = new_home("store-entry-link");
    layerfs_home::disk::open(&home).unwrap();
    store(&home, "shop", sqlite("shop", HOST_MACHINE));
    let elsewhere = new_home("store-entry-target");
    std::fs::rename(paths::store_dir(&home, "shop"), &elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, paths::store_dir(&home, "shop")).unwrap();
    let found = verdict(&home);
    let listed = problems(&found);
    assert_eq!(listed.len(), 1, "{found:?}");
    assert_eq!(
        (listed[0].0.as_str(), listed[0].1.as_str()),
        ("store", "shop")
    );
    assert!(listed[0].2.contains("symlink"), "{found:?}");
    std::fs::remove_file(paths::store_dir(&home, "shop")).unwrap();
    std::fs::remove_dir_all(&elsewhere).unwrap();
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn a_symlink_to_a_file_or_nothing_under_store_does_not_abort_other_findings() {
    let home = new_home("store-entry-file-link");
    layerfs_home::disk::open(&home).unwrap();
    host_machine(&home, vec![]);
    store(&home, "other", sqlite("other", HOST_MACHINE));
    let other = paths::store_dir(&home, "other");
    std::fs::set_permissions(&other, std::fs::Permissions::from_mode(0o701)).unwrap();
    let target = new_home("file-target");
    std::fs::write(&target, b"keep").unwrap();
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
    let link = paths::store_dir(&home, "shop");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let missing = new_home("missing-target");
    let dangling = paths::store_dir(&home, "dangling");
    std::os::unix::fs::symlink(&missing, &dangling).unwrap();
    let found = verdict(&home);
    let listed = problems(&found);
    let at: Vec<(&str, &str)> = (listed.iter())
        .map(|p| (p.0.as_str(), p.1.as_str()))
        .collect();
    assert_eq!(
        at,
        [("store", "dangling"), ("store", "other"), ("store", "shop")],
        "{found:?}"
    );
    assert!(listed[0].2.contains("symlink") && listed[2].2.contains("symlink"));
    assert!(listed[1].2.contains("0701"), "{found:?}");
    assert_eq!(std::fs::read_link(&link).unwrap(), target);
    let meta = std::fs::symlink_metadata(&target).unwrap();
    assert_eq!(meta.permissions().mode() & 0o7777, 0o644);
    assert_eq!(std::fs::read(&target).unwrap(), b"keep");
    assert!(!missing.exists());
    std::fs::remove_file(&target).unwrap();
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn each_problem_gives_one_finding_and_the_first_is_the_verdict() {
    let home = new_home("problems");
    layerfs_home::disk::open(&home).unwrap();
    // a record that does not parse
    let bad = paths::store_record(&home, "bad");
    private_dir(bad.parent().unwrap()).unwrap();
    std::fs::write(&bad, "{not json").unwrap();
    std::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o600)).unwrap();
    // a record of another version
    let old = SdkValue::map([
        ("v", SdkValue::Int(9)),
        ("name", t("old")),
        ("platform", t("lima")),
    ]);
    write_record(&paths::machine_record(&home, "old"), &old).unwrap();
    // a record others may read
    let bucket = paths::bucket_record(&home, "b1");
    write_entity(&bucket, &SdkValue::map([("name", t("b1"))])).unwrap();
    std::fs::set_permissions(&bucket, std::fs::Permissions::from_mode(0o644)).unwrap();
    // a Sandbox with a daemon of a Store that is gone (records layout 4)
    let daemon = SdkValue::map([("store", t("gone")), ("state", t("started"))]);
    let sandbox = SdkValue::map([
        ("layout", SdkValue::Int(4)),
        ("name", t("sx")),
        ("machine", t(HOST_MACHINE)),
        ("id", t("sx")),
        ("daemons", SdkValue::List(vec![daemon])),
    ]);
    write_entity(&paths::sandbox_record(&home, "sx"), &sandbox).unwrap();
    // a Store on a machine with no record
    store(&home, "s2", sqlite("s2", "ghost"));
    // a project of a missing Store
    let orphan = SdkValue::map([("name", t("p"))]);
    write_entity(&paths::project_record(&home, "orphan", "p"), &orphan).unwrap();
    // an uncertain intent and a dead certain one
    let mut s3 = sqlite("s3", HOST_MACHINE);
    s3.push(("op", op(true)));
    store(&home, "s3", s3);
    let mut s4 = sqlite("s4", HOST_MACHINE);
    s4.push(("op", op(false)));
    store(&home, "s4", s4);
    // a stale lease and a partial copy: LayerFS sweeps them, no finding
    store(&home, "s5", sqlite("s5", HOST_MACHINE));
    private_dir(&paths::lease_dir(&home, "s5")).unwrap();
    std::fs::write(paths::lease_dir(&home, "s5").join("99999999"), "1\n").unwrap();
    store(&home, "s6", sqlite("s6", "ghost6"));
    let ghost6 = SdkValue::map([("name", t("ghost6")), ("platform", t("lima"))]);
    write_entity(&paths::machine_record(&home, "ghost6"), &ghost6).unwrap();
    let incoming = paths::store_dir(&home, "s6").join("store.sqlite.incoming");
    std::fs::write(incoming, "partial").unwrap();
    // a host machine whose recorded daemon is not there: machine.daemon's
    host_machine(&home, vec![("daemon", t("/no/such/layerfs-daemon"))]);

    let found = verdict(&home);
    let listed = problems(&found);
    let expect = [
        ("store", "bad", "does not parse"),
        ("machine", "old", "\"v\" 9"),
        ("bucket", "b1", "0644"),
        (
            "sandbox",
            "sx",
            "its record names Store gone, which has no record",
        ),
        ("store", "s2", "machine ghost, which has no record"),
        ("project", "orphan/p", "store/orphan"),
        ("store", "s3", "unresolved store.remove"),
    ];
    for (kind, name, message) in expect {
        let matching: Vec<_> = (listed.iter())
            .filter(|p| p.0 == kind && p.1 == name)
            .collect();
        assert_eq!(matching.len(), 1, "{kind} {name}: {listed:#?}");
        assert!(
            matching[0].2.contains(message),
            "{kind} {name}: {}",
            matching[0].2
        );
    }
    assert_eq!(listed.len(), expect.len(), "{listed:#?}");
    // the verdict is the first finding, its message the first one's
    assert_eq!(found.message.as_deref(), Some(listed[0].2.as_str()));
    assert!(!listed
        .iter()
        .any(|p| p.1 == "s4" || p.1 == "s5" || p.1 == "s6"));
    assert!(!listed.iter().any(|p| p.1 == HOST_MACHINE), "{listed:#?}");
    // no fix line is offered: every finding's reason is a sentence
    for (_, _, message) in &listed {
        assert!(
            !message.contains("chmod ") && !message.contains("rm "),
            "{message}"
        );
    }
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn an_orphan_project_folder_is_an_error_whose_delete_is_not_proven() {
    let home = marked(4);
    store(
        &home,
        "shop",
        vec![("kind", t("sqlite")), ("machine", t(HOST_MACHINE))],
    );
    let orphan = paths::project_dir(&home, "shop", "orphan");
    private_dir(&orphan).unwrap();
    let found = verdict(&home);
    let listed = problems(&found);
    assert_eq!(listed.len(), 1, "{found:?}");
    assert!(
        listed[0].2.contains("project shop/orphan has no record"),
        "{found:?}"
    );
    // the candidate call is named, never emitted until a proof exists
    assert!(found.remedy.is_none());
    assert!(found
        .no_fix_reason
        .as_deref()
        .unwrap()
        .contains("project delete"));
    assert!(orphan.exists(), "the probe removed the entry");
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn records_are_read_without_dialling_a_worker_or_echoing_a_secret() {
    let home = marked(layerfs_home::disk::LAYOUT_VERSION);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    write_entity(
        &paths::machine_record(&home, "vm1"),
        &SdkValue::map([("platform", t("lima"))]),
    )
    .unwrap();
    let worker = SdkValue::map([
        ("address", t(&listener.local_addr().unwrap().to_string())),
        ("secret", t("never-reveal")),
    ]);
    write_record(&paths::worker_record(&home, "vm1"), &worker).unwrap();
    let broken = SdkValue::map([("kind", t("sqlite")), ("machine", t("missing"))]);
    write_entity(&paths::store_record(&home, "broken"), &broken).unwrap();
    let file = paths::store_record(&home, "broken");
    std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o644)).unwrap();
    let found = verdict(&home);
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    let shown = format!("{found:?}");
    assert!(
        shown.contains("machine missing") && shown.contains("0644"),
        "{shown}"
    );
    assert!(!shown.contains("never-reveal"), "{shown}");
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn a_dead_uncertain_op_is_an_error_and_a_live_one_is_not() {
    let home = marked(layerfs_home::disk::LAYOUT_VERSION);
    let live = Op::begin("store.remove", "retire", SdkValue::Null).unwrap();
    let dead = SdkValue::map([
        ("id", t("op-00000000000000aa")),
        ("name", t("store.remove")),
        ("phase", t("retire")),
        ("owner", SdkValue::map([("pid", SdkValue::Int(0))])),
        ("uncertain", SdkValue::Bool(true)),
    ]);
    for (name, op) in [("live", live.to_record().clone()), ("dead", dead)] {
        let fields = vec![
            ("kind", t("sqlite")),
            ("machine", t(HOST_MACHINE)),
            ("op", op),
        ];
        store(&home, name, fields);
    }
    let found = verdict(&home);
    let listed = problems(&found);
    assert_eq!(listed.len(), 1, "{listed:#?}");
    assert!(
        listed[0].2.contains("store dead has an unresolved"),
        "{listed:#?}"
    );
    let detail = found.evidence.get("problems").cloned().unwrap_or_default();
    assert!(format!("{detail:?}").contains("unresolved"), "{detail:?}");
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn an_arbitrary_version_value_is_not_echoed_and_no_time_is_not_checked() {
    let home = marked(layerfs_home::disk::LAYOUT_VERSION);
    let value = SdkValue::map([("v", t("secret-token-value"))]);
    write_record(&paths::store_record(&home, "bad"), &value).unwrap();
    let found = verdict(&home);
    let shown = format!("{found:?}");
    assert!(
        !shown.contains("secret-token-value") && shown.contains("non-integer"),
        "{shown}"
    );
    // a budget spent before the home is read leaves it not checked
    let timed = within(&home, Duration::ZERO);
    assert_eq!(timed.status, Status::NotChecked, "{timed:?}");
    assert_eq!(timed.reason, Some(Reason::Timeout));
    assert_eq!(timed.check, Some("home.layout"));
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn an_unreadable_runtime_subtree_is_not_read() {
    let home = marked(layerfs_home::disk::LAYOUT_VERSION);
    let record = layerfs_machine::record::machine::MachineRecord::built_in(
        HOST_MACHINE,
        "0123456789abcdef0123456789abcdef",
    );
    record.write(&home).unwrap();
    let runtime = paths::run_root(&home);
    private_dir(&runtime).unwrap();
    let trap = runtime.join("unreadable-runtime-tree");
    private_dir(&trap).unwrap();
    std::fs::set_permissions(&trap, std::fs::Permissions::from_mode(0o0)).unwrap();
    let found = within(&home, probe::budget(Kind::Home));
    assert_eq!(found, Verdict::ok());
    assert_eq!(std::fs::metadata(&trap).unwrap().mode() & 0o777, 0);
    std::fs::set_permissions(&trap, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::remove_dir_all(home).unwrap();
}

/// Exec record `id` of Workspace `wsid` in Sandbox `sb`, owned by `pid`.
fn exec_record(home: &Path, wsid: &str, id: &str, pid: i64) -> PathBuf {
    let file = paths::workspace_dir(home, "sb")
        .join(wsid)
        .join("exec")
        .join(format!("{id}.json"));
    let record = SdkValue::map([
        ("id", t(id)),
        ("workspace", t(wsid)),
        ("path", t("/w/1")),
        ("name", t("w")),
        ("owner", SdkValue::map([("pid", SdkValue::Int(pid))])),
        ("route", t("local")),
        ("stop", SdkValue::Null),
        ("started", SdkValue::Int(1)),
    ]);
    write_entity(&file, &record).unwrap();
    file
}

#[test]
fn command_records_must_read_and_what_is_left_over_is_no_finding() {
    let home = new_home("execs");
    layerfs_home::disk::open(&home).unwrap();
    store(&home, "shop", sqlite("shop", HOST_MACHINE));
    let project = SdkValue::map([("name", t("api"))]);
    write_entity(&paths::project_record(&home, "shop", "api"), &project).unwrap();
    let sandbox = SdkValue::map([
        ("name", t("sb")),
        ("project", t("shop/api")),
        ("machine", t(HOST_MACHINE)),
        ("id", t("sb")),
    ]);
    write_entity(&paths::sandbox_record(&home, "sb"), &sandbox).unwrap();
    host_machine(&home, vec![]);
    let (live, left) = ("a".repeat(64), "b".repeat(64));
    let workspace = SdkValue::map([("id", t(&live)), ("path", t("/w/1")), ("name", t("w"))]);
    let file = paths::workspace_dir(&home, "sb").join(format!("{live}.json"));
    write_entity(&file, &workspace).unwrap();
    exec_record(&home, &live, "e1", i64::from(std::process::id()));
    // a stale one and a folder with no Workspace record: swept, no finding
    exec_record(&home, &live, "e2", 99_999_999);
    exec_record(&home, &left, "e3", i64::from(std::process::id()));
    assert_eq!(verdict(&home), Verdict::ok());
    // one that is not a record is an error
    let not_one = paths::workspace_dir(&home, "sb")
        .join(&live)
        .join("exec/e4.json");
    std::fs::write(not_one, "{}\n").unwrap();
    let found = verdict(&home);
    let listed = problems(&found);
    assert!(
        listed.iter().any(|p| p.2.contains("not an exec record")),
        "{listed:#?}"
    );
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn a_leftover_machine_native_folder_is_no_finding() {
    let home = new_home("native-left");
    layerfs_home::disk::open(&home).unwrap();
    let left = paths::machine_dir(&home, "native");
    private_dir(&left.join("run/layerfs-0123abcd-old")).unwrap();
    let found = verdict(&home);
    assert!(
        !format!("{found:?}").contains(&left.display().to_string()),
        "{found:?}"
    );
    assert!(
        left.join("run/layerfs-0123abcd-old").is_dir(),
        "the probe removed something"
    );
    std::fs::remove_dir_all(home).unwrap();
}

/// Asserts `home.layout` is an error and answers its evidence.
fn layout(found: &Verdict) -> SdkValue {
    is(found, Status::Error, "home.layout");
    found.evidence.clone()
}

#[test]
fn a_foreign_or_malformed_layerfs_json_fails_the_layout_and_reads_no_record() {
    for text in [
        r#"{"layout":2,"id":"0123456789abcdef0123456789abcdef"}"#,
        "{not json",
        "{}",
        r#"{"layout":"bad"}"#,
        r#"{"layout":3,"id":"xyz"}"#,
    ] {
        let home = marked(layerfs_home::disk::LAYOUT_VERSION);
        std::fs::write(home.join("layerfs.json"), text).unwrap();
        let found = verdict(&home);
        let evidence = layout(&found);
        assert_eq!(
            evidence.get_text("layout"),
            Some("foreign"),
            "{text}: {found:?}"
        );
        assert!(found
            .message
            .as_deref()
            .unwrap()
            .contains("not a LayerFS 2.0 home"));
        assert!(!found.no_fix_reason.as_deref().unwrap().starts_with("mv "));
        std::fs::remove_dir_all(home).unwrap();
    }
}

#[test]
fn a_layerfs_json_the_system_refuses_to_read_fails_with_the_os_error() {
    let home = marked(layerfs_home::disk::LAYOUT_VERSION);
    let file = home.join("layerfs.json");
    std::fs::remove_file(&file).unwrap();
    // a folder in its place: EISDIR, for root too
    std::fs::create_dir(&file).unwrap();
    let found = verdict(&home);
    let evidence = layout(&found);
    let message = format!("{}: Is a directory (os error 21)", file.display());
    assert_eq!(found.message.as_deref(), Some(message.as_str()));
    assert!(evidence.get_text("code").is_some(), "{found:?}");
    std::fs::remove_dir_all(home).unwrap();
}

fn machine_with_vm(home: &Path, name: &str, vm_name: &str) {
    let record = SdkValue::map([
        ("name", t(name)),
        ("platform", t(name)),
        ("vm_name", t(vm_name)),
    ]);
    write_entity(&paths::machine_record(home, name), &record).unwrap();
}

fn sandbox_with_daemon(home: &Path, name: &str, daemon: &str) {
    let record = SdkValue::map([
        ("name", t(name)),
        ("project", t("shop/api")),
        ("machine", t("native")),
        ("daemon", SdkValue::map([("name", t(daemon))])),
    ]);
    write_entity(&paths::sandbox_record(home, name), &record).unwrap();
}

/// The layout verdict of `home`, which is not a records finding.
fn layout_of(home: &Path) -> Option<Verdict> {
    let found = verdict(home);
    (found.check == Some("home.layout")).then_some(found)
}

#[test]
fn records_whose_provider_names_this_home_gives_pass_the_layout() {
    let bare = marked(3);
    assert_eq!(layout_of(&bare), None);
    std::fs::remove_dir_all(bare).unwrap();
    for vm in ["layerfs-0123456789abcdef-docker", "layerfs-01234567-docker"] {
        let home = marked(4);
        machine_with_vm(&home, "docker", vm);
        assert_eq!(layout_of(&home), None, "{vm}");
        std::fs::remove_dir_all(home).unwrap();
    }
    let home = marked(4);
    let nameless = SdkValue::map([("name", t("vm1")), ("platform", t("lima"))]);
    write_entity(&paths::machine_record(&home, "vm1"), &nameless).unwrap();
    assert_eq!(layout_of(&home), None);
    std::fs::remove_dir_all(paths::machine_dir(&home, "vm1")).unwrap();
    machine_with_vm(&home, "docker", "layerfs-fedcba9876543210-docker");
    std::fs::remove_dir_all(paths::machine_dir(&home, "docker")).unwrap();
    sandbox_with_daemon(&home, "live16", "layerfs-0123456789abcdef-live16");
    sandbox_with_daemon(&home, "live8", "layerfs-01234567-live8");
    sandbox_with_daemon(&home, "lfs8", "lfs-01234567-lfs8");
    assert_eq!(layout_of(&home), None);
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn a_record_of_another_home_fails_the_layout() {
    // a forged id against a machine record's provider name
    let home = marked(4);
    write_marker(&home, 3, "fedcba9876543210fedcba9876543210");
    machine_with_vm(&home, "docker", "layerfs-0123456789abcdef-docker");
    let found = verdict(&home);
    let evidence = layout(&found);
    let message = found.message.clone().unwrap();
    let record = paths::machine_record(&home, "docker").display().to_string();
    assert!(message.contains(&record), "{message}");
    assert_eq!(
        evidence.get_text("recorded"),
        Some("layerfs-0123456789abcdef-docker")
    );
    assert_eq!(
        evidence.get_text("expected"),
        Some("layerfs-fedcba9876543210-docker")
    );
    std::fs::remove_dir_all(home).unwrap();
    // a Sandbox's daemon name of another home
    let home = marked(4);
    sandbox_with_daemon(&home, "live", "layerfs-fedcba9876543210-live");
    let found = verdict(&home);
    layout(&found);
    let message = found.message.clone().unwrap();
    assert!(message.contains(&paths::sandbox_record(&home, "live").display().to_string()));
    assert!(
        message.contains("layerfs-fedcba9876543210-live"),
        "{message}"
    );
    assert!(
        message.contains("layerfs-0123456789abcdef-live"),
        "{message}"
    );
    std::fs::remove_dir_all(home).unwrap();
    // a machine record keeping another whole home id with the same prefix
    let home = marked(layerfs_home::disk::LAYOUT_VERSION);
    let id = layerfs_home::disk::opened(&home).unwrap().id;
    let other = format!("{}{}", &id[..16], "f".repeat(16));
    let record = layerfs_machine::record::machine::MachineRecord::built_in("docker", &other);
    let vm = layerfs_machine::record::machine::vm_name(&id, "docker");
    record.with("vm_name", t(&vm)).write(&home).unwrap();
    let found = verdict(&home);
    layout(&found);
    assert!(found
        .message
        .as_deref()
        .unwrap()
        .contains("records the home id"));
    assert!(format!("{found:?}").contains(&other));
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn a_worker_root_or_a_home_without_its_marker_fails_the_layout() {
    // a machine's worker root: never a home, and moved nowhere
    let home = new_home("worker-root");
    for folder in [
        "store/shop",
        "sandbox/live",
        "machine/native/run",
        "log",
        "incoming",
    ] {
        std::fs::create_dir_all(home.join(folder)).unwrap();
    }
    std::fs::write(home.join("log/worker.log"), "worker started\n").unwrap();
    std::fs::create_dir_all(home.join("incoming/init-0123456789abcdef")).unwrap();
    let found = verdict(&home);
    assert_eq!(layout(&found).get_text("layout"), Some("worker_root"));
    assert!(found.message.as_deref().unwrap().contains("worker root"));
    assert_eq!(
        found.no_fix_reason.as_deref(),
        Some("no remedy: point LAYERFS_ROOT at your LayerFS root; a worker root is never moved")
    );
    std::fs::remove_dir_all(home).unwrap();
    // a home that lost its marker: its data stays, adopting it is unproven
    let home = new_home("no-marker");
    std::fs::create_dir_all(home.join("store/shop/project/demo")).unwrap();
    std::fs::write(home.join("store/shop/record.json"), "{}").unwrap();
    std::fs::create_dir_all(home.join("trace")).unwrap();
    std::fs::write(home.join("trace/calls.jsonl"), "").unwrap();
    let found = verdict(&home);
    assert_eq!(
        layout(&found).get_text("layout"),
        Some("data_without_marker")
    );
    assert!(found
        .message
        .as_deref()
        .unwrap()
        .contains("no layerfs.json"));
    assert!(found
        .no_fix_reason
        .as_deref()
        .unwrap()
        .contains("home init --adopt"));
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn a_development_home_names_each_record_of_another_era_in_one_layout_finding() {
    let root = new_home("legacy");
    private_dir(&root).unwrap();
    write_marker(&root, 3, "0123456789abcdef0123456789abcdef");
    let file = root.join("layerfs.json");
    let original = std::fs::read(&file).unwrap();
    let samples = [
        ("machine/native/record.json", "platform", t("native")),
        ("machine/macos-host/record.json", "platform", t("lima")),
        ("machine/linux-host/record.json", "platform", t("docker")),
        ("machine/custom/record.json", "platform", t("native")),
        ("sandbox/old-runtime/record.json", "runtime", t("native")),
        ("store/old-placement/record.json", "machine", t("native")),
        (
            "store/old-attachment/record.json",
            "attached",
            SdkValue::List(vec![t("native")]),
        ),
    ];
    let mut expected = vec![
        "machine/native".to_string(),
        "machine/native/run".to_string(),
    ];
    private_dir(&root.join("machine/native/run")).unwrap();
    for (path, field, value) in samples {
        let path_on_disk = root.join(path);
        private_dir(path_on_disk.parent().unwrap()).unwrap();
        write_record(&path_on_disk, &SdkValue::map([(field, value)])).unwrap();
        expected.push(path.to_string());
    }
    expected.sort();
    let found = verdict(&root);
    let evidence = layout(&found);
    let expected = SdkValue::List(expected.into_iter().map(SdkValue::Text).collect());
    assert_eq!(evidence.get("records"), Some(&expected), "{found:?}");
    assert_eq!(std::fs::read(file).unwrap(), original);
    assert!(!root.join("layerfs.lock").exists());
    assert!(!root.join("trace").exists());
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn the_room_rule_warns_under_2_gib_with_the_free_bytes() {
    use layerfs_inspect::doctor::probe::machine::disk::{room, ROOM};
    let path = vec![("path", t("/h"))];
    assert_eq!(
        room(
            "home.disk",
            "the disk that holds the home",
            ROOM,
            path.clone()
        ),
        None
    );
    let found = room("home.disk", "the disk that holds the home", 1234, path).unwrap();
    shape(&found);
    is(&found, Status::Warning, "home.disk");
    assert!(found
        .message
        .as_deref()
        .unwrap()
        .starts_with("the disk that holds the home has 0 MiB free"));
    assert_eq!(found.evidence.get_int("disk_free_bytes"), Some(1234));
    assert_eq!(found.evidence.get_text("path"), Some("/h"));
}
