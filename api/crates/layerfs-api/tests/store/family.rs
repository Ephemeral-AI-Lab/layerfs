//! sqlite Stores (#533 step 8, #536 §7.3; call surface 2.0): create on
//! native, list and get (records only and live), a move to a machine behind
//! a worker and a move back with history heads equal, the refusals of a
//! move, and the InUse refusals of a move and a remove.
use layerfs_api::home::{self, paths, read_record, write_record};
use layerfs_protocol::sdk::SdkValue;
use std::net::TcpListener;
use std::path::{Path, PathBuf};

static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn tempdir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "layerfs-stores-{tag}-{}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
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

/// [`call`] asking for the long form.
fn detail(
    home: &Path,
    name: &str,
    args: &[(&str, SdkValue)],
) -> Result<SdkValue, (String, String)> {
    let mut args = args.to_vec();
    args.push(("detail", SdkValue::Bool(true)));
    call(home, name, &args)
}

/// A home with machines `native` and `box`; `box` is a worker in this test
/// process whose root is a directory of its own.
fn home_with_box() -> (PathBuf, PathBuf) {
    let home = tempdir("home");
    home::open(&home).unwrap();
    // `box` records its provider name, as every 2.0 create does
    for (name, platform, vm_name) in [
        (layerfs_home::names::HOST_MACHINE, "host", None),
        ("box", "lima", Some("layerfs-test-box")),
    ] {
        let mut record = SdkValue::map([
            ("name", t(name)),
            ("platform", t(platform)),
            ("state", t("running")),
        ]);
        if let Some(vm_name) = vm_name {
            record = home::with_field(record, "vm_name", t(vm_name));
        }
        write_record(&paths::machine_record(&home, name), &record).unwrap();
    }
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
    (home, root)
}

