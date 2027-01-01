//! Store lifecycle races and machines (#533 review, group store; #536
//! §7.1, §7.3; call surface 2.0): a lease and a move or remove never
//! overlap, even inside the mover's own process; a live `op` refuses
//! `Busy`, a gone process's uncertain one `Unresolved` until a new move or
//! `store remove` clears it, its certain one nothing; `store.get` shows the
//! state from the records (`busy` with its `op`, `broken` `unresolved` with
//! the call that clears it, `blocked` by a stopped machine) and starts no
//! machine; `store.remove` refuses a Store whose machine is unknown and
//! never starts a machine under the home lock; a move refuses the wrong
//! side and a stopped machine, naming `machine start`. All from records:
//! no Store is opened, so these run on any host.
use layerfs_api::home::{self, paths, read_record, write_record};
use layerfs_os::process::LocalProcess;
use layerfs_protocol::sdk::SdkValue;
use layerfs_store::admin::open::lease;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn tempdir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "layerfs-life-{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn t(s: &str) -> SdkValue {
    SdkValue::text(s)
}

fn call(home: &Path, name: &str, args: &[(&str, SdkValue)]) -> Result<SdkValue, (String, String)> {
    let args = SdkValue::Map(
        args.iter()
            .map(|(n, v)| ((*n).to_owned(), v.clone()))
            .collect(),
    );
    layerfs_api::call(Some(crate::root::root_of(home)), name, args, &mut |_| {})
        .map_err(|r| (r.code, r.message))
}

/// Machine `name`'s record; one that is not `running` is stopped.
fn machine(home: &Path, name: &str, platform: &str, state: Option<&str>) {
    let mut fields = vec![("name", t(name)), ("platform", t(platform))];
    // every 2.0 create records its provider name; `native` has none
    let vm_name = format!("layerfs-test-{name}");
    fields.extend((platform != "host").then(|| ("vm_name", t(&vm_name))));
    fields.extend(state.map(|state| ("state", t(state))));
    let fields = fields.into_iter().map(|(k, v)| (k.to_owned(), v));
    write_record(
        &paths::machine_record(home, name),
        &SdkValue::Map(fields.collect()),
    )
    .unwrap();
}

/// A home with `native`, a worker machine `box` served in this process,
/// and Store `shop` created on native with project `api` recorded.
fn home_with_shop() -> (PathBuf, PathBuf) {
    let home = tempdir("home");
    home::open(&home).unwrap();
    machine(
        &home,
        layerfs_home::names::HOST_MACHINE,
        "host",
        Some("running"),
    );
    machine(&home, "box", "lima", Some("running"));
    let root = tempdir("guest");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let guest = root.clone();
    std::thread::spawn(move || layerfs_api::worker::serve(listener, "k".to_owned(), guest));
    write_record(
        &paths::worker_record(&home, "box"),
        &SdkValue::map([("address", t(&address)), ("secret", t("k"))]),
    )
    .unwrap();
    call(&home, "store.create", &[("name", t("shop"))]).unwrap();
    write_record(
        &paths::project_record(&home, "shop", "api"),
        &SdkValue::map([("name", t("api"))]),
    )
    .unwrap();
    (home, root)
}

fn record(home: &Path) -> SdkValue {
    read_record(&paths::store_record(home, "shop"))
        .unwrap()
        .unwrap()
}

fn set_op(home: &Path, value: SdkValue) {
    let path = paths::store_record(home, "shop");
    write_record(&path, &home::with_field(record(home), "op", value)).unwrap();
}

/// A `store.move` intent of this process, its start time moved by `skew`
/// (a moved start time names a process that is gone).
fn this_process_pushing(skew: u64, uncertain: bool) -> SdkValue {
    let me = LocalProcess::observe(std::process::id()).unwrap();
    SdkValue::map([
        ("id", t("op-00000000000000ab")),
        ("name", t("store.move")),
        ("phase", t("record")),
        (
            "args",
            SdkValue::map([
                ("from", t(layerfs_home::names::HOST_MACHINE)),
                ("to", t("box")),
            ]),
        ),
        (
            "owner",
            SdkValue::map([
                ("pid", SdkValue::Int(i64::from(std::process::id()))),
                ("pid_start", t(&(me.start + skew).to_string())),
                ("pid_boot", t(&format!("{:032x}", me.boot.unwrap()))),
            ]),
        ),
        ("started", SdkValue::Int(1)),
        ("updated", SdkValue::Int(2)),
        ("uncertain", SdkValue::Bool(uncertain)),
    ])
}

fn read(home: &Path) -> Result<SdkValue, (String, String)> {
    call(
        home,
        "file.read",
        &[
            ("project", t("shop/api")),
            ("branch", t("main")),
            ("path", t("/a")),
        ],
    )
}

