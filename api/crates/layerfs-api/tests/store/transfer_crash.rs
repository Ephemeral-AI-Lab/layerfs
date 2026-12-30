//! A move either way stopped at a phase (#536 §7.1, §7.3, H4–H6; lane K1's
//! terminal-pass item 7). The binding calls the progress handler
//! synchronously at a progress event, so a panic there stands in
//! for a kill at that point: the record keeps what a killed process would
//! leave, and its owner is then made gone. The calls that clear what is left
//! are the ones the refusals and the doctor name. A worker served in this
//! process stands in for the machine.
use crate::invariants::{
    assert_settled_invariants, DoctorCheck, FileCheck, LeftoverScope, MountCheck, SettledExpect,
};
use layerfs_api::home::{self, paths, read_record, write_record};
use layerfs_home::names::HOST_MACHINE;
use layerfs_protocol::sdk::SdkValue;
use std::net::TcpListener;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};

static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn tempdir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "layerfs-crash-{tag}-{}-{}",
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

fn map(args: &[(&str, SdkValue)]) -> SdkValue {
    SdkValue::Map(
        args.iter()
            .map(|(n, v)| ((*n).to_owned(), v.clone()))
            .collect(),
    )
}

fn call(home: &Path, name: &str, args: &[(&str, SdkValue)]) -> Result<SdkValue, (String, String)> {
    layerfs_api::call(
        Some(crate::root::root_of(home)),
        name,
        map(args),
        &mut |_| {},
    )
    .map_err(|r| (r.code, r.message))
}

fn call_ok(home: &Path, name: &str, args: &[(&str, SdkValue)]) -> SdkValue {
    call(home, name, args).unwrap_or_else(|(code, message)| panic!("{name}: {code}: {message}"))
}

/// A home with machines `native` and `box` (a worker in this process whose
/// root is a directory of its own) and Store `shop` on native with project
/// `api` recorded.
fn home_with_shop() -> (PathBuf, PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let home = tempdir("home");
    std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
    home::open(&home).unwrap();
    let home_id = layerfs_home::disk::opened(&home).unwrap().id;
    let box_vm = layerfs_machine::record::machine::vm_name(&home_id, "box");
    let rec_v = SdkValue::Int(layerfs_home::disk::RECORD_VERSION);
    // `box` records its provider name, as every 2.0 create does
    for (name, platform, vm_name) in [
        (layerfs_home::names::HOST_MACHINE, "host", None),
        ("box", "lima", Some(box_vm.as_str())),
    ] {
        let mut record = SdkValue::map([
            ("v", rec_v.clone()),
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
    call_ok(&home, "store.create", &[("name", t("shop"))]);
    let src = tempdir("src");
    std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(src.join("a"), b"the retained bytes\n").unwrap();
    call_ok(
        &home,
        "project.init",
        &[
            ("project", t("shop/api")),
            ("folder", t(src.to_str().unwrap())),
        ],
    );
    std::fs::remove_dir_all(&src).unwrap();
    (home, root)
}

fn record(home: &Path) -> SdkValue {
    read_record(&paths::store_record(home, "shop"))
        .unwrap()
        .unwrap()
}

/// Runs `name` until its progress reaches `phase`, and stops it there
/// (a panic: nothing after the event runs); answers the record's `op` as
/// the stop left it, its owner then made gone (another start time).
fn stopped_at(home: &Path, name: &str, args: &[(&str, SdkValue)], phase: &str) -> SdkValue {
    assert_eq!(name, "store.move");
    let args = map(args);
    let store = args.get_text("store").unwrap().to_owned();
    let machine = args.get_text("machine").unwrap().to_owned();
    let home_owned = home.to_path_buf();
    let stopped = std::panic::catch_unwind(AssertUnwindSafe(|| {
        let mut sink = |event: SdkValue| {
            let progress = event.get("progress").unwrap();
            if progress.get_text("phase") == Some(phase) {
                panic!("stopped at {phase}");
            }
        };
        let mut events = layerfs_home::reply::events::Events::new(&mut sink);
        layerfs_store::admin::with_users::move_to(
            &home_owned,
            &mut events,
            &store,
            &machine,
            &layerfs_sandbox::users::STORE,
        )
    }));
    assert!(stopped.is_err(), "{name} ran past {phase}: {stopped:?}");
    let op = record(home).get("op").cloned().expect("an op is left");
    let owner = op.get("owner").cloned().unwrap();
    let start: u64 = owner.get_text("pid_start").unwrap().parse().unwrap();
    let gone = home::with_field(owner, "pid_start", t(&(start + 1).to_string()));
    let op = home::with_field(op, "owner", gone);
    let path = paths::store_record(home, "shop");
    write_record(&path, &home::with_field(record(home), "op", op.clone())).unwrap();
    op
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

/// The home doctor's `home.record` findings on Store `shop` as `(status,
/// message, fix)`.
fn doctor_on_shop(home: &Path) -> Vec<(String, String, String)> {
    let report = call_ok(home, "home.doctor", &[("detail", SdkValue::Bool(true))]);
    if report.get_text("check") != Some("home.record") {
        return Vec::new();
    }
    let status = report.get_text("status").unwrap_or("").to_owned();
    let fix = report.get_text("fix").unwrap_or("").to_owned();
    let Some(SdkValue::List(items)) = report.get("evidence").and_then(|e| e.get("problems")) else {
        return Vec::new();
    };
    items
        .iter()
        .filter(|p| p.get_text("kind") == Some("store") && p.get_text("name") == Some("shop"))
        .map(|p| {
            (
                status.clone(),
                p.get_text("message").unwrap_or("").to_owned(),
                fix.clone(),
            )
        })
        .collect()
}

#[test]
fn losing_the_installed_target_before_publication_preserves_the_source() {
    let (home, guest) = home_with_shop();
    let mut touched = false;
    let mut sink = |event: SdkValue| {
        if event.get("progress").unwrap().get_text("phase") == Some("record") {
            std::fs::remove_file(shop_file(&guest)).unwrap();
            touched = true;
        }
    };
    let mut events = layerfs_home::reply::events::Events::new(&mut sink);
    let result = layerfs_store::admin::with_users::move_to(
        &home,
        &mut events,
        "shop",
        "box",
        &layerfs_sandbox::users::STORE,
    );
    assert!(touched);
    assert!(result.is_err(), "{result:?}");
    assert!(shop_file(&home).exists());
    assert_eq!(record(&home).get_text("machine"), Some(HOST_MACHINE));
    assert_eq!(
        read(&home).unwrap().get_text("text"),
        Some("the retained bytes\n")
    );
    std::fs::remove_dir_all(home).unwrap();
    let _ = std::fs::remove_dir_all(guest);
}

#[test]
fn replaced_evidence_prevents_retirement_in_both_directions() {
    for pull in [false, true] {
        for field in ["op", "leftovers", "machine", "binding"] {
            refuse_changed_retirement(pull, field);
        }
    }
}

fn refuse_changed_retirement(pull: bool, field: &str) {
    let mut changed = None;
    let (home, guest) = home_with_shop();
    let push = [("store", t("shop")), ("machine", t("box"))];
    if pull {
        call_ok(&home, "store.move", &push);
    }
    let to = if pull { HOST_MACHINE } else { "box" };
    let refusal = layerfs_api::call(
        Some(crate::root::root_of(&home)),
        "store.move",
        map(&[("store", t("shop")), ("machine", t(to))]),
        &mut |event| {
            if event.get("progress").unwrap().get_text("phase") == Some("retire") {
                let saved = record(&home);
                let Some(SdkValue::List(items)) = saved.get("leftovers") else {
                    panic!("missing source");
                };
                let other = home::with_field(items[0].clone(), "by", t("different-move"));
                let value = match field {
                    "op" => {
                        home::with_field(saved.get("op").unwrap().clone(), "phase", t("changed"))
                    }
                    "machine" => t("other"),
                    "binding" => SdkValue::Bytes(vec![3; 32]),
                    _ => SdkValue::List(vec![other]),
                };
                let next = home::with_field(saved, field, value);
                write_record(&paths::store_record(&home, "shop"), &next).unwrap();
                changed = Some(next);
            }
        },
    )
    .unwrap_err();
    assert_eq!(refusal.code, "Conflict");
    let same_place = matches!(field, "op" | "leftovers");
    assert_eq!(
        refusal.detail.get_text("authority"),
        same_place.then_some(to)
    );
    if field != "leftovers" {
        assert_eq!(Some(record(&home)), changed);
    }
    assert_eq!(refusal.detail.get("retired"), Some(&SdkValue::Bool(false)));
    assert!(shop_file(&home).is_file() && shop_file(&guest).is_file());
    std::fs::remove_dir_all(home).unwrap();
    std::fs::remove_dir_all(guest).unwrap();
}

#[test]
fn replaced_evidence_prevents_local_upgrade_of_a_different_store() {
    let (home, guest) = home_with_shop();
    let path = paths::store_record(&home, "shop");
    let saved = record(&home);
    let next = home::with_field(saved.clone(), "binding", SdkValue::Bytes(vec![7; 32]));
    write_record(&path, &next).unwrap();
    let args = [("store", t("shop"))];
    let (code, why) = call(&home, "store.upgrade", &args).unwrap_err();
    assert_eq!(code, "Busy", "{why}");
    assert!(why.contains("replaced"), "{why}");
    assert!(record(&home).get("op").is_none());
    write_record(&path, &saved).unwrap();
    call_ok(&home, "store.upgrade", &args);
    std::fs::remove_dir_all(home).unwrap();
    std::fs::remove_dir_all(guest).unwrap();
}

#[test]
fn snapshot_does_not_require_the_target_for_local_removal() {
    let (home, guest) = home_with_shop();
    let push = [("store", t("shop")), ("machine", t("box"))];
    let op = stopped_at(&home, "store.move", &push, "snapshot");
    assert_eq!(op.get_text("phase"), Some("check"));
    assert!(!paths::store_file(&guest, "shop").exists());
    std::fs::remove_file(paths::worker_record(&home, "box")).unwrap();
    call_ok(&home, "store.remove", &[("store", t("shop"))]);
    assert!(!paths::store_file(&home, "shop").exists());
    std::fs::remove_dir_all(home).unwrap();
    std::fs::remove_dir_all(guest).unwrap();
}

#[test]
#[cfg(target_os = "linux")]
fn interrupted_first_piece_can_be_retried() {
    use layerfs_store::backend::sqlite::step_request::{StepFrame, StoreStep};
    use nix::sys::resource::{setrlimit, Resource};
    use std::os::unix::process::ExitStatusExt;

    if let Some(root) = std::env::var_os("LAYERFS_TEST_PIECE_ROOT") {
        let bytes = vec![42; 4096];
        let step = StepFrame::on("shop", StoreStep::Write { offset: 0, bytes })
            .placement(&std::env::var("LAYERFS_TEST_PIECE_OWNER").unwrap());
        setrlimit(Resource::RLIMIT_CORE, 0, 0).unwrap();
        setrlimit(Resource::RLIMIT_FSIZE, 1024, 1024).unwrap();
        let result = layerfs_store::backend::sqlite::step_run::run(Path::new(&root), &step);
        panic!("expected the writer to be interrupted, got {result:?}");
    }
    let (home, guest) = home_with_shop();
    let push = [("store", t("shop")), ("machine", t("box"))];
    let op = stopped_at(&home, "store.move", &push, "send");
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "transfer_crash::interrupted_first_piece_can_be_retried",
            "--nocapture",
        ])
        .env("LAYERFS_TEST_PIECE_OWNER", op.get_text("id").unwrap())
        .env("LAYERFS_TEST_PIECE_ROOT", &guest)
        .status()
        .unwrap();
    assert_eq!(status.signal(), Some(nix::libc::SIGXFSZ));
    let incoming = paths::store_file(&guest, "shop").with_extension("sqlite.incoming");
    if let Ok(meta) = incoming.metadata() {
        if !meta.created().is_ok_and(|t| t >= std::time::UNIX_EPOCH) {
            // Without stable birth times, never claim a killed writer's file.
            let saved = std::fs::read(&incoming).unwrap();
            assert!(call(&home, "store.move", &push).is_err());
            assert_eq!(std::fs::read(&incoming).unwrap(), saved);
            std::fs::remove_file(&incoming).unwrap();
        }
    }
    assert_eq!(
        read(&home).unwrap().get_text("text"),
        Some("the retained bytes\n")
    );
    call_ok(&home, "store.move", &push);
    assert_eq!(record(&home).get_text("machine"), Some("box"));
    call_ok(&home, "store.remove", &[("store", t("shop"))]);
    std::fs::remove_dir_all(home).unwrap();
    std::fs::remove_dir_all(guest).unwrap();
}

#[test]
fn foreign_staging_never_acquires_a_new_cleanup_owner() {
    let (home, guest) = home_with_shop();
    let push = [("store", t("shop")), ("machine", t("box"))];
    let incoming = paths::store_file(&guest, "shop").with_extension("sqlite.incoming");
    std::fs::create_dir_all(incoming.parent().unwrap()).unwrap();
    let before = record(&home).get("leftovers").cloned();
    for contents in [b"".as_slice(), b"independent"] {
        std::fs::write(&incoming, contents).unwrap();
        for _ in 0..2 {
            assert_eq!(call(&home, "store.move", &push).unwrap_err().0, "Conflict");
            assert_eq!(record(&home).get("leftovers"), before.as_ref());
            assert_eq!(std::fs::read(&incoming).unwrap(), contents);
        }
    }
    call_ok(&home, "store.remove", &[("store", t("shop"))]);
    assert_eq!(std::fs::read(&incoming).unwrap(), b"independent");
    std::fs::remove_dir_all(home).unwrap();
    std::fs::remove_dir_all(guest).unwrap();
}

#[test]
fn an_interrupted_send_cannot_authorize_removing_an_unrelated_target() {
    let (home, guest) = home_with_shop();
    let push = [("store", t("shop")), ("machine", t("box"))];
    let op = stopped_at(&home, "store.move", &push, "send");
    assert_eq!(op.get_text("phase"), Some("send"));
    let settled = layerfs_store::admin::record::settle::settle_dead(&home, "shop")
        .unwrap()
        .unwrap();
    let pending = settled.leftovers();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].kind, "partial");
    assert_eq!(pending[0].on, "box");
    assert_eq!(Some(pending[0].by.as_str()), op.get_text("id"));
    let destination = paths::store_file(&guest, "shop");
    std::fs::create_dir_all(destination.parent().unwrap()).unwrap();
    std::fs::write(&destination, b"independent").unwrap();
    assert!(call(&home, "store.move", &push).is_err());
    assert_eq!(std::fs::read(&destination).unwrap(), b"independent");
    assert_eq!(record(&home).get_text("machine"), Some(HOST_MACHINE));
    assert_eq!(
        read(&home).unwrap().get_text("text"),
        Some("the retained bytes\n")
    );
    std::fs::remove_dir_all(home).unwrap();
    std::fs::remove_dir_all(guest).unwrap();
}