#[test]
fn create_list_and_get() {
    use std::os::unix::fs::PermissionsExt;
    let (home, root) = home_with_box();
    // a pre-existing store directory with group/other access is refused up
    // front without changing the user's directory mode
    let bad_dir = paths::store_dir(&home, "open-dir");
    home::private_dir(bad_dir.parent().unwrap()).unwrap();
    std::fs::create_dir_all(&bad_dir).unwrap();
    std::fs::set_permissions(&bad_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    let (code, message) = call(&home, "store.create", &[("name", t("open-dir"))]).unwrap_err();
    assert_eq!(code, "Unsupported", "{message}");
    assert!(
        message.contains(&bad_dir.display().to_string()),
        "{message}"
    );
    assert!(
        message.contains("0755") && message.contains("0700"),
        "{message}"
    );
    assert!(
        message.contains(&format!("chmod 700 {}", bad_dir.display())),
        "{message}"
    );
    assert!(bad_dir.exists(), "user's existing directory is not deleted");
    assert_eq!(
        std::fs::metadata(&bad_dir).unwrap().permissions().mode() & 0o7777,
        0o755,
        "user's existing directory permissions are not modified"
    );
    std::fs::remove_dir_all(&bad_dir).unwrap();

    let made = detail(&home, "store.create", &[("name", t("shop"))]).unwrap();
    assert_eq!(
        std::fs::metadata(paths::store_dir(&home, "shop"))
            .unwrap()
            .permissions()
            .mode()
            & 0o7777,
        0o700,
        "a Store's own folder is 0700"
    );
    assert_eq!(made.get_text("outcome"), Some("created"));
    assert_eq!(
        made.get_text("machine"),
        Some(layerfs_home::names::HOST_MACHINE)
    );
    assert_eq!(made.get_text("engine"), Some("sqlite"));
    assert!(made.get_text("sqlite_version").is_some(), "{made:?}");
    assert!(
        made.get("cursor").is_none(),
        "the cursor key never leaves the home"
    );
    assert!(paths::store_file(&home, "shop").is_file());
    assert_eq!(
        call(&home, "store.create", &[("name", t("shop"))])
            .unwrap_err()
            .0,
        "Exists"
    );

    // the short form: a ready Store's row leaves its state out
    let short = call(&home, "store.list", &[]).unwrap();
    assert_eq!(
        layerfs_home::json::print(&short),
        r#"{"items":[{"store":"shop","engine":"sqlite","machine":"HOST_MACHINE"}]}"#
            .replace("HOST_MACHINE", layerfs_home::names::HOST_MACHINE)
    );
    let list = detail(&home, "store.list", &[]).unwrap();
    let SdkValue::List(items) = list.get("items").unwrap() else {
        panic!()
    };
    assert_eq!(items.len(), 1);
    // each item carries its records-only state
    assert_eq!(items[0].get_text("state"), Some("ready"), "{items:?}");
    assert_eq!(
        call(&home, "store.get", &[("store", t("nope"))])
            .unwrap_err()
            .0,
        "NotFound"
    );

    let got = call(&home, "store.get", &[("store", t("shop"))]).unwrap();
    assert_eq!(
        layerfs_home::json::print(&got),
        r#"{"engine":"sqlite","state":"ready","machine":"HOST_MACHINE"}"#
            .replace("HOST_MACHINE", layerfs_home::names::HOST_MACHINE)
    );
    // a live read finds the file and nobody holding it, and notes when
    let live = detail(
        &home,
        "store.get",
        &[("store", t("shop")), ("with", t("live"))],
    )
    .unwrap();
    assert_eq!(live.get_text("state"), Some("ready"), "{live:?}");
    assert!(live.get_text("observed_at").is_some(), "{live:?}");
    let section = live.get("live").unwrap();
    assert_eq!(section.get("holders"), Some(&SdkValue::List(vec![])));
    assert_eq!(section.get("behind"), Some(&SdkValue::List(vec![])));
    // after that read the records hold when it was observed: a ready
    // Store's short form leaves it out unless `--with live` asks (R3 F3);
    // the long form keeps it
    let got = call(&home, "store.get", &[("store", t("shop"))]).unwrap();
    assert_eq!(got.get("observed_at"), None, "{got:?}");
    let short = call(&home, "store.list", &[]).unwrap();
    assert_eq!(
        layerfs_home::json::print(&short),
        r#"{"items":[{"store":"shop","engine":"sqlite","machine":"HOST_MACHINE"}]}"#
            .replace("HOST_MACHINE", layerfs_home::names::HOST_MACHINE)
    );
    let long = detail(&home, "store.get", &[("store", t("shop"))]).unwrap();
    assert!(long.get_text("observed_at").is_some(), "{long:?}");
    let asked = call(
        &home,
        "store.get",
        &[("store", t("shop")), ("with", t("live"))],
    )
    .unwrap();
    assert!(asked.get_text("observed_at").is_some(), "{asked:?}");
    // nothing in the live section is news: it stays out (R4 F10)
    assert_eq!(asked.get("live"), None, "{asked:?}");
    std::fs::remove_dir_all(home).unwrap();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_store_is_pushed_to_a_worker_machine_and_pulled_back_with_equal_heads() {
    let (home, root) = home_with_box();
    call(&home, "store.create", &[("name", t("shop"))]).unwrap();
    let bytes = std::fs::read(paths::store_file(&home, "shop")).unwrap();

    let mut phases = Vec::new();
    let mut snap = Vec::new();
    let mut sent = Vec::new();
    let mut verified = Vec::new();
    let args = SdkValue::map([
        ("store", t("shop")),
        ("machine", t("box")),
        ("detail", SdkValue::Bool(true)),
    ]);
    let moved = layerfs_api::call(
        Some(crate::root::root_of(&home)),
        "store.move",
        args,
        &mut |event| {
            let progress = event.get("progress").unwrap();
            let phase = progress.get_text("phase").unwrap();
            if phases.last().map(String::as_str) != Some(phase) {
                phases.push(phase.to_owned());
            }
            // bytes while hashing (`snapshot`, `verify`) or sending (`send`),
            // null in every other phase (#536 §10b)
            let (done, total) = (progress.get("done"), progress.get("total"));
            match phase {
                "snapshot" => snap.push((done.cloned(), total.cloned())),
                "send" => sent.push((done.cloned(), total.cloned())),
                "verify" => verified.push((done.cloned(), total.cloned())),
                _ => assert_eq!(
                    (done, total),
                    (Some(&SdkValue::Null), Some(&SdkValue::Null))
                ),
            }
        },
    )
    .unwrap();
    assert_eq!(
        phases,
        ["check", "snapshot", "send", "verify", "install", "record", "retire"]
    );
    let all = SdkValue::Int(bytes.len() as i64);
    assert_eq!(
        snap,
        vec![
            (Some(SdkValue::Null), Some(SdkValue::Null)),
            (Some(SdkValue::Int(0)), Some(all.clone())),
            (Some(all.clone()), Some(all.clone())),
        ]
    );
    assert_eq!(
        sent.first(),
        Some(&(Some(SdkValue::Int(0)), Some(all.clone())))
    );
    assert_eq!(sent.last(), Some(&(Some(all.clone()), Some(all.clone()))));
    assert_eq!(
        verified,
        vec![
            (Some(SdkValue::Null), Some(SdkValue::Null)),
            (Some(SdkValue::Int(0)), Some(all.clone())),
            (Some(all.clone()), Some(all.clone())),
        ]
    );
    assert_eq!(moved.get_text("outcome"), Some("moved"));
    assert_eq!(moved.get_int("moved_bytes"), Some(bytes.len() as i64));
    let heads = moved.get("heads_sha256").cloned().unwrap();
    assert!(
        !paths::store_file(&home, "shop").exists(),
        "the source copy is retired"
    );
    assert_eq!(
        std::fs::read(paths::store_file(&root, "shop")).unwrap(),
        bytes
    );
    let record = read_record(&paths::store_record(&home, "shop"))
        .unwrap()
        .unwrap();
    assert_eq!(record.get_text("machine"), Some("box"));
    assert_eq!(record.get("op"), None, "a finished push drops `op`");
    assert!(crate::invariants::transfer_retired(&record));
    // the list finds it ready there, and records the move
    let listed = detail(&home, "store.list", &[]).unwrap();
    let Some(SdkValue::List(items)) = listed.get("items") else {
        panic!("{listed:?}")
    };
    assert_eq!(items[0].get_text("machine"), Some("box"));
    assert_eq!(items[0].get_text("state"), Some("ready"), "{items:?}");
    let last = items[0].get("last_transfer").unwrap();
    assert_eq!(last.get_text("call"), Some("move"));
    assert_eq!(last.get_text("to"), Some("box"));
    assert_eq!(last.get("heads_sha256"), Some(&heads));
    assert_eq!(last.get("retired"), Some(&SdkValue::Bool(true)));

    // a second move there answers unchanged with no bytes sent or records written
    let same = call(
        &home,
        "store.move",
        &[("store", t("shop")), ("machine", t("box"))],
    )
    .unwrap();
    assert_eq!(same, SdkValue::map([("moved_bytes", SdkValue::Int(0))]));
    let same_detail = detail(
        &home,
        "store.move",
        &[("store", t("shop")), ("machine", t("box"))],
    )
    .unwrap();
    assert_eq!(same_detail.get_int("moved_bytes"), Some(0));
    assert_eq!(same_detail.get_text("outcome"), Some("unchanged"));
    assert_eq!(same_detail.get_text("store"), Some("shop"));
    assert_eq!(same_detail.get_text("from"), Some("box"));
    assert_eq!(same_detail.get_text("to"), Some("box"));
    assert_eq!(same_detail.get("heads_sha256"), Some(&SdkValue::Null));

    let mut pull_snap = Vec::new();
    let mut pull_verified = Vec::new();
    let back = layerfs_api::call(
        Some(crate::root::root_of(&home)),
        "store.move",
        SdkValue::map([
            ("store", t("shop")),
            ("machine", t(layerfs_home::names::HOST_MACHINE)),
            ("detail", SdkValue::Bool(true)),
        ]),
        &mut |event| {
            let progress = event.get("progress").unwrap();
            let phase = progress.get_text("phase").unwrap();
            let (done, total) = (
                progress.get("done").cloned(),
                progress.get("total").cloned(),
            );
            match phase {
                "snapshot" => pull_snap.push((done, total)),
                "verify" => pull_verified.push((done, total)),
                _ => {}
            }
        },
    )
    .unwrap();
    assert_eq!(
        pull_snap,
        vec![
            (Some(SdkValue::Null), Some(SdkValue::Null)),
            (Some(SdkValue::Int(0)), Some(all.clone())),
            (Some(all.clone()), Some(all.clone())),
        ]
    );
    assert_eq!(
        pull_verified,
        vec![
            (Some(SdkValue::Null), Some(SdkValue::Null)),
            (Some(SdkValue::Int(0)), Some(all.clone())),
            (Some(all.clone()), Some(all)),
        ]
    );
    assert_eq!(back.get_text("from"), Some("box"));
    assert_eq!(back.get_text("to"), Some(layerfs_home::names::HOST_MACHINE));
    assert_eq!(back.get("heads_sha256"), Some(&heads));
    assert_eq!(
        std::fs::read(paths::store_file(&home, "shop")).unwrap(),
        bytes
    );
    assert!(!paths::store_file(&root, "shop").exists());
    std::fs::remove_dir_all(home).unwrap();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn move_and_remove_refuse_a_store_in_use_and_remove_deletes_it() {
    let (home, root) = home_with_box();
    call(&home, "store.create", &[("name", t("shop"))]).unwrap();
    // process 1 is always alive: its lease holds the Store
    let lease = paths::lease_dir(&home, "shop").join("1");
    std::fs::create_dir_all(lease.parent().unwrap()).unwrap();
    std::fs::write(&lease, "1\n").unwrap();
    let moved = call(
        &home,
        "store.move",
        &[("store", t("shop")), ("machine", t("box"))],
    );
    assert_eq!(moved.unwrap_err().0, "InUse");
    assert_eq!(
        call(&home, "store.remove", &[("store", t("shop"))])
            .unwrap_err()
            .0,
        "InUse"
    );
    // a holder is no state of the Store: a live read names it
    let live = call(
        &home,
        "store.get",
        &[("store", t("shop")), ("with", t("live"))],
    )
    .unwrap();
    assert_eq!(live.get_text("state"), Some("ready"), "{live:?}");
    assert_eq!(
        live.get("live").and_then(|live| live.get("holders")),
        Some(&SdkValue::List(vec![SdkValue::Int(1)]))
    );
    std::fs::remove_file(&lease).unwrap();

    // a failed phase keeps what exists: the target already has a file
    std::fs::create_dir_all(paths::store_dir(&root, "shop")).unwrap();
    std::fs::write(paths::store_file(&root, "shop"), b"x").unwrap();
    let (code, message) = call(
        &home,
        "store.move",
        &[("store", t("shop")), ("machine", t("box"))],
    )
    .unwrap_err();
    assert_eq!(code, "Exists", "{message}");
    assert!(message.contains("check"), "{message}");
    assert!(paths::store_file(&home, "shop").is_file());
    let record = read_record(&paths::store_record(&home, "shop"))
        .unwrap()
        .unwrap();
    assert_eq!(
        record.get_text("machine"),
        Some(layerfs_home::names::HOST_MACHINE)
    );

    call(&home, "store.remove", &[("store", t("shop"))]).unwrap();
    assert!(!paths::store_dir(&home, "shop").exists());
    std::fs::remove_dir_all(home).unwrap();
    let _ = std::fs::remove_dir_all(root);
}

/// The frames a killed opener leaves in `file`'s write-ahead log (#12): one
/// writable session saves an object and the process ends without closing it
/// (`process::exit` runs no destructor), which is what a `SIGKILL`ed opener
/// leaves. It runs as a child of the test below, never on its own.
#[test]
#[ignore = "child of snapshot_checkpoints_an_unheld_leftover_wal_before_moving_either_way"]
fn a_killed_opener_leaves_its_log_frames() {
    let Ok(home) = std::env::var("LAYERFS_TEST_WAL_HOME") else {
        return;
    };
    let Ok(file) = std::env::var("LAYERFS_TEST_WAL_FILE") else {
        return;
    };
    let home = PathBuf::from(home);
    let record = read_record(&paths::store_record(&home, "shop"))
        .unwrap()
        .unwrap();
    let identity = layerfs_store::admin::record::identity::identity_of(&record).unwrap();
    let handles = layerfs_persistence::SqliteHandles::open_writable(
        layerfs_persistence::PersistenceConfig::sqlite(&file)
            .with_sqlite_profile(layerfs_persistence::SqlitePersistenceProfile::Normal),
        &identity.binding,
        identity.cursor_key,
    )
    .unwrap();
    save_one_object(&handles);
    std::process::exit(70);
}

/// One committed save, whose frames sit in the log until a checkpoint.
fn save_one_object(handles: &layerfs_persistence::SqliteHandles) {
    let storage = layerfs_storage::Storage::new(handles.storage.clone()).unwrap();
    let save = storage.begin_save().unwrap();
    let policy = storage.policy();
    let root = layerfs_telemetry::timer::Timing::disabled("construct", |scope| {
        layerfs_content::construct_bytes(
            policy.construction(),
            &policy.construction().capacities(),
            b"leftover write-ahead log frames",
            &mut save.sink(),
            scope.child("content"),
        )
    })
    .0
    .unwrap()
    .root;
    save.finish().unwrap();
    let _ = root;
}

/// Runs the child above on Store file `file`, which leaves a killed opener's
/// non-empty write-ahead log beside it.
fn kill_an_opener(home: &Path, file: &Path) {
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "family::a_killed_opener_leaves_its_log_frames",
            "--ignored",
            "--nocapture",
        ])
        .env("LAYERFS_TEST_WAL_HOME", home)
        .env("LAYERFS_TEST_WAL_FILE", file)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap();
    assert_eq!(
        child.code(),
        Some(70),
        "the child did not leave its log unclosed"
    );
}

fn wal_bytes(file: &Path) -> u64 {
    std::fs::metadata(file.with_file_name("store.sqlite-wal")).map_or(0, |meta| meta.len())
}

#[test]
fn remove_checks_the_binding_and_keeps_its_proof_across_a_wal_checkpoint() {
    let (home, root) = home_with_box();
    call(&home, "store.create", &[("name", t("shop"))]).unwrap();
    layerfs_api::close_idle(std::time::Duration::ZERO);
    let file = paths::store_file(&home, "shop");
    kill_an_opener(&home, &file);
    assert!(wal_bytes(&file) > 0);
    call(&home, "store.remove", &[("store", t("shop"))]).unwrap();
    assert!(!paths::store_dir(&home, "shop").exists());
    std::fs::remove_dir_all(home).unwrap();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn snapshot_checkpoints_an_unheld_leftover_wal_before_moving_either_way() {
    use std::os::unix::fs::PermissionsExt;
    let (home, root) = home_with_box();
    std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
    let folder = tempdir("folder");
    std::fs::write(folder.join("README.md"), b"hello\n").unwrap();
    call(&home, "store.create", &[("name", t("shop"))]).unwrap();
    call(
        &home,
        "project.init",
        &[
            ("project", t("shop/api")),
            ("folder", t(&folder.display().to_string())),
        ],
    )
    .unwrap();
    call(
        &home,
        "branch.fork",
        &[
            ("project", t("shop/api")),
            ("name", t("dev")),
            ("from", t("main")),
        ],
    )
    .unwrap();
    call(
        &home,
        "file.write",
        &[
            ("project", t("shop/api")),
            ("branch", t("dev")),
            ("path", t("/README.md")),
            ("content", t("from-wal\n")),
            ("message", t("wal commit")),
        ],
    )
    .unwrap();
    layerfs_api::close_idle(std::time::Duration::ZERO);
    let store_path = paths::store_file(&home, "shop");
    assert_eq!(wal_bytes(&store_path), 0, "a closed Store keeps no log");

    // a killed opener's log on native: `store.move` folds it in and sends
    kill_an_opener(&home, &store_path);
    assert!(wal_bytes(&store_path) > 0, "the killed opener kept its log");
    let pushed = detail(
        &home,
        "store.move",
        &[("store", t("shop")), ("machine", t("box"))],
    )
    .unwrap();
    assert_eq!(pushed.get_text("to"), Some("box"));
    assert_eq!(wal_bytes(&store_path), 0, "the push folded the log in");

    // and on the machine: the move back folds it in there before reading
    let remote = paths::store_file(&root, "shop");
    kill_an_opener(&home, &remote);
    assert!(wal_bytes(&remote) > 0, "the killed opener kept its log");
    let pulled = detail(
        &home,
        "store.move",
        &[
            ("store", t("shop")),
            ("machine", t(layerfs_home::names::HOST_MACHINE)),
        ],
    )
    .unwrap();
    assert_eq!(
        pulled.get_text("to"),
        Some(layerfs_home::names::HOST_MACHINE)
    );
    let read = call(
        &home,
        "file.read",
        &[
            ("project", t("shop/api")),
            ("branch", t("dev")),
            ("path", t("/README.md")),
        ],
    )
    .unwrap();
    assert_eq!(read.get_text("text"), Some("from-wal\n"));

    layerfs_api::close_idle(std::time::Duration::ZERO);
    std::fs::remove_dir_all(home).unwrap();
    let _ = std::fs::remove_dir_all(root);
    let _ = std::fs::remove_dir_all(folder);
}

#[test]
fn compact_of_a_remote_sqlite_store_takes_its_machines_worker_route() {
    let home = tempdir("compact-home");
    home::open(&home).unwrap();
    write_record(
        &paths::store_record(&home, "shop"),
        &SdkValue::map([
            ("name", t("shop")),
            ("kind", t("sqlite")),
            ("binding", SdkValue::Bytes(vec![7; 16])),
            ("cursor", SdkValue::Bytes(vec![8; 32])),
            ("profile", t("normal")),
            ("machine", t("box")),
        ]),
    )
    .unwrap();
    write_record(
        &paths::machine_record(&home, "box"),
        &SdkValue::map([
            ("name", t("box")),
            ("platform", t("lima")),
            ("vm_name", t("layerfs-00000000-box")),
        ]),
    )
    .unwrap();
    // No worker is recorded for `box`: the call takes the machine's worker
    // route (spec S6, #42 D5), starts nothing and is `Unavailable` naming the
    // fix. It never compacts a file here instead.
    let (code, message) = call(&home, "store.compact", &[("store", t("shop"))]).unwrap_err();
    assert_eq!(code, "Unavailable", "{message}");
    assert!(message.contains("layerfs machine start box"), "{message}");
    assert!(
        !paths::store_file(&home, "shop").exists(),
        "the refusal opened no Store"
    );
    std::fs::remove_dir_all(home).unwrap();
}
