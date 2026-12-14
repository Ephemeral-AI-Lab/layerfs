//! A daemon found dead in a running Sandbox (records layout 4): before the
//! next daemon of its Store starts (`route::place`), `reclaim_daemon`
//! clears the mount points its Workspace records name (on macOS a dead NFS
//! daemon's mounts stay in the one kernel until forced off, and the engine
//! no longer clears the shared mount home when a daemon starts), deletes
//! its folder and forgets its records. Another Store's daemon, records and
//! mount points in the same Sandbox are untouched.
//!
//! Nothing runs a daemon: an ended `sleep` stands for the dead one, and the
//! mount points are plain folders (a real NFS mount needs the daemon).
#![cfg(target_os = "macos")]
use layerfs_home::disk::{self, paths, write_record};
use layerfs_os::process::LocalProcess;
use layerfs_protocol::sdk::SdkValue;
use layerfs_sandbox::record::{discovery, DaemonRecord, Local, WorkspaceRecord};
use layerfs_sandbox::route::machine::Host;
use std::path::{Path, PathBuf};

fn t(s: &str) -> SdkValue {
    SdkValue::text(s)
}

/// A process that has ended, as a record of it names it.
fn ended() -> LocalProcess {
    let mut child = std::process::Command::new("/bin/sleep")
        .arg("30")
        .spawn()
        .unwrap();
    let seen = LocalProcess::observe(child.id()).unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    seen
}

/// A native record named `name` in `directory`, of `process` when given.
fn local(name: &str, directory: &Path, process: Option<LocalProcess>) -> DaemonRecord {
    DaemonRecord::local(Local {
        platform: "mac".to_owned(),
        name: name.to_owned(),
        container: "ab".repeat(32),
        runtime: "process",
        uid: layerfs_home::lock::flock::euid(),
        gid: layerfs_home::lock::flock::egid(),
        directory: directory.display().to_string(),
        port: process.map(|_| 9),
        process: process.map(|p| (p.pid, p.start, format!("{:032x}", p.boot.unwrap()))),
        image: "local".to_owned(),
        labels: Vec::new(),
        network: None,
    })
}

/// Workspace `n` of Store `store`, mounted at `path`, as its record keeps it.
fn workspace(records: &Path, n: u8, store: &str, path: &Path) -> PathBuf {
    let id = format!("{n:064x}");
    let file = records.join(format!("{id}.json"));
    WorkspaceRecord::mounted(
        id,
        None,
        ("api", store),
        ("main", path.to_str().unwrap()),
        i64::from(n),
    )
    .write(&file)
    .unwrap();
    file
}

