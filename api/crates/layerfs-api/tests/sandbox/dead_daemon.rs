//! End-to-end dead-daemon cleanup through `layerfs_api::call` (MACOPT-06):
//! both a named Sandbox (`box1`) and host mode (`host`) recover along the
//! `crash -> follow doctor / mount hint to unmount -> remount same name` path,
//! and non-force `sandbox.remove` leaves no dead `mount_holder` in the Store.
#![cfg(any(target_os = "linux", target_os = "macos"))]
use layerfs_api::home::{self, paths, write_record};
use layerfs_history::{GcIntent, GcIntentKind, GcScopeKind};
use layerfs_os::process::LocalProcess;
use layerfs_protocol::duplex;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use layerfs_sandbox::record::{discovery, DaemonRecord, Local, WorkspaceRecord};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT: AtomicU64 = AtomicU64::new(0);

fn tempdir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().canonicalize().unwrap().join(format!(
        "lfs-api-dead-{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

fn t(s: &str) -> SdkValue {
    SdkValue::text(s)
}

fn api_call(
    home: &Path,
    name: &str,
    args: &[(&str, SdkValue)],
    detail: bool,
) -> Result<SdkValue, SdkRefusal> {
    let mut fields: Vec<(String, SdkValue)> = args
        .iter()
        .map(|(n, v)| ((*n).to_owned(), v.clone()))
        .collect();
    if detail {
        fields.push(("detail".to_owned(), SdkValue::Bool(true)));
    }
    let root = crate::root::root_of(home);
    layerfs_api::call(Some(root), name, SdkValue::Map(fields), &mut |_| {})
}

fn ended_process() -> LocalProcess {
    let mut child = std::process::Command::new("/bin/sleep")
        .arg("30")
        .spawn()
        .unwrap();
    let seen = LocalProcess::observe(child.id()).unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    seen
}

/// Sets up a real home with SQLite Store `demo`, project `demo/p`, Branch `b1`,
/// a dummy daemon binary path, a Sandbox (`sandbox_name`) with a confirmed-dead
/// daemon for `demo`, recorded Workspace `<sandbox_name>:b1`, and a real Store
/// mount holder for that Workspace.
fn fixture(tag: &str, sandbox_name: &str, ws_byte: u8) -> (PathBuf, PathBuf) {
    let home = tempdir(tag);
    home::open(&home).unwrap();
    api_call(&home, "store.create", &[("name", t("demo"))], false).unwrap();
    let source = home.join("source");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(source.join("hello.txt"), b"hello\n").unwrap();
    api_call(
        &home,
        "project.init",
        &[
            ("project", t("demo/p")),
            ("folder", t(&source.display().to_string())),
        ],
        false,
    )
    .unwrap();
    api_call(
        &home,
        "branch.fork",
        &[
            ("project", t("demo/p")),
            ("name", t("b1")),
            ("from", t("main")),
        ],
        false,
    )
    .unwrap();

    let dead = ended_process();
    let host = layerfs_sandbox::lifecycle::force_remove::local_host(&home, sandbox_name).unwrap();
    let given =
        layerfs_sandbox::lifecycle::serve::sandbox_name(host.deploy(), sandbox_name).unwrap();
    let env = paths::run_root(&home).join(&given);
    std::fs::create_dir_all(env.join("daemon").join("demo")).unwrap();
    let make_local = |dir: &Path, proc: Option<LocalProcess>| {
        DaemonRecord::local(Local {
            platform: "mac".to_owned(),
            name: given.clone(),
            container: "ab".repeat(32),
            runtime: "process",
            uid: layerfs_home::lock::flock::euid(),
            gid: layerfs_home::lock::flock::egid(),
            directory: dir.display().to_string(),
            port: proc.map(|_| 9),
            process: proc.map(|p| (p.pid, p.start, format!("{:032x}", p.boot.unwrap()))),
            image: "local".to_owned(),
            labels: Vec::new(),
            network: None,
        })
    };
    write_record(
        &paths::sandbox_record(&home, sandbox_name),
        &SdkValue::map([
            ("layout", SdkValue::Int(4)),
            ("name", t(sandbox_name)),
            ("machine", t(layerfs_home::names::HOST_MACHINE)),
            ("id", t(sandbox_name)),
            ("environment", make_local(&env, None).to_record()),
            (
                "daemons",
                SdkValue::List(vec![SdkValue::map([
                    ("store", t("demo")),
                    ("state", t("started")),
                ])]),
            ),
        ]),
    )
    .unwrap();

    let folder = paths::sandbox_dir(&home, sandbox_name);
    let daemon_dir = discovery::daemon_dir(&folder, "demo");
    home::private_dir(daemon_dir.parent().unwrap()).unwrap();
    home::private_dir(&daemon_dir).unwrap();
    write_record(
        &daemon_dir.join("record.json"),
        &make_local(&env.join("daemon").join("demo"), Some(dead))
            .of_store("demo", 4)
            .to_record(),
    )
    .unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    drop(listener);
    write_record(
        &daemon_dir.join("control.json"),
        &SdkValue::map([
            ("endpoint", t(&address)),
            ("secret", SdkValue::Bytes(vec![51; 32])),
            (
                "peer",
                SdkValue::Bytes(duplex::public_key(&[52; 32]).unwrap().to_vec()),
            ),
            ("instance", SdkValue::Bytes(vec![9; 32])),
        ]),
    )
    .unwrap();

    let ws_point = folder.join("workspaces").join("b1");
    std::fs::create_dir_all(&ws_point).unwrap();
    let ws_dir = folder.join("workspace");
    std::fs::create_dir_all(&ws_dir).unwrap();
    let ws_id = format!("{ws_byte:02x}").repeat(32);
    WorkspaceRecord::mounted(
        ws_id.clone(),
        Some("b1"),
        ("p", "demo"),
        ("b1", ws_point.to_str().unwrap()),
        1,
    )
    .write(&ws_dir.join(format!("{ws_id}.json")))
    .unwrap();

    // Register a real mount holder in SQLite Store `demo`.
    let store_rec = layerfs_store::admin::record::store::StoreRecord::read(&home, "demo")
        .unwrap()
        .unwrap();
    let open =
        layerfs_store::admin::open::args::OpenArgs::of_record(&home, "demo", &store_rec).unwrap();
    let branch = layerfs_store::data::branch::branch_named(&open, "p", "b1").unwrap();
    layerfs_store::admin::open::service::with_service(&open, |service| {
        let project_id = layerfs_store_service::lookup::project(&service.store, "p")?.id;
        let intent = GcIntent::shared(
            [ws_byte; 16],
            GcIntentKind::Mount,
            GcScopeKind::Branch,
            branch.as_slice().to_vec(),
        )
        .in_project(project_id.as_slice().to_vec())
        .named(Some("p"), Some("b1"))
        .placed(
            Some([ws_byte; 32]),
            Some(sandbox_name),
            Some(layerfs_home::names::HOST_MACHINE),
        );
        service
            .store
            .history()
            .gc_register(&intent)
            .map_err(|e| layerfs_home::reply::outcome::refused("Failed", format!("{e:?}")))?;
        Ok(())
    })
    .unwrap();
    layerfs_store::admin::open::close::close_idle(std::time::Duration::ZERO);
    (home, ws_point)
}

#[cfg(feature = "machine")]
fn find_daemon(report: &SdkValue) -> &SdkValue {
    let SdkValue::List(daemons) = report
        .get("daemons")
        .unwrap_or_else(|| panic!("daemons list missing: {report:?}"))
    else {
        panic!("daemons is not a list: {report:?}");
    };
    &daemons[0]
}

fn holder_count(home: &Path) -> usize {
    let store_rec = layerfs_store::admin::record::store::StoreRecord::read(home, "demo")
        .unwrap()
        .unwrap();
    let open =
        layerfs_store::admin::open::args::OpenArgs::of_record(home, "demo", &store_rec).unwrap();
    let branch = layerfs_store::data::branch::branch_named(&open, "p", "b1").unwrap();
    let count = layerfs_store::admin::open::service::with_service(&open, |service| {
        let intents = service
            .store
            .history()
            .gc_intents(GcScopeKind::Branch, branch.as_slice())
            .map_err(|e| layerfs_home::reply::outcome::refused("Failed", format!("{e:?}")))?;
        Ok(intents
            .into_iter()
            .filter(|i| i.kind == GcIntentKind::Mount)
            .count())
    })
    .unwrap();
    layerfs_store::admin::open::close::close_idle(std::time::Duration::ZERO);
    count
}

#[cfg(target_os = "macos")]
#[test]
fn named_sandbox_dead_daemon_doctor_unmount_and_remount_flow() {
    let _daemon = crate::stand_in_daemon();
    let (home, ws_point) = fixture("named", "box1", 0x61);
    let handle = "box1:b1";

    // 1. `sandbox doctor --full` gives the exact fix and proven remedy (under `--features machine`).
    #[cfg(feature = "machine")]
    let (step_call, step_args) = {
        let expected_fix = format!("layerfs workspace unmount {handle} --discard --force");
        let short_doc = api_call(
            &home,
            "sandbox.doctor",
            &[("sandbox", t("box1")), ("full", SdkValue::Bool(true))],
            false,
        )
        .unwrap();
        let d_short = find_daemon(&short_doc);
        assert_eq!(d_short.get_text("check"), Some("daemon.answer"));
        assert_eq!(d_short.get_text("fix"), Some(expected_fix.as_str()));

        let long_doc = api_call(
            &home,
            "sandbox.doctor",
            &[("sandbox", t("box1")), ("full", SdkValue::Bool(true))],
            true,
        )
        .unwrap();
        let d_long = find_daemon(&long_doc);
        let remedy = d_long.get("remedy").expect("remedy in detail");
        assert_eq!(
            remedy.get_text("id"),
            Some("daemon.answer.reclaim_workspaces")
        );
        let SdkValue::List(steps) = remedy.get("steps").unwrap() else {
            panic!("steps: {remedy:?}");
        };
        assert_eq!(steps.len(), 1);
        (
            steps[0].get_text("call").unwrap().to_owned(),
            steps[0].get("args").unwrap().clone(),
        )
    };
    #[cfg(not(feature = "machine"))]
    let (step_call, step_args) = (
        "workspace.unmount".to_owned(),
        SdkValue::map([
            ("workspace", t(handle)),
            ("discard", SdkValue::Bool(true)),
            ("force", SdkValue::Bool(true)),
        ]),
    );

    // 2. Execute the doctor's step verbatim through `layerfs_api::call`.
    let unmounted = layerfs_api::call(
        Some(crate::root::root_of(&home)),
        &step_call,
        step_args,
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(unmounted.get("ok"), Some(&SdkValue::Bool(true)));
    assert!(!ws_point.exists());
    assert_eq!(holder_count(&home), 0);

    // 3. Both `sandbox doctor --full` and `store doctor` are now ok (under `--features machine`).
    #[cfg(feature = "machine")]
    {
        let sb_after = api_call(
            &home,
            "sandbox.doctor",
            &[("sandbox", t("box1")), ("full", SdkValue::Bool(true))],
            false,
        )
        .unwrap();
        assert_eq!(
            sb_after.get("ok"),
            Some(&SdkValue::Bool(true)),
            "{sb_after:?}"
        );

        let store_after = api_call(&home, "store.doctor", &[("store", t("demo"))], false).unwrap();
        assert_eq!(
            store_after.get("ok"),
            Some(&SdkValue::Bool(true)),
            "{store_after:?}"
        );
    }

    // 4. Remount with the same name `b1` gets past `Exists` (fails only on stub daemon exec).
    let remount_err = api_call(
        &home,
        "workspace.mount",
        &[
            ("project", t("demo/p")),
            ("branch", t("b1")),
            ("name", t("b1")),
            ("sandbox", t("box1")),
        ],
        false,
    )
    .unwrap_err();
    assert_ne!(remount_err.code, "Exists", "{remount_err:?}");

    layerfs_store::admin::open::close::close_idle(std::time::Duration::ZERO);
    std::fs::remove_dir_all(&home).unwrap();
}

#[test]
fn host_mode_dead_daemon_doctor_ended_and_mount_reclaims_holder() {
    let _daemon = crate::stand_in_daemon();
    let (home, ws_point) = fixture("host", "host", 0x62);

    let rm = api_call(&home, "sandbox.remove", &[("sandbox", t("host"))], false).unwrap_err();
    assert_eq!(rm.code, "InvalidInput", "{rm:?}");

    // Under one-root §3.4a a host daemon that does not answer is `daemon.ended` (notice).
    #[cfg(feature = "machine")]
    {
        let doc = api_call(
            &home,
            "sandbox.doctor",
            &[("sandbox", t("host")), ("full", SdkValue::Bool(true))],
            true,
        )
        .unwrap();
        let d = find_daemon(&doc);
        assert_eq!(d.get_text("check"), Some("daemon.ended"), "{doc:?}");
    }

    // Mounting the same name directly reclaims the gone host daemon, clears its mount point,
    // ends its Store mount holder, and gets past `Exists` (failing only on the stub daemon).
    let remount_err = api_call(
        &home,
        "workspace.mount",
        &[
            ("project", t("demo/p")),
            ("branch", t("b1")),
            ("name", t("b1")),
            ("host", SdkValue::Bool(true)),
        ],
        false,
    )
    .unwrap_err();
    assert_ne!(remount_err.code, "Exists", "{remount_err:?}");
    assert!(!ws_point.exists());
    assert_eq!(holder_count(&home), 0);

    #[cfg(feature = "machine")]
    {
        let store_after = api_call(&home, "store.doctor", &[("store", t("demo"))], false).unwrap();
        assert_eq!(
            store_after.get("ok"),
            Some(&SdkValue::Bool(true)),
            "{store_after:?}"
        );
    }

    layerfs_store::admin::open::close::close_idle(std::time::Duration::ZERO);
    std::fs::remove_dir_all(&home).unwrap();
}

#[test]
fn sandbox_remove_without_force_leaves_no_dead_mount_holder() {
    let _daemon = crate::stand_in_daemon();
    let (home, ws_point) = fixture("remove", "box3", 0x63);

    // `sandbox remove box3` (without --force) succeeds and clears the dead mount holder.
    let removed = api_call(&home, "sandbox.remove", &[("sandbox", t("box3"))], true).unwrap();
    assert_eq!(removed.get_text("outcome"), Some("removed"), "{removed:?}");
    assert_eq!(
        removed.get("unmounted"),
        Some(&SdkValue::List(vec![t("box3:b1")])),
        "{removed:?}"
    );
    assert_eq!(
        removed.get("left"),
        Some(&SdkValue::List(Vec::new())),
        "{removed:?}"
    );
    assert!(!ws_point.exists());
    assert_eq!(holder_count(&home), 0);

    // `store doctor demo` has no dead mount_holder left behind.
    #[cfg(feature = "machine")]
    {
        let store_after = api_call(&home, "store.doctor", &[("store", t("demo"))], false).unwrap();
        assert_eq!(
            store_after.get("ok"),
            Some(&SdkValue::Bool(true)),
            "{store_after:?}"
        );
    }

    layerfs_store::admin::open::close::close_idle(std::time::Duration::ZERO);
    std::fs::remove_dir_all(&home).unwrap();
}

/// Sets up a real SQLite Store `demo`, project `p`, Branch `b1`, a Workspace
/// record `<sandbox>:b1` with a real Store mount holder, and either no daemon
/// `record.json` (`malformed = false`) or an unreadable `record.json`
/// (`malformed = true`).
fn missing_or_unreadable_fixture(tag: &str, malformed: bool) -> (PathBuf, PathBuf) {
    let home = tempdir(tag);
    home::open(&home).unwrap();
    api_call(&home, "store.create", &[("name", t("demo"))], false).unwrap();
    let source = home.join("source");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(source.join("hello.txt"), b"hello\n").unwrap();
    api_call(
        &home,
        "project.init",
        &[
            ("project", t("demo/p")),
            ("folder", t(&source.display().to_string())),
        ],
        false,
    )
    .unwrap();
    api_call(
        &home,
        "branch.fork",
        &[
            ("project", t("demo/p")),
            ("name", t("b1")),
            ("from", t("main")),
        ],
        false,
    )
    .unwrap();

    let sandbox_name = "reviewbox";
    let host = layerfs_sandbox::lifecycle::force_remove::local_host(&home, sandbox_name).unwrap();
    let given =
        layerfs_sandbox::lifecycle::serve::sandbox_name(host.deploy(), sandbox_name).unwrap();
    let env = paths::run_root(&home).join(&given);
    std::fs::create_dir_all(env.join("daemon").join("demo")).unwrap();
    let env_record = DaemonRecord::local(Local {
        platform: "mac".to_owned(),
        name: given.clone(),
        container: "ab".repeat(32),
        runtime: "process",
        uid: layerfs_home::lock::flock::euid(),
        gid: layerfs_home::lock::flock::egid(),
        directory: env.display().to_string(),
        port: None,
        process: None,
        image: "local".to_owned(),
        labels: Vec::new(),
        network: None,
    });
    write_record(
        &paths::sandbox_record(&home, sandbox_name),
        &SdkValue::map([
            ("layout", SdkValue::Int(4)),
            ("name", t(sandbox_name)),
            ("machine", t(layerfs_home::names::HOST_MACHINE)),
            ("id", t(sandbox_name)),
            ("environment", env_record.to_record()),
            (
                "daemons",
                SdkValue::List(vec![SdkValue::map([
                    ("store", t("demo")),
                    ("state", t("started")),
                ])]),
            ),
        ]),
    )
    .unwrap();

    let folder = paths::sandbox_dir(&home, sandbox_name);
    let daemon_dir = discovery::daemon_dir(&folder, "demo");
    home::private_dir(daemon_dir.parent().unwrap()).unwrap();
    home::private_dir(&daemon_dir).unwrap();
    if malformed {
        std::fs::write(daemon_dir.join("record.json"), b"{not-json").unwrap();
    }

    let ws_point = folder.join("workspaces").join("b1");
    std::fs::create_dir_all(&ws_point).unwrap();
    let ws_dir = folder.join("workspace");
    std::fs::create_dir_all(&ws_dir).unwrap();
    let ws_byte = 0x51u8;
    let ws_id = format!("{ws_byte:02x}").repeat(32);
    let ws_file = ws_dir.join(format!("{ws_id}.json"));
    WorkspaceRecord::mounted(
        ws_id,
        Some("b1"),
        ("p", "demo"),
        ("b1", ws_point.to_str().unwrap()),
        7,
    )
    .write(&ws_file)
    .unwrap();

    let store_rec = layerfs_store::admin::record::store::StoreRecord::read(&home, "demo")
        .unwrap()
        .unwrap();
    let open =
        layerfs_store::admin::open::args::OpenArgs::of_record(&home, "demo", &store_rec).unwrap();
    let branch = layerfs_store::data::branch::branch_named(&open, "p", "b1").unwrap();
    layerfs_store::admin::open::service::with_service(&open, |service| {
        let project_id = layerfs_store_service::lookup::project(&service.store, "p")?.id;
        let intent = GcIntent::shared(
            [ws_byte; 16],
            GcIntentKind::Mount,
            GcScopeKind::Branch,
            branch.as_slice().to_vec(),
        )
        .in_project(project_id.as_slice().to_vec())
        .named(Some("p"), Some("b1"))
        .placed(
            Some([ws_byte; 32]),
            Some(sandbox_name),
            Some(layerfs_home::names::HOST_MACHINE),
        );
        service
            .store
            .history()
            .gc_register(&intent)
            .map_err(|e| layerfs_home::reply::outcome::refused("Failed", format!("{e:?}")))?;
        Ok(())
    })
    .unwrap();
    layerfs_store::admin::open::close::close_idle(std::time::Duration::ZERO);
    assert_eq!(holder_count(&home), 1);
    (home, ws_file)
}

fn check_missing_or_unreadable(tag: &str, malformed: bool) {
    let _daemon = crate::stand_in_daemon();
    for force in [false, true] {
        let (home, ws_file) = missing_or_unreadable_fixture(&format!("{tag}-{force}"), malformed);
        let outcome = api_call(
            &home,
            "workspace.unmount",
            &[
                ("workspace", t("reviewbox:b1")),
                ("force", SdkValue::Bool(force)),
            ],
            false,
        );
        let holders = holder_count(&home);
        let ws_exists = ws_file.exists();
        let summary = format!(
            "outcome={outcome:?} holders={holders} workspace_record_exists={ws_exists} malformed={malformed} force={force}"
        );
        layerfs_store::admin::open::close::close_idle(std::time::Duration::ZERO);
        std::fs::remove_dir_all(&home).unwrap();
        assert!(holders == 0 || (outcome.is_err() && ws_exists), "{summary}");
    }
}

#[test]
fn missing_daemon_record_does_not_silently_leave_a_mount_holder() {
    check_missing_or_unreadable("missing-daemon", false);
}

#[test]
fn unreadable_daemon_record_does_not_silently_leave_a_mount_holder() {
    check_missing_or_unreadable("unreadable-daemon", true);
}

#[test]
fn repeated_forced_cleanup_is_idempotent_and_rejects_unknown_handles() {
    let _daemon = crate::stand_in_daemon();
    let cases: &[(&str, &str, u8)] = &[
        #[cfg(target_os = "macos")]
        ("repeat-named", "box9", 0x69),
        ("repeat-host", "host", 0x6a),
    ];
    for &(tag, sandbox_name, ws_byte) in cases {
        let (home, ws_point) = fixture(tag, sandbox_name, ws_byte);
        let handle = format!("{sandbox_name}:b1");
        let args = [
            ("workspace", t(&handle)),
            ("discard", SdkValue::Bool(true)),
            ("force", SdkValue::Bool(true)),
        ];

        let first = api_call(&home, "workspace.unmount", &args, true).unwrap();
        assert_eq!(first.get("ok"), Some(&SdkValue::Bool(true)), "{first:?}");
        assert!(!ws_point.exists());
        assert_eq!(holder_count(&home), 0);

        // Second identical cleanup returns the same terminal success without
        // touching mounts or Store holders.
        let second = api_call(&home, "workspace.unmount", &args, false).unwrap();
        assert_eq!(second.get("ok"), Some(&SdkValue::Bool(true)), "{second:?}");
        let second_detail = api_call(&home, "workspace.unmount", &args, true).unwrap();
        assert_eq!(second_detail, first, "{second_detail:?}");
        assert_eq!(holder_count(&home), 0);

        // Non-unmount calls on the cleaned handle still report NotFound.
        let status_err = api_call(
            &home,
            "workspace.status",
            &[("workspace", t(&handle))],
            false,
        )
        .unwrap_err();
        assert_eq!(status_err.code, "NotFound", "{status_err:?}");

        // Unknown / never-mounted handles are never treated as already cleaned.
        let unknown_handle = format!("{sandbox_name}:nope");
        let unknown_err = api_call(
            &home,
            "workspace.unmount",
            &[
                ("workspace", t(&unknown_handle)),
                ("discard", SdkValue::Bool(true)),
                ("force", SdkValue::Bool(true)),
            ],
            false,
        )
        .unwrap_err();
        assert_eq!(unknown_err.code, "NotFound", "{unknown_err:?}");
        assert_eq!(unknown_err.detail.get_text("code"), Some("NotMounted"));

        #[cfg(feature = "machine")]
        {
            let sb_after = api_call(
                &home,
                "sandbox.doctor",
                &[("sandbox", t(sandbox_name)), ("full", SdkValue::Bool(true))],
                false,
            )
            .unwrap();
            assert_eq!(
                sb_after.get("ok"),
                Some(&SdkValue::Bool(true)),
                "{sb_after:?}"
            );
            let store_after =
                api_call(&home, "store.doctor", &[("store", t("demo"))], false).unwrap();
            assert_eq!(
                store_after.get("ok"),
                Some(&SdkValue::Bool(true)),
                "{store_after:?}"
            );
        }

        layerfs_store::admin::open::close::close_idle(std::time::Duration::ZERO);
        std::fs::remove_dir_all(&home).unwrap();
    }
}