#[test]
fn a_store_call_during_a_push_is_busy_even_from_the_pushers_process() {
    let (home, root) = home_with_shop();
    // a push this process runs: its other threads' calls and leases wait
    set_op(&home, this_process_pushing(0, false));
    let (code, message) = read(&home).unwrap_err();
    assert_eq!(code, "Busy", "{message}");
    assert!(message.contains("store.move"), "{message}");
    assert_eq!(
        lease::hold(&home, "shop").err().map(|r| r.code).as_deref(),
        Some("Busy")
    );
    assert_eq!(
        call(&home, "store.remove", &[("store", t("shop"))])
            .unwrap_err()
            .0,
        "Busy"
    );
    assert!(
        !paths::lease_dir(&home, "shop")
            .join(std::process::id().to_string())
            .exists(),
        "no lease was taken"
    );
    let status = call(&home, "store.get", &[("store", t("shop"))]).unwrap();
    assert_eq!(status.get_text("state"), Some("busy"));
    let op = status.get("op").unwrap();
    assert_eq!(op.get_text("name"), Some("move"));
    assert_eq!(op.get_text("phase"), Some("record"));
    assert!(op.get("owner").is_none(), "{op:?}");

    // the same id with another start time is a pusher that is gone: after a
    // certain failure its intent holds nothing
    set_op(&home, this_process_pushing(1, false));
    let refused = read(&home).err().map(|(code, _)| code);
    assert_ne!(refused.as_deref(), Some("Busy"));
    drop(lease::hold(&home, "shop").unwrap());
    std::fs::remove_dir_all(home).unwrap();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn taking_a_lease_removes_the_leases_of_processes_that_ended_and_keeps_live_ones() {
    let (home, root) = home_with_shop();
    let dir = paths::lease_dir(&home, "shop");
    std::fs::create_dir_all(&dir).unwrap();
    // a process id above every kernel's pid_max ended; process 1 is alive
    std::fs::write(dir.join("99999999"), "1\n").unwrap();
    std::fs::write(dir.join("1"), "1\n").unwrap();
    let args = [("store", t("shop")), ("with", t("live"))];
    let status = call(&home, "store.get", &args).unwrap();
    assert!(
        dir.join("99999999").exists(),
        "a read removed a lease: {status:?}"
    );
    let held = lease::hold(&home, "shop").unwrap();
    assert!(!dir.join("99999999").exists(), "the stale lease stayed");
    assert!(dir.join("1").exists(), "a live holder's lease was removed");
    let log = std::fs::read_to_string(home.join("log").join("leases.jsonl")).unwrap();
    assert!(log.contains("\"removed_stale_lease_of\":99999999"), "{log}");
    drop(held);
    std::fs::remove_file(dir.join("1")).unwrap();
    std::fs::remove_dir_all(home).unwrap();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_gone_pushers_uncertain_op_is_ready_and_settles_into_last_op() {
    let (home, root) = home_with_shop();
    set_op(&home, this_process_pushing(1, true));
    let status = call(&home, "store.get", &[("store", t("shop"))]).unwrap();
    assert_eq!(status.get_text("state"), Some("ready"), "{status:?}");
    assert_eq!(status.get("reason"), None, "{status:?}");
    assert_eq!(status.get("op"), None, "{status:?}");
    let live = call(
        &home,
        "store.get",
        &[("store", t("shop")), ("with", t("live"))],
    )
    .unwrap();
    assert_eq!(live.get_text("state"), Some("ready"), "{live:?}");
    assert!(
        record(&home).get("op").is_some(),
        "read-only checks keep op unchanged"
    );
    let before = record(&home);
    let held = lease::hold(&home, "shop").unwrap();
    drop(held);
    assert_eq!(record(&home), before);
    layerfs_store::admin::record::settle::settle_dead(&home, "shop").unwrap();
    let settled = record(&home);
    assert_eq!(settled.get("op"), None, "{settled:?}");
    let last_op = settled.get("last_op").expect("last_op");
    assert_eq!(last_op.get_text("name"), Some("store.move"));
    assert_eq!(last_op.get_text("phase"), Some("record"));
    assert_eq!(last_op.get_text("outcome"), Some("stopped"));
    assert!(last_op.get_int("at").is_some(), "{last_op:?}");
    // A subsequent Store read/list/remove works without `Unresolved` refusal.
    assert_eq!(
        call(&home, "project.list", &[("store", t("shop"))])
            .unwrap()
            .get("items"),
        Some(&SdkValue::List(vec![]))
    );
    assert_ne!(read(&home).unwrap_err().0, "Unresolved");
    call(&home, "store.remove", &[("store", t("shop"))]).unwrap();
    assert!(!paths::store_dir(&home, "shop").exists());
    std::fs::remove_dir_all(home).unwrap();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_move_or_remove_waits_for_a_lease_another_thread_of_its_process_holds() {
    let (home, root) = home_with_shop();
    let held = lease::hold(&home, "shop").unwrap();
    for (name, args) in [
        (
            "store.move",
            vec![("store", t("shop")), ("machine", t("box"))],
        ),
        ("store.remove", vec![("store", t("shop"))]),
    ] {
        let (code, message) = call(&home, name, &args).unwrap_err();
        assert_eq!(code, "InUse", "{name}: {message}");
        assert!(message.contains("this process"), "{name}: {message}");
        // nothing was sent: the refusal is certain, so `op` is dropped
        assert_eq!(record(&home).get("op"), None);
        assert_eq!(
            record(&home).get_text("machine"),
            Some(layerfs_home::names::HOST_MACHINE)
        );
        assert!(paths::store_file(&home, "shop").is_file());
    }
    drop(held);
    call(
        &home,
        "store.move",
        &[("store", t("shop")), ("machine", t("box"))],
    )
    .unwrap();
    call(&home, "store.remove", &[("store", t("shop"))]).unwrap();
    assert!(!paths::store_dir(&home, "shop").exists());
    assert!(!paths::store_dir(&root, "shop").exists());
    std::fs::remove_dir_all(home).unwrap();
    let _ = std::fs::remove_dir_all(root);
}

/// A home whose Store `shop` is on machine `vm` (a lima VM that is not
/// running: no worker recorded) or on an unknown machine (`Null`).
fn home_with_stopped(machine_field: SdkValue) -> PathBuf {
    let home = tempdir("stopped");
    home::open(&home).unwrap();
    machine(
        &home,
        layerfs_home::names::HOST_MACHINE,
        "host",
        Some("running"),
    );
    machine(&home, "vm", "lima", None);
    write_record(
        &paths::store_record(&home, "shop"),
        &SdkValue::map([
            ("name", t("shop")),
            ("kind", t("sqlite")),
            ("binding", SdkValue::Bytes(vec![7; 16])),
            ("cursor", SdkValue::Bytes(vec![8; 32])),
            ("profile", t("normal")),
            ("machine", machine_field),
        ]),
    )
    .unwrap();
    home
}

#[test]
fn a_store_on_a_stopped_machine_is_blocked_and_its_read_starts_nothing() {
    let home = home_with_stopped(t("vm"));
    let blocked = SdkValue::map([("machine", t("vm")), ("reason", t("stopped"))]);
    for with in [None, Some("live")] {
        let mut args = vec![("store", t("shop"))];
        args.extend(with.map(|with| ("with", t(with))));
        let status = call(&home, "store.get", &args).unwrap();
        assert_eq!(status.get_text("state"), Some("blocked"), "{with:?}");
        assert_eq!(status.get("blocked_by"), Some(&blocked), "{with:?}");
    }
    let listed = call(&home, "store.list", &[("machine", t("vm"))]).unwrap();
    assert_eq!(
        layerfs_home::json::print(&listed),
        r#"{"items":[{"store":"shop","engine":"sqlite","state":"blocked","machine":"vm","blocked_by":{"machine":"vm","reason":"stopped"}}]}"#
    );
    assert!(
        !paths::machine_dir(&home, "vm").join("start.lock").exists(),
        "no start was attempted"
    );
    std::fs::remove_dir_all(home).unwrap();
}

/// v19 / #225 D1: a live read answers `blocked` first while the Store's machine
/// is not ready, even when this home's record holds a dead uncertain op; the
/// records-only read sees `ready` (dead Store op does not show `broken`
/// `unresolved`).
#[test]
fn a_live_read_is_blocked_first_even_with_a_dead_op() {
    let home = home_with_stopped(t("vm"));
    let path = paths::store_record(&home, "shop");
    let held = home::with_field(
        read_record(&path).unwrap().unwrap(),
        "op",
        this_process_pushing(1, true),
    );
    write_record(&path, &held).unwrap();
    let live = call(
        &home,
        "store.get",
        &[("store", t("shop")), ("with", t("live"))],
    )
    .unwrap();
    assert_eq!(live.get_text("state"), Some("blocked"), "{live:?}");
    assert_eq!(
        live.get("blocked_by"),
        Some(&SdkValue::map([
            ("machine", t("vm")),
            ("reason", t("stopped"))
        ]))
    );
    let recorded = call(&home, "store.get", &[("store", t("shop"))]).unwrap();
    assert_eq!(recorded.get_text("state"), Some("blocked"), "{recorded:?}");
    assert_eq!(
        recorded.get("blocked_by"),
        Some(&SdkValue::map([
            ("machine", t("vm")),
            ("reason", t("stopped"))
        ]))
    );
    assert!(
        !paths::machine_dir(&home, "vm").join("start.lock").exists(),
        "no start was attempted"
    );
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn removal_preserves_an_unreadable_store_with_an_unsettled_move() {
    let home = home_with_stopped(SdkValue::Null);
    for (skew, uncertain) in [(0, false), (1, false), (1, true)] {
        set_op(&home, this_process_pushing(skew, uncertain));
        let before = record(&home);
        for method in ["store.disconnect", "store.remove"] {
            let error = refusal(&home, method, &[("store", t("shop"))]);
            assert_eq!(error.code, "Busy", "{method}");
            assert_eq!(record(&home), before);
        }
    }
    std::fs::remove_dir_all(home).unwrap();
}

/// A Store record this build does not read (a `machine` that is not
/// text, no `kind`) reads `broken` `unsupported` with `store remove` as its
/// fix, and `store remove` or `store disconnect` takes its records alone.
#[test]
fn a_store_whose_record_is_not_read_is_removed_by_its_records() {
    let home = home_with_stopped(SdkValue::Null);
    let detail = [("store", t("shop")), ("detail", SdkValue::Bool(true))];
    let got = call(&home, "store.get", &detail).unwrap();
    assert_eq!(got.get_text("state"), Some("broken"), "{got:?}");
    assert_eq!(got.get_text("reason"), Some("unsupported"), "{got:?}");
    assert_eq!(got.get_text("fix"), Some("layerfs store remove shop"));
    let moved = [("store", t("shop")), ("machine", t("vm"))];
    let refused = refusal(&home, "store.move", &moved);
    assert_eq!(refused.code, "InvalidInput", "{}", refused.message);
    assert!(refused.message.contains("Store record machine"));
    assert_eq!(
        refused.detail.get_text("fix"),
        Some("layerfs store remove shop")
    );
    let removed = call(&home, "store.remove", &detail).unwrap();
    assert_eq!(removed.get_text("outcome"), Some("removed"), "{removed:?}");
    assert!(!paths::store_record(&home, "shop").exists());

    // a record with no `kind`: `store disconnect` takes its records too
    write_record(
        &paths::store_record(&home, "old"),
        &SdkValue::map([("name", t("old"))]),
    )
    .unwrap();
    let old = [("store", t("old"))];
    let disconnected = call(&home, "store.disconnect", &old).unwrap();
    assert!(disconnected.get_bool("ok"), "{disconnected:?}");
    assert!(!paths::store_record(&home, "old").exists());
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn remove_reaches_a_stopped_machine_before_it_takes_the_home_lock() {
    let home = home_with_stopped(t("vm"));
    // this thread holds the home lock: a remove that took it before
    // starting the machine would wait 120 s for it
    let lock = home::lock::take(&home).unwrap();
    let started = Instant::now();
    let (code, message) = call(&home, "store.remove", &[("store", t("shop"))]).unwrap_err();
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "{code}: {message}"
    );
    assert!(!message.contains("layerfs.lock"), "{code}: {message}");
    drop(lock);
    assert_eq!(record(&home).get("op"), None, "nothing was marked");
    assert!(paths::store_record(&home, "shop").is_file());
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn a_move_refuses_the_wrong_side_and_a_stopped_machine_naming_machine_start() {
    // on native: a move here answers unchanged, one to the stopped `vm` names its start
    let home = home_with_stopped(t(layerfs_home::names::HOST_MACHINE));
    let here = [
        ("store", t("shop")),
        ("machine", t(layerfs_home::names::HOST_MACHINE)),
        ("detail", SdkValue::Bool(true)),
    ];
    let same = call(&home, "store.move", &here).unwrap();
    assert_eq!(same.get_int("moved_bytes"), Some(0));
    assert_eq!(same.get_text("outcome"), Some("unchanged"));
    assert_eq!(
        same.get_text("from"),
        Some(layerfs_home::names::HOST_MACHINE)
    );
    assert_eq!(same.get_text("to"), Some(layerfs_home::names::HOST_MACHINE));
    assert_eq!(record(&home).get("op"), None);
    let args = [("store", t("shop")), ("machine", t("nosuch"))];
    assert_eq!(call(&home, "store.move", &args).unwrap_err().0, "NotFound");
    let args = [("store", t("shop")), ("machine", t("vm"))];
    let stopped = refusal(&home, "store.move", &args);
    assert_eq!(stopped.code, "Unavailable", "{}", stopped.message);
    assert!(
        stopped.message.contains("`layerfs machine start vm`"),
        "{}",
        stopped.message
    );
    assert_eq!(
        stopped.detail.get_text("fix"),
        Some("layerfs machine start vm")
    );
    assert_eq!(
        record(&home).get("op"),
        None,
        "a certain refusal keeps no op"
    );
    assert_eq!(
        record(&home).get_text("machine"),
        Some(layerfs_home::names::HOST_MACHINE)
    );
    std::fs::remove_dir_all(home).unwrap();

    // on the stopped `vm`: a move there writes the project entries its worker
    // keeps (#1140), so it names the start too, as does one here
    let home = home_with_stopped(t("vm"));
    let args = [
        ("store", t("shop")),
        ("machine", t("vm")),
        ("detail", SdkValue::Bool(true)),
    ];
    let there = refusal(&home, "store.move", &args);
    assert_eq!(there.code, "Unavailable", "{}", there.message);
    assert!(
        there.message.contains("`layerfs machine start vm`"),
        "{}",
        there.message
    );
    assert_eq!(
        there.detail.get_text("fix"),
        Some("layerfs machine start vm")
    );
    assert_eq!(record(&home).get("op"), None);
    assert_eq!(record(&home).get_text("machine"), Some("vm"));
    let (code, message) = call(&home, "store.move", &here).unwrap_err();
    assert_eq!(code, "Unavailable", "{message}");
    assert!(message.contains("`layerfs machine start vm`"), "{message}");
    assert_eq!(record(&home).get("op"), None);
    assert_eq!(record(&home).get_text("machine"), Some("vm"));
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn a_move_to_the_host_machine_refuses_unavailable_when_the_host_is_stopped() {
    let home = home_with_stopped(t(layerfs_home::names::HOST_MACHINE));
    machine(
        &home,
        layerfs_home::names::HOST_MACHINE,
        "host",
        Some("stopped"),
    );
    let args = [
        ("store", t("shop")),
        ("machine", t(layerfs_home::names::HOST_MACHINE)),
    ];
    let stopped = refusal(&home, "store.move", &args);
    let fix = format!(
        "layerfs machine start {}",
        layerfs_home::names::HOST_MACHINE
    );
    assert_eq!(stopped.code, "Unavailable", "{}", stopped.message);
    assert!(
        stopped.message.contains(&format!(
            "host machine {} is stopped",
            layerfs_home::names::HOST_MACHINE
        )),
        "{}",
        stopped.message
    );
    assert_eq!(stopped.detail.get_text("fix"), Some(fix.as_str()));
    assert_eq!(record(&home).get("op"), None);
    std::fs::remove_dir_all(home).unwrap();
}

/// The whole refusal of `name` with `args`.
fn refusal(
    home: &Path,
    name: &str,
    args: &[(&str, SdkValue)],
) -> layerfs_protocol::sdk::SdkRefusal {
    let args = SdkValue::Map(
        args.iter()
            .map(|(n, v)| ((*n).to_owned(), v.clone()))
            .collect(),
    );
    layerfs_api::call(Some(crate::root::root_of(home)), name, args, &mut |_| {}).unwrap_err()
}

fn related(kind: &str, name: &str) -> SdkValue {
    SdkValue::map([("kind", t(kind)), ("name", t(name))])
}

/// A write-ahead log beside `store` that says it holds 15 TiB (a sparse
/// file: no bytes are written), so no target has room for the Store.
fn huge_wal(store: &Path) -> PathBuf {
    let wal = PathBuf::from(format!("{}-wal", store.display()));
    assert!(!wal.exists(), "the Store is closed and checkpointed");
    let file = std::fs::File::create(&wal).unwrap();
    file.set_len(15 << 40).unwrap();
    wal
}

#[test]
fn a_move_names_what_holds_the_store_and_needs_room_on_the_target() {
    let (home, root) = home_with_shop();
    let push = [("store", t("shop")), ("machine", t("box"))];
    // a live lease (process 1 is always alive) and a Sandbox recording a
    // daemon of the Store, even one still starting (records layout 4):
    // `InUse`, `detail.related` names both
    let lease = paths::lease_dir(&home, "shop").join("1");
    std::fs::create_dir_all(lease.parent().unwrap()).unwrap();
    std::fs::write(&lease, "1\n").unwrap();
    write_record(
        &paths::sandbox_record(&home, "t1"),
        &SdkValue::map([
            ("v", SdkValue::Int(1)),
            ("layout", SdkValue::Int(5)),
            ("name", t("t1")),
            ("machine", t(layerfs_home::names::HOST_MACHINE)),
            (
                "daemons",
                SdkValue::List(vec![SdkValue::map([
                    ("store", t("shop")),
                    ("state", t("starting")),
                ])]),
            ),
        ]),
    )
    .unwrap();
    let held = refusal(&home, "store.move", &push);
    assert_eq!(held.code, "InUse", "{}", held.message);
    assert_eq!(
        held.detail.get("related"),
        Some(&SdkValue::List(vec![
            related("lease", "1"),
            related("sandbox", "t1")
        ]))
    );
    assert_eq!(held.detail.get_text("phase"), Some("check"));
    let removed = refusal(&home, "store.remove", &[("store", t("shop"))]);
    assert_eq!(removed.code, "InUse");
    assert_eq!(held.detail.get("related"), removed.detail.get("related"));
    std::fs::remove_file(&lease).unwrap();
    std::fs::remove_dir_all(paths::sandbox_dir(&home, "t1")).unwrap();

    // no room on the target: `Capacity` before `op` is written
    for (side, call, args) in [
        (&home, "store.move", push.to_vec()),
        (
            &root,
            "store.move",
            vec![
                ("store", t("shop")),
                ("machine", t(layerfs_home::names::HOST_MACHINE)),
            ],
        ),
    ] {
        let wal = huge_wal(&paths::store_file(side, "shop"));
        let full = refusal(&home, call, &args);
        assert_eq!(full.code, "Capacity", "{call}: {}", full.message);
        assert!(full.message.contains("bytes free"), "{}", full.message);
        let needed = full.detail.get_int("needed").unwrap();
        assert!(needed > 15 << 40, "{needed}");
        assert!(full.detail.get_int("free").unwrap() < needed);
        assert_eq!(record(&home).get("op"), None, "nothing was marked");
        std::fs::remove_file(wal).unwrap();
        // with room, it goes
        let moved = call_ok(&home, call, &args);
        assert!(moved.get_int("moved_bytes").is_some(), "{moved:?}");
    }
    assert_eq!(
        record(&home).get_text("machine"),
        Some(layerfs_home::names::HOST_MACHINE)
    );
    std::fs::remove_dir_all(home).unwrap();
    let _ = std::fs::remove_dir_all(root);
}

fn call_ok(home: &Path, name: &str, args: &[(&str, SdkValue)]) -> SdkValue {
    call(home, name, args).unwrap_or_else(|(code, message)| panic!("{name}: {code}: {message}"))
}

/// A contended removal answers before the step ends and leaves the
/// home free for unrelated work. A fresh removal can then succeed.
#[test]
fn a_remove_refuses_a_live_step_without_holding_the_home_lock() {
    let (home, root) = home_with_shop();
    let steps = paths::store_steps_lock(&home, "shop");
    let step = layerfs_home::lock::entity::take(&steps, Duration::from_secs(5), "the test's step")
        .unwrap();
    // the step is held until `store.create` has answered, at most 10 s
    let (answered, ends) = std::sync::mpsc::channel::<()>();
    let holder = std::thread::spawn(move || {
        let answered = ends.recv_timeout(Duration::from_secs(10)).is_ok();
        drop(step);
        answered
    });
    let remover = {
        let home = home.clone();
        std::thread::spawn(move || call(&home, "store.remove", &[("store", t("shop"))]))
    };
    let created = call(&home, "store.create", &[("name", t("other"))]);
    let removed = remover.join().unwrap();
    let _ = answered.send(());
    assert!(holder.join().unwrap(), "remove waited for the held step");
    assert_eq!(removed.unwrap_err().0, "Busy");
    assert!(paths::store_file(&home, "shop").is_file());
    created.unwrap();
    call(&home, "store.remove", &[("store", t("shop"))]).unwrap();
    assert!(!paths::store_dir(&home, "shop").exists());
    assert!(paths::store_dir(&home, "other").exists());
    std::fs::remove_dir_all(home).unwrap();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn remove_discovers_dead_restore_staging_without_a_leftover_entry() {
    let (home, root) = home_with_shop();
    let make = |tag: &str, store: &str| {
        let dir = home.join("store").join(format!(".restore-{tag}"));
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("store-name"), store).unwrap();
        std::fs::write(dir.join("lock"), b"").unwrap();
        std::fs::write(dir.join("store.sqlite"), b"download").unwrap();
        dir
    };
    let unnamed = make("unnamed", "shop");
    std::fs::remove_file(unnamed.join("store-name")).unwrap();
    let dead = make("dead", "shop");
    let other = make("other", "different");
    let live = make("live", "shop");
    let lock = std::fs::File::open(live.join("lock")).unwrap();
    assert!(layerfs_home::lock::flock::try_lock(&lock, true).unwrap());
    let args = SdkValue::map([("bucket", t("b")), ("file", t("shop"))]);
    set_op(
        &home,
        SdkValue::map([
            ("id", t("op-restore-dead")),
            ("name", t("backup.restore")),
            ("phase", t("download")),
            ("args", args),
            ("owner", SdkValue::map([("pid", SdkValue::Int(99_999_999))])),
            ("started", SdkValue::Int(1)),
            ("updated", SdkValue::Int(1)),
            ("uncertain", SdkValue::Bool(false)),
        ]),
    );
    let recovered = layerfs_store::admin::record::settle::settle_dead(&home, "shop")
        .unwrap()
        .unwrap();
    assert!(recovered.op().is_none());
    assert!(recovered.leftovers().is_empty());
    assert!(recovered.link("b").unwrap().failed());
    let broken = make("broken", "shop");
    let path = broken.join("lock");
    std::fs::remove_file(&path).unwrap();
    std::os::unix::fs::symlink(other.join("lock"), &path).unwrap();
    let failed = call(&home, "store.remove", &[("store", t("shop"))]).unwrap_err();
    assert_eq!(failed.0, "Failed", "{failed:?}");
    assert!(paths::store_file(&home, "shop").is_file());
    assert!(broken.join("store.sqlite").is_file());
    std::fs::remove_file(&path).unwrap();
    std::fs::write(path, b"").unwrap();
    call_ok(&home, "store.remove", &[("store", t("shop"))]);
    assert!(!broken.exists());
    assert!(!dead.exists());
    for kept in [live, other, unnamed] {
        assert_eq!(
            std::fs::read(kept.join("store.sqlite")).unwrap(),
            b"download"
        );
    }
    drop(lock);
    std::fs::remove_dir_all(home).unwrap();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn remove_preserves_store_when_unrecorded_staging_cannot_be_cleaned() {
    use std::os::unix::fs::PermissionsExt;
    if layerfs_home::lock::flock::euid() == 0 {
        crate::invariants::not_run("a read-only folder does not stop uid 0");
        return;
    }
    let (home, root) = home_with_shop();
    let staging = stuck_restore_folder(&home, "unrecorded", "shop");
    let failed = call(&home, "store.remove", &[("store", t("shop"))]).unwrap_err();
    assert_eq!(failed.0, "Failed", "{failed:?}");
    assert!(paths::store_file(&home, "shop").is_file());
    assert!(paths::store_record(&home, "shop").is_file());
    let mode = std::fs::Permissions::from_mode(0o700);
    std::fs::set_permissions(staging.join("stuck"), mode).unwrap();
    call_ok(&home, "store.remove", &[("store", t("shop"))]);
    assert!(!staging.exists());
    std::fs::remove_dir_all(home).unwrap();
    let _ = std::fs::remove_dir_all(root);
}

/// F6: a restore folder the sweep cannot remove keeps Store `shop`, its
/// records and their `restore_staging` entry with them: `store remove`
/// answers `Failed`, and once the folder can go the next remove completes
/// and the folder is gone.
#[test]
fn a_remove_keeps_the_store_while_a_restore_folder_is_left() {
    use std::os::unix::fs::PermissionsExt;
    if layerfs_home::lock::flock::euid() == 0 {
        println!("NOT_RUN: a read-only folder does not stop uid 0");
        return;
    }
    let (home, root) = home_with_shop();
    let entry = SdkValue::map([
        ("kind", t("restore_staging")),
        ("on", t(layerfs_home::names::HOST_MACHINE)),
        ("by", t("op-gone")),
        ("at", SdkValue::Int(1)),
    ]);
    let path = paths::store_record(&home, "shop");
    let leftovers = SdkValue::List(vec![entry]);
    write_record(
        &path,
        &home::with_field(record(&home), "leftovers", leftovers),
    )
    .unwrap();
    let staging = home.join("store").join(".restore-left");
    std::fs::create_dir(&staging).unwrap();
    std::fs::write(staging.join("store-name"), b"shop").unwrap();
    std::fs::write(staging.join("lock"), b"").unwrap();
    let stuck = staging.join("stuck");
    std::fs::create_dir(&stuck).unwrap();
    std::fs::write(stuck.join("store.sqlite"), b"staged").unwrap();
    std::fs::set_permissions(&stuck, std::fs::Permissions::from_mode(0o500)).unwrap();
    let refused = call(&home, "store.remove", &[("store", t("shop"))]);
    std::fs::set_permissions(&stuck, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(
        stuck.join("store.sqlite").exists(),
        "the folder's bytes went"
    );
    let (code, message) = refused.expect_err("the remove dropped the records of a folder left");
    assert_eq!(code, "Failed", "{message}");
    let kept = record(&home);
    let kinds: Vec<&str> = match kept.get("leftovers") {
        Some(SdkValue::List(items)) => items.iter().filter_map(|l| l.get_text("kind")).collect(),
        _ => Vec::new(),
    };
    assert!(kinds.contains(&"restore_staging"), "{kept:?}");
    call_ok(&home, "store.remove", &[("store", t("shop"))]);
    assert!(!paths::store_dir(&home, "shop").exists());
    assert!(!staging.exists(), "the next remove left the restore folder");
    std::fs::remove_dir_all(home).unwrap();
    let _ = std::fs::remove_dir_all(root);
}

/// A Store on a worker whose record names a restore folder the sweep
/// cannot remove: `store remove` refuses before it deletes or sends
/// anything, so the worker's file stays and the answer that it was not
/// removed is true (stopfix v1 item 3, S2). Once the folder can go, the
/// next remove deletes the file.
#[test]
fn a_remove_of_a_worker_store_deletes_nothing_while_a_restore_folder_is_left() {
    use std::os::unix::fs::PermissionsExt;
    if layerfs_home::lock::flock::euid() == 0 {
        println!("NOT_RUN: a read-only folder does not stop uid 0");
        return;
    }
    let (home, root) = home_with_shop();
    call_ok(
        &home,
        "store.move",
        &[("store", t("shop")), ("machine", t("box"))],
    );
    let file = paths::store_file(&root, "shop");
    assert!(file.exists(), "the move left no file on box");
    let entry = SdkValue::map([
        ("kind", t("restore_staging")),
        ("on", t(layerfs_home::names::HOST_MACHINE)),
        ("by", t("op-gone")),
        ("at", SdkValue::Int(1)),
    ]);
    let path = paths::store_record(&home, "shop");
    let leftovers = SdkValue::List(vec![entry]);
    write_record(
        &path,
        &home::with_field(record(&home), "leftovers", leftovers),
    )
    .unwrap();
    let staging = home.join("store").join(".restore-left");
    std::fs::create_dir(&staging).unwrap();
    std::fs::write(staging.join("store-name"), b"shop").unwrap();
    std::fs::write(staging.join("lock"), b"").unwrap();
    let stuck = staging.join("stuck");
    std::fs::create_dir(&stuck).unwrap();
    std::fs::write(stuck.join("store.sqlite"), b"staged").unwrap();
    std::fs::set_permissions(&stuck, std::fs::Permissions::from_mode(0o500)).unwrap();
    let refused = call(&home, "store.remove", &[("store", t("shop"))]);
    std::fs::set_permissions(&stuck, std::fs::Permissions::from_mode(0o700)).unwrap();
    let (code, message) = refused.expect_err("the remove went on with a folder left");
    assert_eq!(code, "Failed", "{message}");
    assert!(
        file.exists(),
        "the worker's file was deleted, yet the answer says: {message}"
    );
    let kept = record(&home);
    assert_eq!(kept.get_text("machine"), Some("box"), "{kept:?}");
    call_ok(&home, "store.remove", &[("store", t("shop"))]);
    assert!(!file.exists(), "the next remove left the worker's file");
    assert!(!paths::store_dir(&home, "shop").exists());
    std::fs::remove_dir_all(home).unwrap();
    let _ = std::fs::remove_dir_all(root);
}

/// The `deleted` list of a refusal's detail.
fn deleted_of(refusal: &layerfs_protocol::sdk::SdkRefusal) -> Vec<String> {
    match refusal.detail.get("deleted") {
        Some(SdkValue::List(items)) => items
            .iter()
            .filter_map(|v| match v {
                SdkValue::Text(text) => Some(text.clone()),
                _ => None,
            })
            .collect(),
        other => panic!("no detail.deleted ({other:?}): {}", refusal.message),
    }
}

/// B1 (layerfs-project#373): once the worker's Remove deleted the Store's
/// file, a refusal of the remove's last step (here the Store's folder in
/// the home, which a read-only subfolder keeps from going) says what was
/// deleted (`detail.deleted`, S2) and why the rest did not go, never that
/// nothing was changed or that the Store was not removed.
#[test]
fn a_worker_stores_remove_whose_folder_cannot_go_names_what_was_deleted() {
    use std::os::unix::fs::PermissionsExt;
    if layerfs_home::lock::flock::euid() == 0 {
        crate::invariants::not_run("a read-only folder does not stop uid 0");
        return;
    }
    let (home, root) = home_with_shop();
    call_ok(
        &home,
        "store.move",
        &[("store", t("shop")), ("machine", t("box"))],
    );
    let file = paths::store_file(&root, "shop");
    assert!(file.exists(), "the move left no file on box");
    let stuck = paths::store_dir(&home, "shop").join("stuck");
    std::fs::create_dir(&stuck).unwrap();
    std::fs::write(stuck.join("kept"), b"kept").unwrap();
    std::fs::set_permissions(&stuck, std::fs::Permissions::from_mode(0o500)).unwrap();
    let removed = refusal(&home, "store.remove", &[("store", t("shop"))]);
    std::fs::set_permissions(&stuck, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(!file.exists(), "the worker's Remove did not run");
    let message = &removed.message;
    assert_eq!(removed.code, "Failed", "{message}");
    assert!(!message.contains("nothing was changed"), "{message}");
    assert!(!message.contains("not removed"), "{message}");
    assert!(message.contains("deleted on machine box"), "{message}");
    assert_eq!(deleted_of(&removed), ["box"], "{message}");
    let cause = removed.detail.get("cause");
    assert!(
        cause.and_then(|c| c.get_text("message")).is_some(),
        "no detail.cause: {:?}",
        removed.detail
    );
    std::fs::remove_dir_all(home).unwrap();
    let _ = std::fs::remove_dir_all(root);
}

/// #373 review F4 (B1's breadth): a remove that deleted the copy an
/// earlier move left on another machine (`spare`), and was then refused by
/// the Store's own worker (whose folder cannot go), says what it deleted
/// (`detail.deleted`, S2), never that nothing was changed or that the Store
/// was not removed. Once the folder can go, the next remove finishes.
#[test]
fn a_remove_refused_after_deleting_a_leftover_copy_names_it() {
    use std::os::unix::fs::PermissionsExt;
    if layerfs_home::lock::flock::euid() == 0 {
        crate::invariants::not_run("a read-only folder does not stop uid 0");
        return;
    }
    let (home, root) = home_with_shop();
    call_ok(
        &home,
        "store.move",
        &[("store", t("shop")), ("machine", t("box"))],
    );
    // the copy an earlier move left on machine `spare`, served by a worker
    // of its own
    machine(&home, "spare", "lima", Some("running"));
    let spare = tempdir("spare");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let guest = spare.clone();
    std::thread::spawn(move || layerfs_api::worker::serve(listener, "k".to_owned(), guest));
    write_record(
        &paths::worker_record(&home, "spare"),
        &SdkValue::map([("address", t(&address)), ("secret", t("k"))]),
    )
    .unwrap();
    let copy = paths::store_file(&spare, "shop");
    std::fs::create_dir_all(copy.parent().unwrap()).unwrap();
    snapshot_copy(&home, &root, &spare);
    let entry = SdkValue::map([
        ("kind", t("store_copy")),
        ("on", t("spare")),
        ("by", t("op-gone")),
        ("at", SdkValue::Int(1)),
    ]);
    write_record(
        &paths::store_record(&home, "shop"),
        &home::with_field(record(&home), "leftovers", SdkValue::List(vec![entry])),
    )
    .unwrap();
    // the Store's own worker cannot remove its folder
    let stuck = paths::store_dir(&root, "shop").join("stuck");
    std::fs::create_dir(&stuck).unwrap();
    std::fs::write(stuck.join("kept"), b"kept").unwrap();
    std::fs::set_permissions(&stuck, std::fs::Permissions::from_mode(0o500)).unwrap();
    let removed = refusal(&home, "store.remove", &[("store", t("shop"))]);
    std::fs::set_permissions(&stuck, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(!copy.exists(), "the leftover copy on spare was not deleted");
    let message = &removed.message;
    assert!(!message.contains("nothing was changed"), "{message}");
    assert!(!message.contains("not removed"), "{message}");
    assert!(message.contains("deleted on machine spare"), "{message}");
    assert_eq!(deleted_of(&removed), ["spare"], "{message}");
    call_ok(&home, "store.remove", &[("store", t("shop"))]);
    assert!(!paths::store_dir(&root, "shop").exists());
    assert!(!paths::store_dir(&home, "shop").exists());
    std::fs::remove_dir_all(home).unwrap();
    let _ = std::fs::remove_dir_all(root);
    let _ = std::fs::remove_dir_all(spare);
}

/// #373 review item 5 (S2): a Store on worker `box` whose record names the
/// copy an earlier move left on the host, in the Store's folder in the
/// home: the remove deletes the worker's file, then the Store's folder,
/// the Store file first. A refusal of that folder's deletion (a read-only
/// subfolder keeps it) after the host's copy went names both machines in
/// `detail.deleted`, never the worker's alone. The next remove finishes.
#[test]
fn a_remove_refused_after_the_hosts_leftover_copy_went_names_it() {
    use std::os::unix::fs::PermissionsExt;
    if layerfs_home::lock::flock::euid() == 0 {
        crate::invariants::not_run("a read-only folder does not stop uid 0");
        return;
    }
    let host = layerfs_home::names::HOST_MACHINE;
    let (home, root) = home_with_shop();
    call_ok(
        &home,
        "store.move",
        &[("store", t("shop")), ("machine", t("box"))],
    );
    let copy = paths::store_file(&home, "shop");
    snapshot_copy(&home, &root, &home);
    let entry = SdkValue::map([
        ("kind", t("store_copy")),
        ("on", t(host)),
        ("by", t("op-gone")),
        ("at", SdkValue::Int(1)),
    ]);
    write_record(
        &paths::store_record(&home, "shop"),
        &home::with_field(record(&home), "leftovers", SdkValue::List(vec![entry])),
    )
    .unwrap();
    let stuck = paths::store_dir(&home, "shop").join("stuck");
    std::fs::create_dir(&stuck).unwrap();
    std::fs::write(stuck.join("kept"), b"kept").unwrap();
    std::fs::set_permissions(&stuck, std::fs::Permissions::from_mode(0o500)).unwrap();
    let removed = refusal(&home, "store.remove", &[("store", t("shop"))]);
    std::fs::set_permissions(&stuck, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(
        !paths::store_file(&root, "shop").exists(),
        "box kept its file"
    );
    assert!(!copy.exists(), "the host's leftover copy was not deleted");
    let message = &removed.message;
    assert_eq!(removed.code, "Failed", "{message}");
    assert!(!message.contains("nothing was changed"), "{message}");
    assert_eq!(deleted_of(&removed), ["box", host], "{message}");
    call_ok(&home, "store.remove", &[("store", t("shop"))]);
    assert!(!paths::store_dir(&home, "shop").exists());
    std::fs::remove_dir_all(home).unwrap();
    let _ = std::fs::remove_dir_all(root);
}

/// An ended restore's folder, `store/.restore-<tag>`, that names Store
/// `store` (its `store-name` file, as `backup.restore` writes it) and holds
/// a read-only subfolder no sweep can empty.
fn stuck_restore_folder(home: &Path, tag: &str, store: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let staging = home.join("store").join(format!(".restore-{tag}"));
    std::fs::create_dir(&staging).unwrap();
    std::fs::write(staging.join("store-name"), store).unwrap();
    std::fs::write(staging.join("lock"), b"").unwrap();
    let stuck = staging.join("stuck");
    std::fs::create_dir(&stuck).unwrap();
    std::fs::write(stuck.join("store.sqlite"), b"staged").unwrap();
    std::fs::set_permissions(&stuck, std::fs::Permissions::from_mode(0o500)).unwrap();
    staging
}

/// N3 (layerfs-project#373): `store remove` counts only the ended restore
/// folders of its own Store (or of none named) against F6. A folder of
/// Store `shop` that cannot go keeps `shop`; once it can, another Store's
/// folder that cannot go does not hold the remove, and stays.
#[test]
fn a_remove_is_held_only_by_its_own_stores_restore_folders() {
    use std::os::unix::fs::PermissionsExt;
    if layerfs_home::lock::flock::euid() == 0 {
        crate::invariants::not_run("a read-only folder does not stop uid 0");
        return;
    }
    let (home, root) = home_with_shop();
    let entry = SdkValue::map([
        ("kind", t("restore_staging")),
        ("on", t(layerfs_home::names::HOST_MACHINE)),
        ("by", t("op-gone")),
        ("at", SdkValue::Int(1)),
    ]);
    let path = paths::store_record(&home, "shop");
    let leftovers = SdkValue::List(vec![entry]);
    write_record(
        &path,
        &home::with_field(record(&home), "leftovers", leftovers),
    )
    .unwrap();
    let mine = stuck_restore_folder(&home, "mine", "shop");
    let theirs = stuck_restore_folder(&home, "theirs", "other");
    let open = |staging: &Path| {
        std::fs::set_permissions(
            staging.join("stuck"),
            std::fs::Permissions::from_mode(0o700),
        )
        .unwrap()
    };
    let held = call(&home, "store.remove", &[("store", t("shop"))]);
    open(&mine);
    let (code, message) = held.expect_err("a folder of shop's own was left, yet shop went");
    assert_eq!(code, "Failed", "{message}");
    assert!(paths::store_dir(&home, "shop").exists(), "{message}");
    // what is left of a folder still names its Store and keeps its lock
    // (#373 review item 6), so it still holds only its own Store's remove
    assert!(
        mine.join("store-name").is_file(),
        "shop's folder lost its name"
    );
    assert!(mine.join("lock").is_file(), "shop's folder lost its lock");
    assert!(
        theirs.join("store-name").is_file(),
        "the other folder lost its name"
    );
    let removed = call(&home, "store.remove", &[("store", t("shop"))]);
    open(&theirs);
    removed.unwrap_or_else(|(code, message)| {
        panic!("another Store's restore folder held shop's remove: {code}: {message}")
    });
    assert!(!paths::store_dir(&home, "shop").exists());
    assert!(!mine.exists(), "shop's own restore folder stayed");
    assert!(
        theirs.join("stuck").join("store.sqlite").exists(),
        "the other Store's folder lost its bytes"
    );
    std::fs::remove_dir_all(home).unwrap();
    let _ = std::fs::remove_dir_all(root);
}

/// #373 review item 6: an ended restore folder that names no Store (a
/// restore cut short between its lock and its `store-name` file, under the
/// home lock and before any download) holds no Store's remove: it is swept
/// and logged like any other, and one that cannot go stays for the next
/// sweep, but `shop`'s remove goes on.
#[test]
fn a_restore_folder_naming_no_store_holds_no_remove() {
    use std::os::unix::fs::PermissionsExt;
    if layerfs_home::lock::flock::euid() == 0 {
        crate::invariants::not_run("a read-only folder does not stop uid 0");
        return;
    }
    let (home, root) = home_with_shop();
    let entry = SdkValue::map([
        ("kind", t("restore_staging")),
        ("on", t(layerfs_home::names::HOST_MACHINE)),
        ("by", t("op-gone")),
        ("at", SdkValue::Int(1)),
    ]);
    write_record(
        &paths::store_record(&home, "shop"),
        &home::with_field(record(&home), "leftovers", SdkValue::List(vec![entry])),
    )
    .unwrap();
    let empty = home.join("store/.restore-readonly");
    std::fs::create_dir(&empty).unwrap();
    std::fs::write(empty.join("lock"), b"").unwrap();
    std::fs::set_permissions(&empty, std::fs::Permissions::from_mode(0o500)).unwrap();
    let nameless = stuck_restore_folder(&home, "nameless", "shop");
    std::fs::remove_file(nameless.join("store-name")).unwrap();
    let removed = call(&home, "store.remove", &[("store", t("shop"))]);
    std::fs::set_permissions(&empty, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(empty.join("lock").exists());
    std::fs::set_permissions(
        nameless.join("stuck"),
        std::fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    removed.unwrap_or_else(|(code, message)| {
        panic!("a restore folder naming no Store held shop's remove: {code}: {message}")
    });
    assert!(!paths::store_dir(&home, "shop").exists());
    assert!(
        nameless.join("stuck").join("store.sqlite").exists(),
        "the folder that stayed lost its bytes"
    );
    std::fs::remove_dir_all(home).unwrap();
    let _ = std::fs::remove_dir_all(root);
}

fn snapshot_copy(home: &Path, active: &Path, target: &Path) {
    use layerfs_store::backend::sqlite::step_request::{StepFrame, StoreStep};
    std::fs::copy(
        paths::store_file(active, "shop"),
        paths::store_file(target, "shop"),
    )
    .unwrap();
    let frame = StepFrame {
        store: "shop".to_owned(),
        store_record: Some(record(home)),
        step: StoreStep::Snapshot,
    }
    .placement("op-gone");
    layerfs_store::backend::sqlite::step_run::run(target, &frame).unwrap();
}