#[test]
fn a_dead_daemon_s_mounts_are_cleared_before_its_store_s_next_daemon() {
    let home = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(format!("lfs-dead-daemon-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    disk::private_dir(&home).unwrap();
    disk::ensure(&home).unwrap();
    let host = layerfs_sandbox::lifecycle::force_remove::local_host(&home, "s1").unwrap();
    let given = layerfs_sandbox::lifecycle::serve::sandbox_name(host.deploy(), "s1").unwrap();
    // the environment (folders only) and its two daemons' folders
    let env = paths::run_root(&home).join(&given);
    for store in ["shop", "docs"] {
        std::fs::create_dir_all(env.join("daemon").join(store)).unwrap();
    }
    let started = |store: &str| SdkValue::map([("store", t(store)), ("state", t("started"))]);
    write_record(
        &paths::sandbox_record(&home, "s1"),
        &SdkValue::map([
            ("layout", SdkValue::Int(4)),
            ("name", t("s1")),
            ("machine", t(layerfs_home::names::HOST_MACHINE)),
            ("id", t("s1")),
            ("environment", local(&given, &env, None).to_record()),
            (
                "daemons",
                SdkValue::List(vec![started("shop"), started("docs")]),
            ),
        ]),
    )
    .unwrap();
    // the daemon of shop ended by itself; the one of docs is left alone
    let folder = paths::sandbox_dir(&home, "s1");
    for store in ["shop", "docs"] {
        let daemon = local(&given, &env.join("daemon").join(store), Some(ended()));
        let records = discovery::daemon_dir(&folder, store);
        disk::private_dir(records.parent().unwrap()).unwrap();
        disk::private_dir(&records).unwrap();
        write_record(
            &records.join("record.json"),
            &daemon.of_store(store, 4).to_record(),
        )
        .unwrap();
    }
    // their Workspaces' mount points in the Sandbox's one mount home
    let mounts = folder.join("workspaces");
    let records = folder.join("workspace");
    std::fs::create_dir_all(&records).unwrap();
    let points = [mounts.join("a"), mounts.join("b"), mounts.join("c")];
    for point in &points {
        std::fs::create_dir_all(point).unwrap();
    }
    let shop = [
        workspace(&records, 1, "shop", &points[0]),
        workspace(&records, 2, "shop", &points[1]),
    ];
    let docs = workspace(&records, 3, "docs", &points[2]);

    let host = Host {
        store: "shop".to_owned(),
        ..host
    };
    layerfs_sandbox::lifecycle::serve::reclaim_daemon(&host, "shop").unwrap();

    // shop's mount points are free for its next daemon, its records gone
    for (point, record) in points[..2].iter().zip(&shop) {
        assert!(!point.exists(), "{} was not cleared", point.display());
        assert!(!record.exists(), "{} stays", record.display());
    }
    assert!(!env.join("daemon").join("shop").exists());
    assert_eq!(discovery::daemon_stores(&folder).unwrap(), ["docs"]);
    // docs' daemon, Workspace and mount point are untouched
    assert!(points[2].is_dir());
    assert!(docs.is_file());
    assert!(env.join("daemon").join("docs").is_dir());
    std::fs::remove_dir_all(&home).unwrap();
}

/// Real SQLite Store `store` with project `app` and forked Branch `work`.
fn init_store(home: &Path, store: &str) {
    use layerfs_store::data::branch::{fork, BranchFork};
    use layerfs_store::data::project::init::sqlite::{add_project, ProjectAdd};
    layerfs_store::backend::sqlite::create::create(home, store, None).unwrap();
    let source = home.join(format!("src-{store}"));
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(source.join("file.txt"), b"ok\n").unwrap();
    add_project(&ProjectAdd {
        home: home.to_path_buf(),
        store: layerfs_home::names::StoreName::parse(store).unwrap(),
        name: "app".to_owned(),
        source,
        timeout_ms: Some(60_000),
        store_record: None,
    })
    .unwrap();
    let mut sink = |_| {};
    let mut events = layerfs_home::reply::events::Events::new(&mut sink);
    fork(
        home,
        &mut events,
        &BranchFork {
            project: format!("{store}/app"),
            name: "work".to_owned(),
            from: Some("main".to_owned()),
            at: None,
        },
    )
    .unwrap();
}

/// Registers a real mount intent for Workspace `[n; 32]` on `store/app` Branch `work`.
fn register_holder(home: &Path, store: &str, sandbox: &str, n: u8) {
    use layerfs_history::{GcIntent, GcIntentKind, GcScopeKind};
    let record = layerfs_store::admin::record::store::StoreRecord::read(home, store)
        .unwrap()
        .unwrap();
    let open = layerfs_store::admin::open::args::OpenArgs::of_record(home, store, &record).unwrap();
    let branch = layerfs_store::data::branch::branch_named(&open, "app", "work").unwrap();
    layerfs_store::admin::open::service::with_service(&open, |service| {
        let project_id = layerfs_store_service::lookup::project(&service.store, "app")?.id;
        let intent = GcIntent::shared(
            [n; 16],
            GcIntentKind::Mount,
            GcScopeKind::Branch,
            branch.as_slice().to_vec(),
        )
        .in_project(project_id.as_slice().to_vec())
        .named(Some("app"), Some("work"))
        .placed(
            Some([n; 32]),
            Some(sandbox),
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
}

/// Number of active Mount intents remaining on `store/app` Branch `work`.
fn holder_count(home: &Path, store: &str) -> usize {
    let record = layerfs_store::admin::record::store::StoreRecord::read(home, store)
        .unwrap()
        .unwrap();
    let open = layerfs_store::admin::open::args::OpenArgs::of_record(home, store, &record).unwrap();
    let branch = layerfs_store::data::branch::branch_named(&open, "app", "work").unwrap();
    layerfs_store::admin::open::service::with_service(&open, |service| {
        let intents = service
            .store
            .history()
            .gc_intents(layerfs_history::GcScopeKind::Branch, branch.as_slice())
            .map_err(|e| layerfs_home::reply::outcome::refused("Failed", format!("{e:?}")))?;
        Ok(intents
            .into_iter()
            .filter(|i| i.kind == layerfs_history::GcIntentKind::Mount)
            .count())
    })
    .unwrap()
}

fn named_workspace(records: &Path, n: u8, name: &str, store: &str, path: &Path) -> PathBuf {
    let id = format!("{n:02x}").repeat(32);
    let file = records.join(format!("{id}.json"));
    WorkspaceRecord::mounted(
        id,
        Some(name),
        ("app", store),
        ("work", path.to_str().unwrap()),
        i64::from(n),
    )
    .write(&file)
    .unwrap();
    file
}

struct NoDrain;
impl layerfs_sandbox::lifecycle::serve::WorkspaceDrain for NoDrain {
    fn drain(&self, _: &Host, _: &str) {}
}

#[test]
fn confirmed_dead_requires_complete_identity_and_never_guesses_alive_processes() {
    use layerfs_sandbox::lifecycle::dead_daemon::confirmed_dead;
    let me = LocalProcess::observe(std::process::id()).unwrap();
    assert!(!confirmed_dead(me));
    assert!(!confirmed_dead(LocalProcess { boot: None, ..me }));
    assert!(!confirmed_dead(LocalProcess { pid: 0, ..me }));
    assert!(confirmed_dead(LocalProcess {
        start: me.start.wrapping_add(1),
        ..me
    }));
    assert!(confirmed_dead(ended()));
}

#[test]
fn unmount_dead_workspace_refuses_without_force_and_cleans_records_and_holder_with_force() {
    use layerfs_sandbox::lifecycle::dead_daemon::unmount_dead_workspace;
    use layerfs_sandbox::record::SandboxRecord;
    let home = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(format!("lfs-dead-unmount-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    disk::private_dir(&home).unwrap();
    disk::ensure(&home).unwrap();
    init_store(&home, "demo");

    let host = layerfs_sandbox::lifecycle::force_remove::local_host(&home, "box1").unwrap();
    let given = layerfs_sandbox::lifecycle::serve::sandbox_name(host.deploy(), "box1").unwrap();
    let env = paths::run_root(&home).join(&given);
    for store in ["demo", "docs"] {
        std::fs::create_dir_all(env.join("daemon").join(store)).unwrap();
    }
    let started = |store: &str| SdkValue::map([("store", t(store)), ("state", t("started"))]);
    write_record(
        &paths::sandbox_record(&home, "box1"),
        &SdkValue::map([
            ("layout", SdkValue::Int(4)),
            ("name", t("box1")),
            ("machine", t(layerfs_home::names::HOST_MACHINE)),
            ("id", t("box1")),
            ("environment", local(&given, &env, None).to_record()),
            (
                "daemons",
                SdkValue::List(vec![started("demo"), started("docs")]),
            ),
        ]),
    )
    .unwrap();
    let folder = paths::sandbox_dir(&home, "box1");
    for store in ["demo", "docs"] {
        let daemon = local(&given, &env.join("daemon").join(store), Some(ended()));
        let rec_dir = discovery::daemon_dir(&folder, store);
        disk::private_dir(rec_dir.parent().unwrap()).unwrap();
        disk::private_dir(&rec_dir).unwrap();
        write_record(
            &rec_dir.join("record.json"),
            &daemon.of_store(store, 4).to_record(),
        )
        .unwrap();
    }
    let mounts = folder.join("workspaces");
    let records = folder.join("workspace");
    std::fs::create_dir_all(&records).unwrap();
    let p1 = mounts.join("b1");
    let p2 = mounts.join("b2");
    let p3 = mounts.join("d1");
    for p in [&p1, &p2, &p3] {
        std::fs::create_dir_all(p).unwrap();
    }
    let ws1 = named_workspace(&records, 0x11, "b1", "demo", &p1);
    let ws2 = named_workspace(&records, 0x22, "b2", "demo", &p2);
    let ws3 = named_workspace(&records, 0x33, "d1", "docs", &p3);
    register_holder(&home, "demo", "box1", 0x11);
    register_holder(&home, "demo", "box1", 0x22);
    assert_eq!(holder_count(&home, "demo"), 2);

    let host = host.select("demo", "app").unwrap();
    // Without --force: refuses Unavailable, states uncommitted changes were lost, touches nothing.
    let refused = unmount_dead_workspace(&host, p1.to_str().unwrap(), false).unwrap_err();
    assert_eq!(refused.code, "Unavailable", "{refused:?}");
    assert!(refused.message.contains("uncommitted"), "{refused:?}");
    assert_eq!(
        refused.detail.get_text("fix"),
        Some("layerfs workspace unmount box1:b1 --discard --force")
    );
    assert!(p1.is_dir() && ws1.is_file());
    assert_eq!(holder_count(&home, "demo"), 2);

    // With --force on b1: clears b1 and its holder, keeps b2 and daemon/demo while b2 stays.
    let ans = unmount_dead_workspace(&host, p1.to_str().unwrap(), true).unwrap();
    assert_eq!(ans.get_text("kind"), Some("ForceUnmounted"));
    assert!(!p1.exists() && !ws1.exists());
    assert_eq!(holder_count(&home, "demo"), 1);
    assert!(p2.is_dir() && ws2.is_file());
    assert!(env.join("daemon").join("demo").is_dir());
    assert!(SandboxRecord::read(&home, "box1")
        .unwrap()
        .unwrap()
        .daemon_of("demo")
        .is_some());

    // Repeating on already-cleaned b1 returns the same terminal ForceUnmounted without touching b2.
    let repeat = unmount_dead_workspace(&host, p1.to_str().unwrap(), true).unwrap();
    assert_eq!(repeat.get_text("kind"), Some("ForceUnmounted"));
    assert_eq!(holder_count(&home, "demo"), 1);
    assert!(p2.is_dir() && ws2.is_file());

    // Clearing the receipt (as remounting b1 via save_workspace does) drops the terminal replay.
    layerfs_sandbox::lifecycle::dead_daemon::clear_cleaned(
        &folder,
        Some("b1"),
        p1.to_str().unwrap(),
    );
    let after_clear = unmount_dead_workspace(&host, p1.to_str().unwrap(), true).unwrap_err();
    assert_eq!(after_clear.code, "NotMounted", "{after_clear:?}");

    // With --force on last workspace b2: also cleans daemon/demo and drops it from SandboxRecord.
    unmount_dead_workspace(&host, p2.to_str().unwrap(), true).unwrap();
    assert!(!p2.exists() && !ws2.exists());
    assert_eq!(holder_count(&home, "demo"), 0);
    assert!(!env.join("daemon").join("demo").exists());
    assert_eq!(discovery::daemon_stores(&folder).unwrap(), ["docs"]);
    let sb = SandboxRecord::read(&home, "box1").unwrap().unwrap();
    assert!(sb.daemon_of("demo").is_none());
    assert!(sb.daemon_of("docs").is_some());
    assert!(p3.is_dir() && ws3.is_file());

    layerfs_store::admin::open::close::close_idle(std::time::Duration::ZERO);
    std::fs::remove_dir_all(&home).unwrap();
}

#[test]
fn unmount_dead_workspace_refuses_when_daemon_process_is_alive() {
    use layerfs_sandbox::lifecycle::dead_daemon::unmount_dead_workspace;
    let home = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(format!("lfs-live-guard-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    disk::private_dir(&home).unwrap();
    disk::ensure(&home).unwrap();
    let host = layerfs_sandbox::lifecycle::force_remove::local_host(&home, "box2").unwrap();
    let given = layerfs_sandbox::lifecycle::serve::sandbox_name(host.deploy(), "box2").unwrap();
    let env = paths::run_root(&home).join(&given);
    std::fs::create_dir_all(env.join("daemon").join("demo")).unwrap();
    write_record(
        &paths::sandbox_record(&home, "box2"),
        &SdkValue::map([
            ("layout", SdkValue::Int(4)),
            ("name", t("box2")),
            ("machine", t(layerfs_home::names::HOST_MACHINE)),
            ("id", t("box2")),
            ("environment", local(&given, &env, None).to_record()),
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
    let folder = paths::sandbox_dir(&home, "box2");
    let me = LocalProcess::observe(std::process::id()).unwrap();
    let rec_dir = discovery::daemon_dir(&folder, "demo");
    disk::private_dir(rec_dir.parent().unwrap()).unwrap();
    disk::private_dir(&rec_dir).unwrap();
    write_record(
        &rec_dir.join("record.json"),
        &local(&given, &env.join("daemon").join("demo"), Some(me))
            .of_store("demo", 4)
            .to_record(),
    )
    .unwrap();
    let mounts = folder.join("workspaces");
    let records = folder.join("workspace");
    std::fs::create_dir_all(&records).unwrap();
    let p1 = mounts.join("b1");
    std::fs::create_dir_all(&p1).unwrap();
    let ws1 = named_workspace(&records, 0x44, "b1", "demo", &p1);
    let host = Host {
        store: "demo".to_owned(),
        ..host
    };
    let err = unmount_dead_workspace(&host, p1.to_str().unwrap(), true).unwrap_err();
    assert_eq!(err.code, "Unavailable", "{err:?}");
    assert!(p1.is_dir() && ws1.is_file());
    assert!(env.join("daemon").join("demo").is_dir());
    std::fs::remove_dir_all(&home).unwrap();
}

#[test]
fn sandbox_close_without_force_ends_dead_daemon_mount_holders() {
    let home = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(format!("lfs-dead-close-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    disk::private_dir(&home).unwrap();
    disk::ensure(&home).unwrap();
    init_store(&home, "demo");

    let host = layerfs_sandbox::lifecycle::force_remove::local_host(&home, "box3").unwrap();
    let given = layerfs_sandbox::lifecycle::serve::sandbox_name(host.deploy(), "box3").unwrap();
    let env = paths::run_root(&home).join(&given);
    std::fs::create_dir_all(env.join("daemon").join("demo")).unwrap();
    write_record(
        &paths::sandbox_record(&home, "box3"),
        &SdkValue::map([
            ("layout", SdkValue::Int(4)),
            ("name", t("box3")),
            ("machine", t(layerfs_home::names::HOST_MACHINE)),
            ("id", t("box3")),
            ("environment", local(&given, &env, None).to_record()),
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
    let folder = paths::sandbox_dir(&home, "box3");
    let rec_dir = discovery::daemon_dir(&folder, "demo");
    disk::private_dir(rec_dir.parent().unwrap()).unwrap();
    disk::private_dir(&rec_dir).unwrap();
    write_record(
        &rec_dir.join("record.json"),
        &local(&given, &env.join("daemon").join("demo"), Some(ended()))
            .of_store("demo", 4)
            .to_record(),
    )
    .unwrap();
    let mounts = folder.join("workspaces");
    let records = folder.join("workspace");
    std::fs::create_dir_all(&records).unwrap();
    let p1 = mounts.join("b1");
    std::fs::create_dir_all(&p1).unwrap();
    named_workspace(&records, 0x55, "b1", "demo", &p1);
    register_holder(&home, "demo", "box3", 0x55);
    assert_eq!(holder_count(&home, "demo"), 1);

    let closed = layerfs_sandbox::lifecycle::serve::close(&host, false, &[], &NoDrain).unwrap();
    assert_eq!(closed.get_text("kind"), Some("Closed"), "{closed:?}");
    assert_eq!(closed.get("left"), Some(&SdkValue::List(Vec::new())));
    assert_eq!(holder_count(&home, "demo"), 0);

    layerfs_store::admin::open::close::close_idle(std::time::Duration::ZERO);
    std::fs::remove_dir_all(&home).unwrap();
}

/// Sets up a Sandbox with a dead daemon record pointing to a foreign run root,
/// a recorded Workspace mount point folder, and a real Store mount holder.
fn foreign_run_root_fixture(
    tag: &str,
    sandbox: &str,
    ws_byte: u8,
) -> (PathBuf, Host, PathBuf, PathBuf) {
    let home = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(format!("lfs-foreign-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    disk::private_dir(&home).unwrap();
    disk::ensure(&home).unwrap();
    init_store(&home, "demo");

    let host = layerfs_sandbox::lifecycle::force_remove::local_host(&home, sandbox).unwrap();
    let given = layerfs_sandbox::lifecycle::serve::sandbox_name(host.deploy(), sandbox).unwrap();
    let env = paths::run_root(&home).join(&given);
    std::fs::create_dir_all(env.join("daemon").join("demo")).unwrap();
    write_record(
        &paths::sandbox_record(&home, sandbox),
        &SdkValue::map([
            ("layout", SdkValue::Int(4)),
            ("name", t(sandbox)),
            ("machine", t(layerfs_home::names::HOST_MACHINE)),
            ("id", t(sandbox)),
            ("environment", local(&given, &env, None).to_record()),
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
    let folder = paths::sandbox_dir(&home, sandbox);
    let rec_dir = discovery::daemon_dir(&folder, "demo");
    disk::private_dir(rec_dir.parent().unwrap()).unwrap();
    disk::private_dir(&rec_dir).unwrap();
    let foreign = home.join("another-run-root").join("daemon").join("demo");
    write_record(
        &rec_dir.join("record.json"),
        &local(&given, &foreign, Some(ended()))
            .of_store("demo", 4)
            .to_record(),
    )
    .unwrap();
    let records = folder.join("workspace");
    std::fs::create_dir_all(&records).unwrap();
    let mounts = folder.join("workspaces");
    let point = mounts.join("b1");
    std::fs::create_dir_all(&point).unwrap();
    // Real macOS process environments link `<env>/workspaces` to `<sandbox>/workspaces`.
    std::os::unix::fs::symlink(&mounts, env.join("workspaces")).unwrap();
    let ws_file = named_workspace(&records, ws_byte, "b1", "demo", &point);
    register_holder(&home, "demo", sandbox, ws_byte);
    assert_eq!(holder_count(&home, "demo"), 1);
    (home, host, point, ws_file)
}

#[test]
fn reclaim_daemon_foreign_run_root_refusal_keeps_mount_holder_and_mount_point() {
    let (home, host, point, ws_file) = foreign_run_root_fixture("reclaim-daemon", "fbox1", 0x71);
    let host = host.select("demo", "app").unwrap();
    let refusal = layerfs_sandbox::lifecycle::serve::reclaim_daemon(&host, "demo").unwrap_err();
    let left = holder_count(&home, "demo");
    let point_exists = point.exists();
    let ws_exists = ws_file.exists();
    layerfs_store::admin::open::close::close_idle(std::time::Duration::ZERO);
    std::fs::remove_dir_all(&home).unwrap();

    assert_eq!(refusal.code, "InvalidInput", "{refusal:?}");
    assert_eq!(
        left, 1,
        "a foreign run-root record must not end the Store holder"
    );
    assert!(
        point_exists,
        "a foreign run-root record must not remove the mount point"
    );
    assert!(
        ws_exists,
        "a foreign run-root record must keep the Workspace record"
    );
}

#[test]
fn close_and_unmount_foreign_daemon_run_root_refusal_keeps_holder_and_mount_point() {
    use layerfs_sandbox::lifecycle::dead_daemon::unmount_dead_workspace;
    let (home, host, point, ws_file) = foreign_run_root_fixture("close-unmount", "fbox2", 0x72);
    let selected = host.select("demo", "app").unwrap();

    let err_unmount = unmount_dead_workspace(&selected, point.to_str().unwrap(), true).unwrap_err();
    assert_eq!(err_unmount.code, "InvalidInput", "{err_unmount:?}");
    assert_eq!(holder_count(&home, "demo"), 1);
    assert!(point.exists());
    assert!(ws_file.exists());

    let err_close =
        layerfs_sandbox::lifecycle::serve::close(&host, false, &[], &NoDrain).unwrap_err();
    assert_eq!(err_close.code, "InvalidInput", "{err_close:?}");
    assert_eq!(holder_count(&home, "demo"), 1);
    assert!(point.exists());
    assert!(ws_file.exists());

    let err_force_close = layerfs_sandbox::lifecycle::force_remove::close(&host, &[]).unwrap_err();
    assert_eq!(err_force_close.code, "InvalidInput", "{err_force_close:?}");
    assert!(
        !err_force_close
            .detail
            .get_bool(layerfs_sandbox::lifecycle::force_remove::RUNTIME_STOPPED),
        "force_remove::close must validate daemons before stopping the runtime: {err_force_close:?}"
    );
    assert_eq!(holder_count(&home, "demo"), 1);
    assert!(point.exists());
    assert!(ws_file.exists());

    layerfs_store::admin::open::close::close_idle(std::time::Duration::ZERO);
    std::fs::remove_dir_all(&home).unwrap();
}

#[test]
fn reclaim_sandbox_foreign_daemon_run_root_refusal_keeps_valid_sibling_and_holder() {
    let (home, host, point, ws_file) = foreign_run_root_fixture("reclaim-sb", "fbox3", 0x73);
    // Add a valid sibling daemon `alpha` that sorts before `demo`: reclaiming
    // must reject before deleting `alpha`'s run folder or ending holders.
    let given = layerfs_sandbox::lifecycle::serve::sandbox_name(host.deploy(), "fbox3").unwrap();
    let env = paths::run_root(&home).join(&given);
    let alpha_run = env.join("daemon").join("alpha");
    std::fs::create_dir_all(&alpha_run).unwrap();
    let folder = paths::sandbox_dir(&home, "fbox3");
    let alpha_rec = discovery::daemon_dir(&folder, "alpha");
    disk::private_dir(&alpha_rec).unwrap();
    write_record(
        &alpha_rec.join("record.json"),
        &local(&given, &alpha_run, Some(ended()))
            .of_store("alpha", 4)
            .to_record(),
    )
    .unwrap();

    let err =
        layerfs_sandbox::lifecycle::serve::reclaim(&host, &"ab".repeat(32), true).unwrap_err();
    let left = holder_count(&home, "demo");
    let alpha_exists = alpha_run.is_dir();
    let point_exists = point.exists();
    let ws_exists = ws_file.exists();
    layerfs_store::admin::open::close::close_idle(std::time::Duration::ZERO);
    std::fs::remove_dir_all(&home).unwrap();

    assert_eq!(err.code, "InvalidInput", "{err:?}");
    assert_eq!(
        left, 1,
        "reclaim must not end Store holders on foreign daemon record"
    );
    assert!(
        alpha_exists,
        "reclaim must validate all daemon records before deleting any sibling daemon"
    );
    assert!(point_exists);
    assert!(ws_exists);
}