#[test]
fn a_move_stopped_between_install_and_record_is_ready_and_settles_to_last_op() {
    let (home, root) = home_with_shop();
    let bytes = std::fs::read(paths::store_file(&home, "shop")).unwrap();
    let push = [("store", t("shop")), ("machine", t("box"))];

    // The install event precedes the install boundary. Only staging may exist.
    let op = stopped_at(&home, "store.move", &push, "install");
    assert_eq!(op.get_text("phase"), Some("send"));
    assert_eq!(op.get("uncertain"), Some(&SdkValue::Bool(false)));
    assert!(!paths::store_file(&root, "shop").exists());
    assert_settled_invariants(
        &home,
        "shop",
        &SettledExpect {
            call: "store.move",
            phase: Some("send"),
            committed: false,
            machine: Some(HOST_MACHINE),
            retired: None,
            format_status: None,
            branch_heads: None,
            file: Some(FileCheck::Read {
                project: "shop/api",
                branch: "main",
                path: "/a",
                expected_text: Some("the retained bytes\n"),
            }),
            mount: MountCheck::NotApplicable(
                "transfer_crash compares exact store.sqlite bytes across moves",
            ),
            leftovers: None,
        },
    );
    // The next push can clean this partial copy and proceed.
    call_ok(&home, "store.move", &push);
    assert_eq!(record(&home).get_text("machine"), Some("box"));
    assert_settled_invariants(
        &home,
        "shop",
        &SettledExpect {
            call: "store.move",
            phase: None,
            committed: true,
            machine: Some("box"),
            retired: Some(true),
            format_status: None,
            branch_heads: None,
            file: Some(FileCheck::Read {
                project: "shop/api",
                branch: "main",
                path: "/a",
                expected_text: Some("the retained bytes\n"),
            }),
            mount: MountCheck::NotApplicable("Store is on fake in-process lima worker box"),
            leftovers: Some(LeftoverScope {
                other_root: Some(&root),
                doctor: DoctorCheck::None,
            }),
        },
    );
    call_ok(
        &home,
        "store.move",
        &[
            ("store", t("shop")),
            ("machine", t(layerfs_home::names::HOST_MACHINE)),
        ],
    );

    // stopped after install, before record: the target holds the installed
    // copy and the intent was written uncertain before install began
    let op = stopped_at(&home, "store.move", &push, "record");
    assert_eq!(op.get_text("phase"), Some("install"));
    assert_eq!(op.get("uncertain"), Some(&SdkValue::Bool(true)));
    assert_eq!(
        std::fs::read(paths::store_file(&root, "shop")).unwrap(),
        bytes
    );
    assert!(paths::store_file(&home, "shop").exists());
    assert_eq!(
        record(&home).get_text("machine"),
        Some(layerfs_home::names::HOST_MACHINE)
    );

    // dead op does not mark `store.get` broken unresolved: `home.doctor` reports
    // an unresolved `home.record` error. Only explicit recovery settles it.
    let status = call_ok(&home, "store.get", &[("store", t("shop"))]);
    assert_eq!(status.get_text("state"), Some("ready"));
    assert_eq!(status.get_text("reason"), None);
    assert_eq!(status.get_text("fix"), None);
    assert!(record(&home).get("op").is_some());
    let found = doctor_on_shop(&home);
    assert!(
        found
            .iter()
            .any(|(status, message, _)| status == "error" && message.contains("unresolved")),
        "{found:?}"
    );
    assert!(record(&home).get("op").is_some());
    let pending = record(&home);
    call_ok(&home, "project.list", &[("store", t("shop"))]);
    assert_eq!(
        read(&home).unwrap().get_text("text"),
        Some("the retained bytes\n")
    );
    assert_eq!(record(&home).get("op"), pending.get("op"));
    layerfs_store::admin::record::settle::settle_dead(&home, "shop").unwrap();
    let settled = record(&home);
    assert_eq!(settled.get("op"), None);
    assert_eq!(
        settled.get("last_op").and_then(|v| v.get_text("outcome")),
        Some("stopped")
    );
    assert_settled_invariants(
        &home,
        "shop",
        &SettledExpect {
            call: "store.move",
            phase: Some("install"),
            committed: false,
            machine: Some(HOST_MACHINE),
            retired: None,
            format_status: None,
            branch_heads: None,
            file: Some(FileCheck::Read {
                project: "shop/api",
                branch: "main",
                path: "/a",
                expected_text: Some("the retained bytes\n"),
            }),
            mount: MountCheck::NotApplicable(
                "transfer_crash compares exact store.sqlite bytes across moves",
            ),
            leftovers: None,
        },
    );

    // the next move deletes the leftover copy on `box`, then moves cleanly
    let moved = call_ok(
        &home,
        "store.move",
        &[
            ("store", t("shop")),
            ("machine", t("box")),
            ("detail", SdkValue::Bool(true)),
        ],
    );
    assert_eq!(
        moved.get("moved_bytes"),
        Some(&SdkValue::Int(bytes.len() as i64))
    );
    let now = record(&home);
    assert_eq!(now.get_text("machine"), Some("box"));
    assert_eq!(now.get("op"), None);
    assert_eq!(
        std::fs::read(paths::store_file(&root, "shop")).unwrap(),
        bytes
    );
    assert!(!paths::store_file(&home, "shop").exists());
    assert_settled_invariants(
        &home,
        "shop",
        &SettledExpect {
            call: "store.move",
            phase: None,
            committed: true,
            machine: Some("box"),
            retired: Some(true),
            format_status: None,
            branch_heads: None,
            file: Some(FileCheck::Read {
                project: "shop/api",
                branch: "main",
                path: "/a",
                expected_text: Some("the retained bytes\n"),
            }),
            mount: MountCheck::NotApplicable("Store is on fake in-process lima worker box"),
            leftovers: Some(LeftoverScope {
                other_root: Some(&root),
                doctor: DoctorCheck::None,
            }),
        },
    );
    std::fs::remove_dir_all(home).unwrap();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_move_here_stopped_between_install_and_record_is_cleared_by_a_new_move_here() {
    let (home, root) = home_with_shop();
    let bytes = std::fs::read(paths::store_file(&home, "shop")).unwrap();
    call_ok(
        &home,
        "store.move",
        &[("store", t("shop")), ("machine", t("box"))],
    );
    let pull = [
        ("store", t("shop")),
        ("machine", t(layerfs_home::names::HOST_MACHINE)),
    ];
    let op = stopped_at(&home, "store.move", &pull, "record");
    assert_eq!(op.get_text("phase"), Some("install"));
    assert_eq!(op.get("uncertain"), Some(&SdkValue::Bool(true)));
    // native holds the installed copy the record does not name
    assert!(paths::store_file(&home, "shop").exists());
    assert_eq!(record(&home).get_text("machine"), Some("box"));
    let status = call_ok(&home, "store.get", &[("store", t("shop"))]);
    assert_eq!(status.get_text("state"), Some("ready"));
    assert_eq!(status.get_text("reason"), None);
    assert_settled_invariants(
        &home,
        "shop",
        &SettledExpect {
            call: "store.move",
            phase: Some("install"),
            committed: false,
            machine: Some("box"),
            retired: None,
            format_status: None,
            branch_heads: None,
            file: Some(FileCheck::Read {
                project: "shop/api",
                branch: "main",
                path: "/a",
                expected_text: Some("the retained bytes\n"),
            }),
            mount: MountCheck::NotApplicable("Store is on fake in-process lima worker box"),
            leftovers: None,
        },
    );

    let mut long = pull.to_vec();
    long.push(("detail", SdkValue::Bool(true)));
    let back = call_ok(&home, "store.move", &long);
    assert_eq!(back.get_text("to"), Some(layerfs_home::names::HOST_MACHINE));
    let now = record(&home);
    assert_eq!(
        now.get_text("machine"),
        Some(layerfs_home::names::HOST_MACHINE)
    );
    assert_eq!(now.get("op"), None);
    assert_eq!(
        std::fs::read(paths::store_file(&home, "shop")).unwrap(),
        bytes
    );
    assert!(!paths::store_file(&root, "shop").exists());
    assert_settled_invariants(
        &home,
        "shop",
        &SettledExpect {
            call: "store.move",
            phase: None,
            committed: true,
            machine: Some(HOST_MACHINE),
            retired: Some(true),
            format_status: None,
            branch_heads: None,
            file: Some(FileCheck::Read {
                project: "shop/api",
                branch: "main",
                path: "/a",
                expected_text: Some("the retained bytes\n"),
            }),
            mount: MountCheck::NotApplicable(
                "transfer_crash compares exact store.sqlite bytes across moves",
            ),
            leftovers: Some(LeftoverScope {
                other_root: Some(&root),
                doctor: DoctorCheck::StoreOnly,
            }),
        },
    );
    std::fs::remove_dir_all(home).unwrap();
    let _ = std::fs::remove_dir_all(root);
}

/// Read the copy evidence without settling or opening the Store.
fn retired(home: &Path) -> bool {
    crate::invariants::transfer_retired(&record(home))
}

#[test]
fn retirement_matches_only_the_source_copy_and_keeps_legacy_history_readable() {
    let (home, root) = home_with_shop();
    call_ok(
        &home,
        "store.move",
        &[("store", t("shop")), ("machine", t("box"))],
    );
    let saved = record(&home);
    let last = saved.get("last_transfer").unwrap();
    let id = last.get_text("by").unwrap();
    assert_eq!(last.get("retired"), Some(&SdkValue::Bool(true)));
    let check = |patched: SdkValue, expected: SdkValue| {
        let path = paths::store_record(&home, "shop");
        write_record(&path, &patched).unwrap();
        let status = call_ok(
            &home,
            "store.get",
            &[("store", t("shop")), ("detail", SdkValue::Bool(true))],
        );
        let shown = status.get("last_transfer").unwrap();
        assert_eq!(shown.get("retired"), Some(&expected));
        assert_eq!(shown.get("by"), None);
        assert_eq!(record(&home), patched);
    };
    for (kind, on, by, expected) in [
        ("store_copy", HOST_MACHINE, id, false),
        ("store_copy", HOST_MACHINE, "earlier", true),
        ("partial", HOST_MACHINE, id, true),
        ("store_copy", "other", id, true),
    ] {
        let row = SdkValue::map([("kind", t(kind)), ("on", t(on)), ("by", t(by))]);
        let patched = home::with_field(saved.clone(), "leftovers", SdkValue::List(vec![row]));
        check(patched, SdkValue::Bool(expected));
    }
    // The compatibility bit is not authority. Missing evidence remains
    // unknown even when the cached value says cleanup finished.
    check(
        home::with_field(saved.clone(), "leftovers", t("malformed")),
        SdkValue::Null,
    );
    for row in [
        SdkValue::map([("kind", t("store_copy")), ("on", t(HOST_MACHINE))]),
        SdkValue::map([("kind", t("store_copy")), ("by", t(id))]),
        SdkValue::map([
            ("kind", t("store_copy")),
            ("by", t(id)),
            ("on", SdkValue::Int(1)),
        ]),
        SdkValue::map([("on", t(HOST_MACHINE)), ("by", t(id))]),
        SdkValue::map([("kind", t("")), ("on", t(HOST_MACHINE)), ("by", t(id))]),
    ] {
        check(
            home::with_field(saved.clone(), "leftovers", SdkValue::List(vec![row])),
            SdkValue::Null,
        );
    }
    for expected in [false, true] {
        let legacy = SdkValue::map([
            ("from", t(HOST_MACHINE)),
            ("to", t("box")),
            ("retired", SdkValue::Bool(expected)),
        ]);
        check(
            home::with_field(saved.clone(), "last_transfer", legacy),
            SdkValue::Bool(expected),
        );
    }
    std::fs::remove_dir_all(home).unwrap();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_transfer_stopped_at_retire_leaves_a_usable_store_and_the_next_one_deletes_the_old_copy() {
    let (home, root) = home_with_shop();
    let bytes = std::fs::read(paths::store_file(&home, "shop")).unwrap();
    let push = [("store", t("shop")), ("machine", t("box"))];
    let pull = [
        ("store", t("shop")),
        ("machine", t(layerfs_home::names::HOST_MACHINE)),
    ];

    // a push stopped at retire: the record names `box`, native keeps its
    // copy, and the record says it is not retired
    let op = stopped_at(&home, "store.move", &push, "retire");
    assert_eq!(op.get_text("phase"), Some("retire"));
    assert_eq!(op.get("uncertain"), Some(&SdkValue::Bool(false)));
    assert_eq!(record(&home).get_text("machine"), Some("box"));
    assert!(!retired(&home));
    assert!(paths::store_file(&home, "shop").exists());
    assert!(paths::store_file(&root, "shop").exists());
    // the Store is in use on `box` as usual: the intent holds nothing
    let status = call_ok(
        &home,
        "store.get",
        &[("store", t("shop")), ("detail", SdkValue::Bool(true))],
    );
    assert_eq!(status.get_text("state"), Some("ready"), "{status:?}");
    assert!(
        doctor_on_shop(&home).is_empty(),
        "{:?}",
        doctor_on_shop(&home)
    );
    let Some(SdkValue::List(leftovers)) = status.get("leftovers") else {
        panic!("expected store.get leftovers: {status:?}");
    };
    assert!(
        leftovers.iter().any(|entry| {
            entry.get_text("kind") == Some("store_copy")
                && entry.get_text("on") == Some(layerfs_home::names::HOST_MACHINE)
        }),
        "{status:?}"
    );
    assert_settled_invariants(
        &home,
        "shop",
        &SettledExpect {
            call: "store.move",
            phase: Some("retire"),
            committed: true,
            machine: Some("box"),
            retired: Some(false),
            format_status: None,
            branch_heads: None,
            file: Some(FileCheck::Read {
                project: "shop/api",
                branch: "main",
                path: "/a",
                expected_text: Some("the retained bytes\n"),
            }),
            mount: MountCheck::NotApplicable("Store is on fake in-process lima worker box"),
            leftovers: None,
        },
    );
    // the next move here deletes native's old copy first, then moves
    call_ok(&home, "store.move", &pull);
    let now = record(&home);
    assert_eq!(
        now.get_text("machine"),
        Some(layerfs_home::names::HOST_MACHINE)
    );
    assert_eq!(now.get("op"), None);
    assert!(retired(&home));
    assert_eq!(
        std::fs::read(paths::store_file(&home, "shop")).unwrap(),
        bytes
    );
    assert!(!paths::store_file(&root, "shop").exists());
    assert!(
        doctor_on_shop(&home).is_empty(),
        "{:?}",
        doctor_on_shop(&home)
    );
    let cleared = call_ok(
        &home,
        "store.get",
        &[("store", t("shop")), ("detail", SdkValue::Bool(true))],
    );
    assert!(
        matches!(cleared.get("leftovers"), Some(SdkValue::List(items)) if items.is_empty()),
        "{cleared:?}"
    );
    assert_settled_invariants(
        &home,
        "shop",
        &SettledExpect {
            call: "store.move",
            phase: None,
            committed: true,
            machine: Some(HOST_MACHINE),
            retired: Some(true),
            format_status: None,
            branch_heads: None,
            file: Some(FileCheck::Read {
                project: "shop/api",
                branch: "main",
                path: "/a",
                expected_text: Some("the retained bytes\n"),
            }),
            mount: MountCheck::NotApplicable(
                "transfer_crash compares exact store.sqlite bytes across moves",
            ),
            leftovers: Some(LeftoverScope {
                other_root: Some(&root),
                doctor: DoctorCheck::StoreOnly,
            }),
        },
    );

    // a move here stopped at retire: `box` keeps its copy; the next move
    // there deletes it
    call_ok(&home, "store.move", &push);
    stopped_at(&home, "store.move", &pull, "retire");
    assert_eq!(
        record(&home).get_text("machine"),
        Some(layerfs_home::names::HOST_MACHINE)
    );
    assert!(paths::store_file(&root, "shop").exists());
    let status = call_ok(
        &home,
        "store.get",
        &[("store", t("shop")), ("detail", SdkValue::Bool(true))],
    );
    assert_eq!(status.get_text("state"), Some("ready"), "{status:?}");
    assert!(
        doctor_on_shop(&home).is_empty(),
        "{:?}",
        doctor_on_shop(&home)
    );
    let Some(SdkValue::List(leftovers)) = status.get("leftovers") else {
        panic!("expected store.get leftovers: {status:?}");
    };
    assert!(
        leftovers.iter().any(|entry| {
            entry.get_text("kind") == Some("store_copy") && entry.get_text("on") == Some("box")
        }),
        "{status:?}"
    );
    assert_settled_invariants(
        &home,
        "shop",
        &SettledExpect {
            call: "store.move",
            phase: Some("retire"),
            committed: true,
            machine: Some(HOST_MACHINE),
            retired: Some(false),
            format_status: None,
            branch_heads: None,
            file: Some(FileCheck::Read {
                project: "shop/api",
                branch: "main",
                path: "/a",
                expected_text: Some("the retained bytes\n"),
            }),
            mount: MountCheck::NotApplicable(
                "transfer_crash compares exact store.sqlite bytes across moves",
            ),
            leftovers: None,
        },
    );
    call_ok(&home, "store.move", &push);
    assert_eq!(record(&home).get_text("machine"), Some("box"));
    assert!(retired(&home));
    assert_eq!(
        std::fs::read(paths::store_file(&root, "shop")).unwrap(),
        bytes
    );
    assert!(!paths::store_file(&home, "shop").exists());
    let cleared = call_ok(
        &home,
        "store.get",
        &[("store", t("shop")), ("detail", SdkValue::Bool(true))],
    );
    assert!(
        matches!(cleared.get("leftovers"), Some(SdkValue::List(items)) if items.is_empty()),
        "{cleared:?}"
    );
    assert_settled_invariants(
        &home,
        "shop",
        &SettledExpect {
            call: "store.move",
            phase: None,
            committed: true,
            machine: Some("box"),
            retired: Some(true),
            format_status: None,
            branch_heads: None,
            file: Some(FileCheck::Read {
                project: "shop/api",
                branch: "main",
                path: "/a",
                expected_text: Some("the retained bytes\n"),
            }),
            mount: MountCheck::NotApplicable("Store is on fake in-process lima worker box"),
            leftovers: Some(LeftoverScope {
                other_root: Some(&root),
                doctor: DoctorCheck::None,
            }),
        },
    );
    std::fs::remove_dir_all(home).unwrap();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn move_keeps_its_source_when_the_staging_slot_cannot_be_cleared() {
    let (home, root) = home_with_shop();
    let slot = paths::store_dir(&home, "shop").join("store.sqlite.backup");
    std::fs::create_dir(&slot).unwrap();
    let args = [("store", t("shop")), ("machine", t("box"))];
    assert_eq!(call(&home, "store.move", &args).unwrap_err().0, "Failed");
    assert!(paths::store_file(&home, "shop").is_file());
    assert!(!paths::store_file(&root, "shop").exists());
    std::fs::remove_dir(slot).unwrap();
    call_ok(&home, "store.move", &args);
    assert!(paths::store_file(&root, "shop").is_file());
    std::fs::remove_dir_all(home).unwrap();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_move_here_leaves_no_store_folder_on_the_worker_and_follows_no_symlink_out_of_it() {
    let (home, root) = home_with_shop();
    let here = paths::store_dir(&home, "shop");
    let snapshot = here.join("store.sqlite.backup");
    let fetched = here.join("backup.staging");
    std::fs::write(&snapshot, b"old local backup").unwrap();
    call_ok(
        &home,
        "store.move",
        &[("store", t("shop")), ("machine", t("box"))],
    );
    // what a worker keeps beside the file: records and a project's entry,
    // and a symlink out of the folder
    let folder = paths::store_dir(&root, "shop");
    assert!(folder.join("store.sqlite").exists());
    assert!(!snapshot.exists());
    std::fs::write(folder.join("store.sqlite.backup"), b"old worker backup").unwrap();
    std::fs::write(&fetched, b"old fetched snapshot").unwrap();
    write_record(
        &paths::project_record(&root, "shop", "api"),
        &SdkValue::map([("name", t("api"))]),
    )
    .unwrap();
    let outside = tempdir("outside");
    std::fs::write(outside.join("keep"), b"kept").unwrap();
    std::os::unix::fs::symlink(&outside, folder.join("link")).unwrap();

    call_ok(
        &home,
        "store.move",
        &[
            ("store", t("shop")),
            ("machine", t(layerfs_home::names::HOST_MACHINE)),
        ],
    );
    assert!(
        std::fs::symlink_metadata(&folder).is_err(),
        "the worker keeps nothing of the Store"
    );
    assert_eq!(std::fs::read(outside.join("keep")).unwrap(), b"kept");
    assert!(!fetched.exists());
    // the home's records stay with the Store on native
    assert!(paths::store_record(&home, "shop").exists());
    assert!(paths::project_record(&home, "shop", "api").exists());
    // a push finds the worker's root clean (the folder is gone, above) and
    // writes the project's entry from the Store it installs (#1140), as the
    // worker's own Init writes one: complete, with no `created`
    call_ok(
        &home,
        "store.move",
        &[("store", t("shop")), ("machine", t("box"))],
    );
    let entry = read_record(&paths::project_record(&root, "shop", "api"))
        .unwrap()
        .unwrap();
    assert_eq!(entry.get("created"), None, "{entry:?}");
    assert!(entry.get_text("stack").is_some(), "{entry:?}");
    std::fs::remove_dir_all(home).unwrap();
    let _ = std::fs::remove_dir_all(root);
    let _ = std::fs::remove_dir_all(outside);
}

#[test]
fn remove_prefers_the_installed_move_proof_in_either_order_on_both_machines() {
    for local in [true, false] {
        for stale_first in [true, false] {
            let (home, root) = home_with_shop();
            let host = layerfs_home::names::HOST_MACHINE;
            let push = [("store", t("shop")), ("machine", t("box"))];
            let pull = [("store", t("shop")), ("machine", t(host))];
            if !local {
                call_ok(&home, "store.move", &push);
            }
            let route = if local { &push } else { &pull };
            stopped_at(&home, "store.move", route, "retire");
            let saved = record(&home);
            let Some(SdkValue::List(entries)) = saved.get("leftovers") else {
                panic!("missing installed copy");
            };
            let current = entries[0].clone();
            assert_eq!(current.get_text("kind"), Some("store_copy"));
            let stale = home::with_field(current.clone(), "by", t("old"));
            let set = |other| {
                let mut items = vec![current.clone(), other];
                if stale_first {
                    items.reverse();
                }
                let patched = home::with_field(record(&home), "leftovers", SdkValue::List(items));
                write_record(&paths::store_record(&home, "shop"), &patched).unwrap();
            };
            set(stale.clone());
            let remove = [("store", t("shop"))];
            let (code, why) = call(&home, "store.remove", &remove).unwrap_err();
            assert_eq!(code, "Conflict");
            assert!(why.contains("layerfs store compact shop"), "{why}");
            assert!(paths::store_file(&home, "shop").exists());
            assert!(paths::store_file(&root, "shop").exists());

            set(home::with_field(stale.clone(), "by", t("")));
            let (code, why) = call(&home, "store.remove", &remove).unwrap_err();
            assert_eq!(code, "Conflict");
            assert!(why.contains("original operation ID"), "{why}");
            assert!(!why.contains("compact"), "{why}");

            set(home::with_field(stale, "kind", t("partial")));
            call_ok(&home, "store.remove", &remove);
            assert!(!paths::store_file(&home, "shop").exists());
            assert!(!paths::store_file(&root, "shop").exists());
            std::fs::remove_dir_all(home).unwrap();
            let _ = std::fs::remove_dir_all(root);
        }
    }
}

#[test]
fn opposite_move_settles_dead_op_without_deleting_leftover_and_remove_cleans_both_sides() {
    let (home, root) = home_with_shop();
    let push = [("store", t("shop")), ("machine", t("box"))];
    let pull = [
        ("store", t("shop")),
        ("machine", t(layerfs_home::names::HOST_MACHINE)),
    ];

    // 1. A move to `box` stopped between install and record leaves `box` with
    // an extra copy while the record still names `native`. An opposite move to
    // `native` (which already holds the Store) settles `op`, records the `box`
    // leftover without deleting that copy, and clears `store.move`'s `last_op` on success.
    let op = stopped_at(&home, "store.move", &push, "record");
    assert_eq!(op.get("uncertain"), Some(&SdkValue::Bool(true)));
    assert!(paths::store_file(&root, "shop").exists());

    call_ok(&home, "store.move", &pull);
    assert!(
        paths::store_file(&root, "shop").exists(),
        "an opposite move must not delete the leftover copy on box"
    );
    let settled = record(&home);
    assert_eq!(settled.get("op"), None);
    assert_eq!(settled.get("last_op"), None);
    assert!(settled.get("leftovers").is_some());

    // A move to another unreachable machine leaves `box`'s copy intact if it
    // was recorded cleanly or settles cleanly; verify remove cleans both sides.
    let _ = paths::machine_record(&home, "other");

    // 2. `store.remove` deletes both the record's machine's copy and the
    // leftover on `box`, so the name is free again.
    call_ok(&home, "store.remove", &[("store", t("shop"))]);
    assert!(!paths::store_dir(&home, "shop").exists());
    assert!(
        !paths::store_dir(&root, "shop").exists(),
        "store.remove must delete the leftover remote Store directory on box"
    );
    call_ok(&home, "store.create", &[("name", t("shop"))]);
    call_ok(&home, "store.move", &push);

    // 3. A move here stopped at retire names native and leaves the copy on `box`.
    // A remove that loses its reply keeps the original move proof on the
    // Store. Its own intent never creates a second copy identity.
    stopped_at(&home, "store.move", &pull, "retire");
    assert_eq!(
        record(&home).get_text("machine"),
        Some(layerfs_home::names::HOST_MACHINE)
    );
    assert!(!retired(&home));
    assert!(paths::store_file(&root, "shop").exists());

    let before = record(&home);
    let copies = before.get("leftovers").unwrap();
    let SdkValue::List(entries) = copies else {
        panic!("missing original move proof");
    };
    assert!(entries.iter().any(|entry| {
        entry.get_text("on") == Some("box")
            && entry.get_text("kind") == Some("store_copy")
            && entry.get_text("by").is_some_and(|id| !id.is_empty())
    }));
    // A proxy answers the worker's hello and drops the request.
    let real_addr: std::net::SocketAddr = read_record(&paths::worker_record(&home, "box"))
        .unwrap()
        .unwrap()
        .get_text("address")
        .unwrap()
        .parse()
        .unwrap();
    let drop_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let drop_addr = drop_listener.local_addr().unwrap().to_string();
    std::thread::spawn(move || {
        for client in drop_listener.incoming().flatten() {
            let mut client = client;
            let Ok(Some(hello)) =
                layerfs_api::worker::read_frame_within(&mut client, layerfs_api::worker::MAX_HELLO)
            else {
                continue;
            };
            let mut upstream = std::net::TcpStream::connect(real_addr).unwrap();
            layerfs_api::worker::write_frame(&mut upstream, &hello).unwrap();
            let ready = layerfs_api::worker::read_frame(&mut upstream)
                .unwrap()
                .unwrap();
            layerfs_api::worker::write_frame(&mut client, &ready).unwrap();
            let Some(request) = layerfs_api::worker::read_frame(&mut client).unwrap() else {
                continue;
            };
            if request.get_text("op") == Some("store.file") {
                // drop the connection during the cleanup: the answer is lost
                break;
            }
            layerfs_api::worker::write_frame(&mut upstream, &request).unwrap();
            if let Some(answer) = layerfs_api::worker::read_frame(&mut upstream).unwrap() {
                let _ = layerfs_api::worker::write_frame(&mut client, &answer);
            }
        }
    });
    write_record(
        &paths::worker_record(&home, "box"),
        &SdkValue::map([("address", t(&drop_addr)), ("secret", t("k"))]),
    )
    .unwrap();
    let (code, _) = call(&home, "store.remove", &[("store", t("shop"))]).unwrap_err();
    assert_eq!(code, "Unknown");
    let remove_op = record(&home)
        .get("op")
        .cloned()
        .expect("an unresolved remove intent");
    assert_eq!(remove_op.get_text("name"), Some("store.remove"));
    assert_eq!(remove_op.get_text("phase"), Some("remove"));
    assert_eq!(remove_op.get("uncertain"), Some(&SdkValue::Bool(true)));
    let args = remove_op.get("args").unwrap();
    assert!(args.get("leftover").is_none());
    assert!(args.get("leftovers").is_none());
    assert_eq!(record(&home).get("leftovers"), Some(copies));
    // Under R8 (`intent::leave`), an `Unknown` ending writes `owner: null` (already gone).
    // If a live `owner` map is still present, mark its `pid_start` gone as a killed process would.
    if let Some(owner) = remove_op
        .get("owner")
        .filter(|v| !matches!(v, SdkValue::Null))
    {
        let start: u64 = owner.get_text("pid_start").unwrap().parse().unwrap();
        let gone = home::with_field(owner.clone(), "pid_start", t(&(start + 1).to_string()));
        let remove_op = home::with_field(remove_op, "owner", gone);
        write_record(
            &paths::store_record(&home, "shop"),
            &home::with_field(record(&home), "op", remove_op),
        )
        .unwrap();
    }
    write_record(
        &paths::worker_record(&home, "box"),
        &SdkValue::map([("address", t(&real_addr.to_string())), ("secret", t("k"))]),
    )
    .unwrap();

    call_ok(&home, "store.remove", &[("store", t("shop"))]);
    assert!(!paths::store_dir(&home, "shop").exists());
    assert!(
        !paths::store_dir(&root, "shop").exists(),
        "the second store.remove must still delete the leftover copy on box"
    );

    std::fs::remove_dir_all(home).unwrap();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn retire_failure_reports_authority_switched_to_target_and_source_unretired() {
    let (home, root) = home_with_shop();
    let push = [("store", t("shop")), ("machine", t("box"))];
    call_ok(&home, "store.move", &push);

    // A move here that reaches `retire` has already written `machine: native` and
    // a source copy entry. Make the source's folder undeletable so
    // retiring it fails.
    let refusal = layerfs_api::call(
        Some(crate::root::root_of(&home)),
        "store.move",
        map(&[
            ("store", t("shop")),
            ("machine", t(layerfs_home::names::HOST_MACHINE)),
        ]),
        &mut |event| {
            let progress = event.get("progress").unwrap();
            if progress.get_text("phase") == Some("retire") {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(
                    paths::store_dir(&root, "shop"),
                    std::fs::Permissions::from_mode(0o000),
                );
                let _ = std::fs::set_permissions(
                    root.join("store"),
                    std::fs::Permissions::from_mode(0o500),
                );
            }
        },
    )
    .unwrap_err();

    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(root.join("store"), std::fs::Permissions::from_mode(0o700));
    let _ = std::fs::set_permissions(
        paths::store_dir(&root, "shop"),
        std::fs::Permissions::from_mode(0o700),
    );

    assert_eq!(refusal.code, "Failed");
    assert_eq!(refusal.detail.get_text("phase"), Some("retire"));
    assert_eq!(
        refusal.detail.get_text("authority"),
        Some(layerfs_home::names::HOST_MACHINE)
    );
    assert_eq!(refusal.detail.get_text("source"), Some("box"));
    assert_eq!(refusal.detail.get("retired"), Some(&SdkValue::Bool(false)));
    assert!(
        refusal.message.contains(&format!(
            "authority switched to {}",
            layerfs_home::names::HOST_MACHINE
        )),
        "{}",
        refusal.message
    );
    assert!(
        refusal
            .message
            .contains("source copy on box was not retired"),
        "{}",
        refusal.message
    );
    assert_eq!(
        record(&home).get_text("machine"),
        Some(layerfs_home::names::HOST_MACHINE)
    );
    assert!(!retired(&home));

    std::fs::remove_dir_all(home).unwrap();
    let _ = std::fs::remove_dir_all(root);
}

/// A move whose target is the machine the Store is already on answers
/// `unchanged` and touches nothing: the copy a move did not retire, the
/// intent it left and the record stay as they were, `check` the only phase.
#[test]
fn a_move_to_the_machine_already_holding_the_store_touches_nothing() {
    let (home, root) = home_with_shop();
    let push = [("store", t("shop")), ("machine", t("box"))];
    // a push stopped at retire: the record names `box`, native keeps its
    // copy, the leftover names it, the intent is certain
    stopped_at(&home, "store.move", &push, "retire");
    assert_eq!(record(&home).get_text("machine"), Some("box"));
    assert!(!retired(&home));
    assert!(paths::store_file(&home, "shop").exists());
    let path = paths::store_record(&home, "shop");

    let mut phases = Vec::new();
    let moved = layerfs_api::call(
        Some(crate::root::root_of(&home)),
        "store.move",
        map(&[
            ("store", t("shop")),
            ("machine", t("box")),
            ("detail", SdkValue::Bool(true)),
        ]),
        &mut |event| {
            let phase = event.get("progress").and_then(|p| p.get_text("phase"));
            if let Some(phase) = phase {
                phases.push(phase.to_owned());
            }
        },
    )
    .unwrap();

    // the target already holds it: the answer says `unchanged`, no byte moved,
    // dead `store.move` `op` settles into `leftovers` and `store.move`'s
    // own `last_op` is cleared on success, while native's copy stays intact.
    assert_eq!(moved.get("moved_bytes"), Some(&SdkValue::Int(0)));
    assert_eq!(moved.get_text("outcome"), Some("unchanged"));
    assert_eq!(moved.get_text("from"), Some("box"));
    assert_eq!(moved.get_text("to"), Some("box"));
    assert_eq!(phases, ["check"]);
    assert!(
        paths::store_file(&home, "shop").exists(),
        "the unchanged answer deleted native's copy"
    );
    assert!(paths::store_file(&root, "shop").exists());
    assert!(!retired(&home));
    let settled = record(&home);
    assert_eq!(settled.get("op"), None);
    assert_eq!(settled.get("last_op"), None);
    // once settled, a repeated unchanged move touches neither bytes nor the record
    let after_first = std::fs::read(&path).unwrap();
    call_ok(&home, "store.move", &push);
    assert_eq!(
        std::fs::read(&path).unwrap(),
        after_first,
        "a settled unchanged answer rewrote the record"
    );

    std::fs::remove_dir_all(home).unwrap();
    let _ = std::fs::remove_dir_all(root);
}

/// A move whose target is the machine the Store is already on refuses a
/// running intent first (`Busy`), keeping the copy a move did not retire.
#[test]
fn a_move_to_the_machine_already_holding_the_store_refuses_a_running_intent_before_cleaning_up() {
    let (home, root) = home_with_shop();
    let push = [("store", t("shop")), ("machine", t("box"))];
    let op = stopped_at(&home, "store.move", &push, "retire");
    // the same intent with the owner it had before the stop, alive again
    let owner = op.get("owner").cloned().unwrap();
    let start: u64 = owner.get_text("pid_start").unwrap().parse().unwrap();
    let alive = home::with_field(owner, "pid_start", t(&(start - 1).to_string()));
    let op = home::with_field(op, "owner", alive);
    let path = paths::store_record(&home, "shop");
    write_record(&path, &home::with_field(record(&home), "op", op)).unwrap();
    let before = std::fs::read(&path).unwrap();

    let (code, message) = call(
        &home,
        "store.move",
        &[("store", t("shop")), ("machine", t("box"))],
    )
    .unwrap_err();
    assert_eq!(code, "Busy", "{message}");
    assert!(
        paths::store_file(&home, "shop").exists(),
        "a refused move deleted native's copy"
    );
    assert!(!retired(&home));
    assert_eq!(
        std::fs::read(&path).unwrap(),
        before,
        "a refused move rewrote the record"
    );

    std::fs::remove_dir_all(home).unwrap();
    let _ = std::fs::remove_dir_all(root);
}

/// A move to the machine the Store is on still runs when the record holds an
/// intent that names that move: the call its refusal names is the explicit
/// recovery, so the copy is retired and the intent cleared, and only then is
/// the answer `unchanged`. Base and fix agree; the guard is that the fix's
/// early answer keeps this recovery.
#[test]
fn a_move_to_the_machine_already_holding_the_store_still_clears_an_intent_that_names_it() {
    let (home, root) = home_with_shop();
    let push = [("store", t("shop")), ("machine", t("box"))];
    let op = stopped_at(&home, "store.move", &push, "retire");
    // a `record` phase that wrote `machine: box` and lost its answer: the
    // move to `box` is unresolved
    let op = home::with_field(op, "uncertain", SdkValue::Bool(true));
    let path = paths::store_record(&home, "shop");
    write_record(&path, &home::with_field(record(&home), "op", op)).unwrap();
    let status = call_ok(&home, "store.get", &[("store", t("shop"))]);
    assert_eq!(status.get_text("state"), Some("ready"));
    assert_eq!(status.get_text("reason"), None);

    let moved = call_ok(
        &home,
        "store.move",
        &[
            ("store", t("shop")),
            ("machine", t("box")),
            ("detail", SdkValue::Bool(true)),
        ],
    );
    assert_eq!(moved.get("moved_bytes"), Some(&SdkValue::Int(0)));
    assert_eq!(moved.get_text("outcome"), Some("unchanged"));
    // settles `op` into `leftovers` and clears `store.move`'s `last_op` on success,
    // keeping the Store on `box` without byte I/O
    let now = record(&home);
    assert_eq!(now.get_text("machine"), Some("box"));
    assert_eq!(now.get("op"), None, "the move must settle the dead intent");
    assert_eq!(now.get("last_op"), None);
    assert!(now.get("leftovers").is_some());
    assert!(paths::store_file(&home, "shop").exists());
    assert!(paths::store_file(&root, "shop").exists());

    std::fs::remove_dir_all(home).unwrap();
    let _ = std::fs::remove_dir_all(root);
}

fn shop_file(home: &Path) -> PathBuf {
    paths::store_file(home, "shop")
}

fn shop_incoming(home: &Path) -> PathBuf {
    let mut path = shop_file(home).as_os_str().to_owned();
    path.push(".incoming");
    PathBuf::from(path)
}

/// A move that cannot reach the target still settles a dead `op` into
/// `last_op` and records the leftover (D1 / #225 step 3): the Store stays
/// `ready`, reads succeed, the opposite move returns cleanly, and the leftover
/// copy is preserved until cleanup.
#[test]
fn a_same_target_move_that_cannot_reach_settles_to_last_op_and_keeps_the_leftover() {
    let (home, guest) = home_with_shop();
    let push = [("store", t("shop")), ("machine", t("box"))];
    let back = [
        ("store", t("shop")),
        ("machine", t(layerfs_home::names::HOST_MACHINE)),
    ];
    let op = stopped_at(&home, "store.move", &push, "record");
    assert_eq!(op.get_text("phase"), Some("install"));
    assert!(shop_file(&home).exists() && shop_file(&guest).exists());
    // `box` stops answering: the move settles `op` -> `last_op` + `leftovers`,
    // then fails `Unavailable` dialing `box`.
    let worker = paths::worker_record(&home, "box");
    let saved = read_record(&worker).unwrap().unwrap();
    std::fs::remove_file(&worker).unwrap();
    let failed = call(&home, "store.move", &push);
    let before_opposite = record(&home);
    let status = call_ok(&home, "store.get", &[("store", t("shop"))]);
    let listed = call(&home, "project.list", &[("store", t("shop"))]);
    let read_res = read(&home);
    // `box` answers again; the opposite move returns cleanly (clearing `store.move`'s `last_op`)
    // without deleting `guest`'s copy
    write_record(&worker, &saved).unwrap();
    let opposite = call(&home, "store.move", &back);
    let settled = record(&home);
    let kept = shop_file(&guest).exists();
    std::fs::remove_dir_all(&home).unwrap();
    std::fs::remove_dir_all(&guest).unwrap();
    assert_eq!(failed.unwrap_err().0, "Unavailable");
    assert_eq!(
        (status.get_text("state"), status.get_text("reason")),
        (Some("ready"), None)
    );
    assert_eq!(before_opposite.get("op"), None);
    assert_eq!(
        before_opposite
            .get("last_op")
            .and_then(|v| v.get_text("outcome")),
        Some("stopped")
    );
    assert_eq!(settled.get("op"), None);
    assert_eq!(settled.get("last_op"), None);
    assert!(settled.get("leftovers").is_some());
    assert!(listed.is_ok(), "{listed:?}");
    assert_eq!(
        read_res.unwrap().get_text("text"),
        Some("the retained bytes\n")
    );
    assert!(opposite.is_ok(), "{opposite:?}");
    assert!(kept);
}

#[test]
fn a_successful_move_clears_move_last_op_and_preserves_other_calls_last_op() {
    let (home, root) = home_with_shop();
    let other_last_op = SdkValue::map([
        ("name", t("backup.create")),
        ("phase", t("upload")),
        ("at", SdkValue::Int(12345)),
        ("outcome", t("stopped")),
    ]);
    let path = paths::store_record(&home, "shop");
    write_record(
        &path,
        &home::with_field(record(&home), "last_op", other_last_op.clone()),
    )
    .unwrap();

    call_ok(
        &home,
        "store.move",
        &[("store", t("shop")), ("machine", t("box"))],
    );
    assert_eq!(
        record(&home).get("last_op"),
        Some(&other_last_op),
        "move must keep another call's last_op"
    );

    let push = [
        ("store", t("shop")),
        ("machine", t(layerfs_home::names::HOST_MACHINE)),
    ];
    let op = stopped_at(&home, "store.move", &push, "install");
    assert_eq!(op.get_text("phase"), Some("send"));
    assert_eq!(
        read(&home).unwrap().get_text("text"),
        Some("the retained bytes\n")
    );
    assert_eq!(record(&home).get("op"), Some(&op));
    assert_eq!(record(&home).get("last_op"), Some(&other_last_op));
    layerfs_store::admin::record::settle::settle_dead(&home, "shop").unwrap();
    assert_eq!(
        record(&home)
            .get("last_op")
            .and_then(|v| v.get_text("name")),
        Some("store.move")
    );
    call_ok(&home, "store.move", &push);
    assert_eq!(
        record(&home).get("last_op"),
        None,
        "successful move must clear store.move's last_op"
    );

    std::fs::remove_dir_all(home).unwrap();
    let _ = std::fs::remove_dir_all(root);
}

/// B4 (S2): a stop raised once the worker's `Remove` of a pull's source has
/// been sent, with an event arriving before its answer. The delete runs to
/// its end on `box`, so neither that event nor the bookkeeping after it may
/// answer `Stopped`: the move answers it moved, and the record says the
/// source's copy was retired, with no leftover naming it.
#[test]
fn a_stop_after_the_workers_retire_delete_is_sent_reports_the_copy_retired() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    let (home, root) = home_with_shop();
    call_ok(
        &home,
        "store.move",
        &[("store", t("shop")), ("machine", t("box"))],
    );
    assert!(paths::store_file(&root, "shop").exists());

    // a proxy in front of `box` passes every call on; for the retire's
    // `remove` step it raises the stop once the request is sent, and puts
    // one event of that step before its answer
    let real_addr: std::net::SocketAddr = read_record(&paths::worker_record(&home, "box"))
        .unwrap()
        .unwrap()
        .get_text("address")
        .unwrap()
        .parse()
        .unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let raise = Arc::clone(&stop);
    let proxy = TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy_addr = proxy.local_addr().unwrap().to_string();
    std::thread::spawn(move || {
        use layerfs_api::worker::{read_frame, read_frame_within, write_frame, MAX_HELLO};
        for client in proxy.incoming().flatten() {
            let mut client = client;
            let Ok(Some(hello)) = read_frame_within(&mut client, MAX_HELLO) else {
                continue;
            };
            let mut upstream = std::net::TcpStream::connect(real_addr).unwrap();
            write_frame(&mut upstream, &hello).unwrap();
            let ready = read_frame(&mut upstream).unwrap().unwrap();
            write_frame(&mut client, &ready).unwrap();
            let Some(request) = read_frame(&mut client).unwrap() else {
                continue;
            };
            let remove = request.get_text("op") == Some("store.file")
                && request.get("args").and_then(|a| a.get_text("op")) == Some("remove-copy");
            write_frame(&mut upstream, &request).unwrap();
            if remove {
                raise.store(true, Ordering::SeqCst);
            }
            while let Ok(Some(frame)) = read_frame(&mut upstream) {
                let answer = frame.get("event").is_none();
                if answer && remove {
                    let progress = SdkValue::map([("phase", t("remove"))]);
                    let event = SdkValue::map([("progress", progress)]);
                    let _ = write_frame(&mut client, &SdkValue::map([("event", event)]));
                }
                let _ = write_frame(&mut client, &frame);
                if answer {
                    break;
                }
            }
        }
    });
    write_record(
        &paths::worker_record(&home, "box"),
        &SdkValue::map([("address", t(&proxy_addr)), ("secret", t("k"))]),
    )
    .unwrap();

    let mut sink = |_| {};
    let mut events = layerfs_home::reply::events::Events::with_stop(
        &mut sink,
        layerfs_home::reply::events::Stop::from_flag(Arc::clone(&stop)),
    );
    let answer = layerfs_store::admin::with_users::move_to(
        &home,
        &mut events,
        "shop",
        HOST_MACHINE,
        &layerfs_sandbox::users::STORE,
    );
    assert!(
        stop.load(Ordering::SeqCst),
        "the retire's remove was not seen"
    );
    // the copy on `box` is gone, so nothing may say it was kept
    assert!(!paths::store_dir(&root, "shop").exists());
    let answer =
        answer.unwrap_or_else(|refusal| panic!("a deleted copy reported kept: {refusal:?}"));
    assert_eq!(answer.get_text("outcome"), Some("moved"), "{answer:?}");
    let now = record(&home);
    assert_eq!(now.get_text("machine"), Some(HOST_MACHINE));
    assert!(retired(&home));
    assert!(now.get("op").is_none(), "{now:?}");
    let left = match now.get("leftovers") {
        Some(SdkValue::List(items)) => items.len(),
        Some(_) => 1,
        None => 0,
    };
    assert_eq!(left, 0, "no leftover names a copy that is gone: {now:?}");

    write_record(
        &paths::worker_record(&home, "box"),
        &SdkValue::map([("address", t(&real_addr.to_string())), ("secret", t("k"))]),
    )
    .unwrap();
    std::fs::remove_dir_all(home).unwrap();
    let _ = std::fs::remove_dir_all(root);
}

/// A pull that failed at install because the path already held an unrelated
/// Store file keeps that file (#225 step 2): the next pull deletes only
/// `store.sqlite.incoming` and refuses `Exists` again.
#[test]
fn a_pull_that_meets_an_unrelated_store_file_refuses_again_and_keeps_it() {
    let (home, guest) = home_with_shop();
    let pull = [
        ("store", t("shop")),
        ("machine", t(layerfs_home::names::HOST_MACHINE)),
    ];
    call_ok(
        &home,
        "store.move",
        &[("store", t("shop")), ("machine", t("box"))],
    );
    call_ok(&home, "store.create", &[("name", t("spare"))]);
    let unrelated = paths::store_file(&home, "spare");
    let target = shop_file(&home);
    let first = layerfs_api::call(
        Some(crate::root::root_of(&home)),
        "store.move",
        map(&pull),
        &mut |event| {
            if event.get("progress").and_then(|p| p.get_text("phase")) == Some("install") {
                assert!(!target.exists());
                std::fs::copy(&unrelated, &target).unwrap();
            }
        },
    )
    .unwrap_err();
    assert_eq!(first.code, "Exists");
    assert!(shop_incoming(&home).exists());
    let kept = std::fs::read(&target).unwrap();
    let again = call(&home, "store.move", &pull);
    let unrelated_kept = std::fs::read(&target).ok().as_deref() == Some(kept.as_slice());
    let incoming_left = shop_incoming(&home).exists();
    let source_kept = shop_file(&guest).exists();
    eprintln!(
        "first={}; again={again:?}; unrelated_kept={unrelated_kept}; incoming_left={incoming_left}; source_kept={source_kept}",
        first.code
    );
    std::fs::remove_dir_all(&home).unwrap();
    std::fs::remove_dir_all(&guest).unwrap();
    assert_eq!(again.unwrap_err().0, "Exists");
    assert!(unrelated_kept);
    assert!(!incoming_left);
    assert!(source_kept);
}

#[test]
fn old_build_uncertain_move_record_settles_without_manual_call() {
    let (home, root) = home_with_shop();
    let bytes = std::fs::read(paths::store_file(&home, "shop")).unwrap();
    let remote_dir = paths::store_dir(&root, "shop");
    layerfs_home::disk::private_dir(&remote_dir).unwrap();
    std::fs::write(paths::store_file(&root, "shop"), &bytes).unwrap();

    // Old-build Store record (pre-#225: no `last_op`, no `leftovers`, `incoming_on` + uncertain `op` at `install`).
    let cur = record(&home);
    let legacy = SdkValue::map([
        ("v", SdkValue::Int(1)),
        ("name", t("shop")),
        ("kind", t("sqlite")),
        ("machine", t(HOST_MACHINE)),
        ("binding", cur.get("binding").unwrap().clone()),
        ("cursor", cur.get("cursor").unwrap().clone()),
        ("profile", t("normal")),
        ("incoming_on", t("box")),
        (
            "op",
            SdkValue::map([
                ("id", t("op-legacy00000001")),
                ("name", t("store.move")),
                ("phase", t("install")),
                (
                    "args",
                    SdkValue::map([("from", t(HOST_MACHINE)), ("to", t("box"))]),
                ),
                ("owner", SdkValue::map([("pid", SdkValue::Int(99_999_999))])),
                ("started", SdkValue::Int(1)),
                ("updated", SdkValue::Int(1)),
                ("uncertain", SdkValue::Bool(true)),
            ]),
        ),
    ]);
    write_record(&paths::store_record(&home, "shop"), &legacy).unwrap();

    // No manual clearing call: store.get reads ready and ordinary project.list/file.read settles it.
    let status = call_ok(&home, "store.get", &[("store", t("shop"))]);
    assert_eq!(status.get_text("state"), Some("ready"), "{status:?}");
    assert_settled_invariants(
        &home,
        "shop",
        &SettledExpect {
            call: "store.move",
            phase: Some("install"),
            committed: false,
            machine: Some(HOST_MACHINE),
            retired: None,
            format_status: None,
            branch_heads: None,
            file: Some(FileCheck::Read {
                project: "shop/api",
                branch: "main",
                path: "/a",
                expected_text: Some("the retained bytes\n"),
            }),
            mount: MountCheck::NotApplicable("legacy record test compares store.sqlite bytes"),
            leftovers: None,
        },
    );

    // A legacy intent identifies the machine but carries no copy proof.
    // Keep the bytes and the diagnostic until the owner resolves it.
    call_ok(&home, "store.compact", &[("store", t("shop"))]);
    assert_eq!(
        std::fs::read(paths::store_file(&root, "shop")).unwrap(),
        bytes
    );
    assert!(
        matches!(record(&home).get("leftovers"), Some(SdkValue::List(items)) if items.iter().any(|v| v.get_text("on") == Some("box")))
    );
    assert_settled_invariants(
        &home,
        "shop",
        &SettledExpect {
            call: "store.move",
            phase: Some("install"),
            committed: false,
            machine: Some(HOST_MACHINE),
            retired: None,
            format_status: None,
            branch_heads: None,
            file: Some(FileCheck::Read {
                project: "shop/api",
                branch: "main",
                path: "/a",
                expected_text: Some("the retained bytes\n"),
            }),
            mount: MountCheck::NotApplicable("legacy record test compares store.sqlite bytes"),
            leftovers: None,
        },
    );

    std::fs::remove_dir_all(home).unwrap();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn restarting_cleanup_preserves_a_same_binding_replacement_on_either_machine() {
    for pull in [false, true] {
        let (home, guest) = home_with_shop();
        let push = [("store", t("shop")), ("machine", t("box"))];
        let back = [("store", t("shop")), ("machine", t(HOST_MACHINE))];
        if pull {
            call_ok(&home, "store.move", &push);
        }
        stopped_at(
            &home,
            "store.move",
            if pull { &back } else { &push },
            "retire",
        );
        let old = shop_file(if pull { &guest } else { &home });
        let live = shop_file(if pull { &home } else { &guest });
        let replacement = old.with_extension("new");
        std::fs::copy(&old, &replacement).unwrap();
        std::fs::rename(&replacement, &old).unwrap();
        let expected = std::fs::read(&old).unwrap();
        let name = layerfs_home::names::StoreName::parse("shop").unwrap();
        let result =
            layerfs_store::backend::sqlite::remove::remove(&home, &name, layerfs_store::LEASES);
        assert_eq!(result.unwrap_err().code, "Conflict");
        assert_eq!(std::fs::read(old).unwrap(), expected);
        assert!(live.exists());
        assert!(!retired(&home));
        std::fs::remove_dir_all(home).unwrap();
        std::fs::remove_dir_all(guest).unwrap();
    }
}

#[test]
fn delayed_delete_cannot_follow_a_store_back_to_the_same_machine() {
    use layerfs_store::backend::sqlite::step_request::{StepFrame, StoreStep};
    use layerfs_store::backend::sqlite::step_run;
    let (home, guest) = home_with_shop();
    let push = [("store", t("shop")), ("machine", t("box"))];
    let pull = [("store", t("shop")), ("machine", t(HOST_MACHINE))];
    call_ok(&home, "store.move", &push);
    let prepare = StepFrame {
        store: "shop".to_owned(),
        store_record: Some(record(&home)),
        step: StoreStep::PrepareRemove,
    }
    .placement("old");
    step_run::run(&guest, &prepare).unwrap();
    let late = StepFrame::on("shop", StoreStep::Remove).placement("old");
    call_ok(&home, "store.move", &pull);
    call_ok(&home, "store.move", &push);
    let file = shop_file(&guest);
    let bytes = std::fs::read(&file).unwrap();
    assert_eq!(step_run::run(&guest, &late).unwrap_err().code, "Conflict");
    step_run::run(&guest, &prepare).unwrap();
    let new = file.with_extension("new");
    std::fs::copy(&file, &new).unwrap();
    std::fs::rename(&new, &file).unwrap();
    assert_eq!(step_run::run(&guest, &late).unwrap_err().code, "Conflict");
    step_run::run(&guest, &prepare).unwrap();
    std::fs::remove_file(paths::store_steps_lock(&guest, "shop")).unwrap();
    assert_eq!(step_run::run(&guest, &late).unwrap_err().code, "Conflict");
    assert_eq!(std::fs::read(file).unwrap(), bytes);
    std::fs::remove_dir_all(home).unwrap();
    std::fs::remove_dir_all(guest).unwrap();
}

#[test]
fn install_rejects_append_and_replacement_after_verification() {
    use layerfs_store::backend::sqlite::step_request::{StepFrame, StoreStep};
    use layerfs_store::backend::sqlite::step_run;
    use std::io::Write;
    for replace in [true, false] {
        let (home, guest) = home_with_shop();
        let push = [("store", t("shop")), ("machine", t("box"))];
        let op = stopped_at(&home, "store.move", &push, "install");
        let id = op.get_text("id").unwrap();
        let path = shop_incoming(&guest);
        let offset = path.metadata().unwrap().len();
        let write = StoreStep::Write {
            offset,
            bytes: vec![0],
        };
        let delayed = StepFrame::on("shop", write).placement(id);
        assert_eq!(
            step_run::run(&guest, &delayed).unwrap_err().code,
            "Conflict"
        );
        assert_eq!(path.metadata().unwrap().len(), offset);
        if replace {
            let new = path.with_extension("new");
            std::fs::copy(&path, &new).unwrap();
            std::fs::rename(new, &path).unwrap();
        } else {
            std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap()
                .write_all(b"x")
                .unwrap();
        }
        let install = StepFrame::on("shop", StoreStep::Install).placement(id);
        assert_eq!(
            step_run::run(&guest, &install).unwrap_err().code,
            "Conflict"
        );
        assert!(shop_file(&home).is_file());
        assert!(!shop_file(&guest).exists());
        assert!(path.is_file());
        std::fs::remove_dir_all(home).unwrap();
        std::fs::remove_dir_all(guest).unwrap();
    }
}

#[test]
fn a_wal_change_revokes_retirement_even_if_the_database_is_unchanged() {
    use layerfs_store::backend::sqlite::step_request::{StepFrame, StoreStep};
    use layerfs_store::backend::sqlite::step_run;
    let (home, guest) = home_with_shop();
    let push = [("store", t("shop")), ("machine", t("box"))];
    let op = stopped_at(&home, "store.move", &push, "retire");
    let wal = shop_file(&home).with_file_name("store.sqlite-wal");
    std::fs::write(&wal, b"later WAL").unwrap();
    let retire = StepFrame::on("shop", StoreStep::Retire).placement(op.get_text("id").unwrap());
    assert_eq!(step_run::run(&home, &retire).unwrap_err().code, "Conflict");
    assert_eq!(std::fs::read(&wal).unwrap(), b"later WAL");
    assert!(shop_file(&home).is_file());
    assert!(shop_file(&guest).is_file());
    std::fs::remove_dir_all(home).unwrap();
    std::fs::remove_dir_all(guest).unwrap();
}
