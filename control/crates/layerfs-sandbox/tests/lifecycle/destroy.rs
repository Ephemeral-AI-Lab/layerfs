//! Whole-Sandbox destruction from persisted records, with real SQLite Stores
//! and deterministic process kills at the test-only lifecycle socket gates.
#![cfg(all(
    any(target_os = "linux", target_os = "macos"),
    feature = "sandbox-fault"
))]

use layerfs_history::records::{GcIntent, GcScopeKind};
use layerfs_history::{
    BranchId, ForkRequest, ForkSource, HistoryName, PlaceAuthority, WorkspaceId,
};
use layerfs_home::disk::{self, paths, write_record};
use layerfs_home::names::StoreName;
use layerfs_machine::record::machine::MachineRecord;
use layerfs_os::process::LocalProcess;
use layerfs_protocol::sdk::{hex, SdkRefusal, SdkValue};
use layerfs_sandbox::lifecycle::destroy::{Destroyed, Runtime};
use layerfs_sandbox::lifecycle::force_remove::local_host;
use layerfs_sandbox::record::{mount_place, DaemonRecord, Local, SandboxRecord, WorkspaceRecord};
use layerfs_sandbox::route::machine::Host;
use layerfs_store::admin::open::args::OpenArgs;
use layerfs_store::admin::open::close::close_idle;
use layerfs_store::admin::open::service::with_service;
use layerfs_store::admin::record::store::StoreRecord;
use layerfs_store::backend::sqlite::create::create;
use layerfs_store::data::project::init::sqlite::{add_project, ProjectAdd};
use layerfs_store_service::history::gc_admission;
use layerfs_store_service::lookup;
use std::path::{Path, PathBuf};
use std::time::Duration;

const STORES: [&str; 2] = ["shop", "docs"];
const B1: [u8; 16] = [64; 16];

fn t(s: &str) -> SdkValue {
    SdkValue::text(s)
}

fn root(tag: &str) -> PathBuf {
    // The Cargo target can be a FUSE mount, unsuitable for SQLite locks.
    let base = std::env::temp_dir();
    base.join(format!("lfs-destroy-{tag}-{}", std::process::id()))
}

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

fn local(name: &str, directory: &Path, process: Option<LocalProcess>) -> DaemonRecord {
    DaemonRecord::local(Local {
        platform: "linux".to_owned(),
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

struct Fixture {
    home: PathBuf,
    folder: PathBuf,
    runs: [PathBuf; 2],
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

fn fixture(tag: &str) -> Fixture {
    let home = root(tag);
    let _ = std::fs::remove_dir_all(&home);
    disk::private_dir(&home).unwrap();
    disk::ensure(&home).unwrap();
    let given = layerfs_sandbox::lifecycle::serve::sandbox_name(
        local_host(&home, "s1").unwrap().deploy(),
        "s1",
    )
    .unwrap();
    let env = paths::run_root(&home).join(&given);
    std::fs::create_dir_all(&env).unwrap();
    let folder = paths::sandbox_dir(&home, "s1");
    MachineRecord::built_in("docker", "home-id")
        .with_incarnation("p1:aa11.worker:10:aa")
        .write(&home)
        .unwrap();
    write_record(
        &paths::sandbox_record(&home, "s1"),
        &SdkValue::map([
            ("layout", SdkValue::Int(5)),
            ("name", t("s1")),
            ("id", t("s1")),
            ("machine", t("docker")),
            ("generation", t("p1:aa11.sandbox:10:bb")),
            ("environment", local(&given, &env, None).to_record()),
            (
                "daemons",
                SdkValue::List(
                    STORES
                        .into_iter()
                        .map(|store| SdkValue::map([("store", t(store)), ("state", t("started"))]))
                        .collect(),
                ),
            ),
        ]),
    )
    .unwrap();
    std::fs::create_dir_all(folder.join("workspace")).unwrap();
    std::fs::write(
        env.join("owner"),
        std::fs::canonicalize(&folder)
            .unwrap()
            .as_os_str()
            .as_encoded_bytes(),
    )
    .unwrap();
    let runs = std::array::from_fn(|n| {
        let store = STORES[n];
        let source = home.join(format!("source-{store}"));
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(source.join("a.txt"), b"a\n").unwrap();
        create(&home, store, None).unwrap();
        add_project(&ProjectAdd {
            home: home.clone(),
            store: StoreName::parse(store).unwrap(),
            name: "app".to_owned(),
            source,
            timeout_ms: Some(60_000),
            store_record: None,
        })
        .unwrap();
        close_idle(Duration::ZERO);
        let record = StoreRecord::read(&home, store).unwrap().unwrap();
        let open = OpenArgs::of_record(&home, store, &record).unwrap();
        let workspace = [7 + n as u8; 32];
        with_service(&open, |service| {
            let stack = lookup::project(&service.store, "app")?;
            let history = service.store.history();
            let b1 = BranchId::from_authority(B1);
            history
                .fork(&ForkRequest {
                    stack: stack.id,
                    branch: b1,
                    name: HistoryName::new("b1").unwrap(),
                    source: ForkSource::Layer(stack.head_layer),
                })
                .unwrap();
            let place = mount_place(&home, &folder, "s1")?;
            let intent = gc_admission::mount_intent(
                WorkspaceId::from_authority(workspace).unwrap(),
                &history.branch_snapshot(b1).unwrap().unwrap(),
                Some("app"),
                &place,
                PlaceAuthority {
                    machine_incarnation: place.machine_incarnation.clone(),
                    sandbox_generation: place.generation.clone(),
                },
            );
            history.gc_register(&intent).unwrap();
            Ok(())
        })
        .unwrap();
        let run = env.join("daemon").join(store);
        std::fs::create_dir_all(&run).unwrap();
        let records = layerfs_sandbox::record::discovery::daemon_dir(&folder, store);
        disk::private_dir(records.parent().unwrap()).unwrap();
        disk::private_dir(&records).unwrap();
        write_record(
            &records.join("record.json"),
            &local(&given, &run, Some(ended()))
                .of_store(store, 4)
                .to_record(),
        )
        .unwrap();
        let id = hex(&workspace);
        let file = folder.join("workspace").join(format!("{id}.json"));
        WorkspaceRecord::mounted(
            id,
            None,
            ("app", store),
            (
                "b1",
                folder.join("workspaces").join(store).to_str().unwrap(),
            ),
            1,
        )
        .write(&file)
        .unwrap();
        run
    });
    Fixture { home, folder, runs }
}

fn host(root: &Path) -> Host {
    let store = StoreRecord::read(root, "shop").unwrap().unwrap();
    let open = OpenArgs::of_record(root, "shop", &store).unwrap();
    Host {
        store: "shop".to_owned(),
        store_path: open.store_path.clone(),
        store_record: Some(store),
        ..local_host(root, "s1").unwrap()
    }
}

fn try_destroy_with(root: &Path, runtime: Runtime) -> Result<Destroyed, SdkRefusal> {
    layerfs_sandbox::lifecycle::destroy::destroy(
        &host(root),
        &paths::sandbox_dir(root, "s1"),
        runtime,
        &[],
    )
}

fn destroy_with(root: &Path, runtime: Runtime) -> Destroyed {
    try_destroy_with(root, runtime).unwrap()
}

fn destroy_root(root: &Path) -> Destroyed {
    destroy_with(root, Runtime::Gone { stopped: false })
}

fn intents(root: &Path, store: &str) -> Vec<GcIntent> {
    let record = StoreRecord::read(root, store).unwrap().unwrap();
    let open = OpenArgs::of_record(root, store, &record).unwrap();
    with_service(&open, |service| {
        Ok(service
            .store
            .history()
            .gc_intents(GcScopeKind::Branch, BranchId::from_authority(B1).as_slice())
            .unwrap())
    })
    .unwrap()
}

#[test]
fn whole_sandbox_destroy_ends_dead_daemons_records_in_two_stores() {
    let f = fixture("whole");
    assert_eq!(intents(&f.home, "shop").len(), 1);
    assert_eq!(intents(&f.home, "docs").len(), 1);
    let destroyed = destroy_with(&f.home, Runtime::Stop(0));
    assert!(destroyed.left.is_empty(), "{:?}", destroyed.left);
    assert!(destroyed.ending.is_empty());
    assert!(intents(&f.home, "shop").is_empty());
    assert!(intents(&f.home, "docs").is_empty());
    assert!(!f.folder.exists());
    assert!(!f.runs[0].exists() && !f.runs[1].exists());
    for store in STORES {
        let record = StoreRecord::read(&f.home, store).unwrap().unwrap();
        let open = OpenArgs::of_record(&f.home, store, &record).unwrap();
        with_service(&open, |service| {
            lookup::project(&service.store, "app").map(drop)
        })
        .unwrap();
    }
}

#[test]
fn mismatched_daemon_record_preserves_both_stores() {
    let f = fixture("mixed-store");
    let record = |store| {
        layerfs_sandbox::record::discovery::daemon_dir(&f.folder, store).join("record.json")
    };
    std::fs::copy(record("docs"), record("shop")).unwrap();
    let refused =
        layerfs_sandbox::lifecycle::serve::reclaim_daemon(&host(&f.home), "shop").unwrap_err();
    assert_eq!(refused.code, "Busy");
    assert!(try_destroy_with(&f.home, Runtime::Stop(0)).is_err());
    for store in STORES {
        assert!(record(store).is_file());
        assert_eq!(intents(&f.home, store).len(), 1);
    }
    assert!(f.runs.iter().all(|run| run.exists()));
}

#[test]
fn daemon_target_destroys_only_its_store_and_bindings() {
    let f = fixture("daemon-target");
    let host = host(&f.home);
    assert!(
        layerfs_sandbox::lifecycle::serve::reclaim_daemon_handed(&host, "shop")
            .unwrap()
            .is_empty()
    );
    assert!(intents(&f.home, "shop").is_empty());
    assert_eq!(intents(&f.home, "docs").len(), 1);
    assert!(!f.runs[0].exists());
    assert!(f.runs[1].exists());
    assert!(f.folder.exists());
    assert!(
        layerfs_sandbox::record::discovery::daemon_record(&f.folder, "shop")
            .unwrap()
            .is_none()
    );
    assert!(
        layerfs_sandbox::record::discovery::daemon_record(&f.folder, "docs")
            .unwrap()
            .is_some()
    );
}

#[test]
fn caller_redo_from_home_records_is_binding_scoped_and_idempotent() {
    let f = fixture("caller-redo");
    let record = SandboxRecord::read(&f.home, "s1").unwrap().unwrap();
    let left = layerfs_sandbox::lifecycle::mount_intents::discard_home(&f.home, &record);
    assert!(left.is_empty(), "{left:?}");
    assert!(intents(&f.home, "shop").is_empty());
    assert!(intents(&f.home, "docs").is_empty());
    assert!(f.folder.exists() && f.runs[0].exists() && f.runs[1].exists());
    let again = layerfs_sandbox::lifecycle::mount_intents::discard_home(&f.home, &record);
    assert!(again.is_empty(), "{again:?}");
    for store in STORES {
        let record = StoreRecord::read(&f.home, store).unwrap().unwrap();
        let open = OpenArgs::of_record(&f.home, store, &record).unwrap();
        with_service(&open, |service| {
            lookup::project(&service.store, "app").map(drop)
        })
        .unwrap();
    }
}

#[test]
fn forced_close_entry_resumes_after_record_json_was_deleted() {
    let f = fixture("entry-resume");
    let record = disk::read_record(&paths::sandbox_record(&f.home, "s1"))
        .unwrap()
        .unwrap();
    let environment = record.get("environment").unwrap().clone();
    layerfs_home::record::file::write_entity(&f.folder.join("destroying.json"), &environment)
        .unwrap();
    std::fs::remove_file(paths::sandbox_record(&f.home, "s1")).unwrap();
    assert!(layerfs_sandbox::lifecycle::destroy::in_progress(&f.folder).unwrap());

    let answer = layerfs_sandbox::lifecycle::force_remove::close(&host(&f.home), &[]).unwrap();
    assert_eq!(answer.get_text("kind"), Some("Closed"), "{answer:?}");
    assert!(answer.get("left").is_some(), "{answer:?}");
    assert!(answer.get("unknown").is_some(), "{answer:?}");
    assert!(intents(&f.home, "shop").is_empty());
    assert!(intents(&f.home, "docs").is_empty());
    assert!(!f.folder.exists());
}

#[test]
fn records_only_sends_no_signal_and_discards_no_store_row() {
    struct NoDrain;
    impl layerfs_sandbox::lifecycle::serve::WorkspaceDrain for NoDrain {
        fn drain(
            &self,
            _: &Host,
            _: &str,
            _: &layerfs_store::data::project::record::discovery::Guard,
        ) {
        }
    }

    let f = fixture("records-only");
    let mut daemon = std::process::Command::new("/bin/sleep")
        .arg("60")
        .spawn()
        .unwrap();
    let seen = LocalProcess::observe(daemon.id()).unwrap();
    let env = f.runs[0].parent().unwrap().parent().unwrap();
    let given = env.file_name().unwrap().to_str().unwrap();
    write_record(
        &layerfs_sandbox::record::discovery::daemon_dir(&f.folder, "shop").join("record.json"),
        &local(given, &f.runs[0], Some(seen))
            .of_store("shop", 4)
            .to_record(),
    )
    .unwrap();
    let record_path = paths::sandbox_record(&f.home, "s1");
    let mut record = disk::read_record(&record_path).unwrap().unwrap();
    if let SdkValue::Map(fields) = &mut record {
        for (name, value) in fields {
            if name == "environment" {
                if let SdkValue::Map(environment) = value {
                    environment.retain(|(name, _)| name != "directory");
                }
            }
        }
    }
    write_record(&record_path, &record).unwrap();
    let host = host(&f.home);
    let turn = layerfs_sandbox::record::discovery::guard(&f.folder).unwrap();
    let answer =
        layerfs_sandbox::lifecycle::serve::close_held(&host, true, &[], &NoDrain, &f.folder, &turn)
            .unwrap();
    assert_eq!(answer.get_text("kind"), Some("Forgotten"));
    assert!(
        daemon.try_wait().unwrap().is_none(),
        "records-only signalled it"
    );
    daemon.kill().unwrap();
    daemon.wait().unwrap();
    assert!(f.runs[0].exists() && f.runs[1].exists());
    assert_eq!(intents(&f.home, "shop").len(), 1);
    assert_eq!(intents(&f.home, "docs").len(), 1);
}

/// A recorded boot of the other kind cannot prove a live daemon dead.
#[cfg(target_os = "macos")]
#[test]
fn mixed_session_and_fallback_boot_ids_never_kill_a_live_daemon() {
    use std::process::Command;
    for mode in ["live", "stale"] {
        let f = fixture(&format!("mixed-{mode}"));
        let mut child = Command::new("/bin/sleep").arg("60").spawn().unwrap();
        let mut seen = LocalProcess::observe(child.id()).unwrap();
        if mode == "stale" {
            child.kill().unwrap();
            child.wait().unwrap();
        }
        seen.boot = Some(if seen.boot.unwrap() <= u64::MAX as u128 {
            1 << 127
        } else {
            1
        });
        let point = f.folder.join("workspaces/shop");
        std::fs::create_dir_all(&point).unwrap();
        let given = f.runs[0]
            .parent()
            .and_then(Path::parent)
            .and_then(Path::file_name)
            .unwrap()
            .to_str()
            .unwrap();
        write_record(
            &layerfs_sandbox::record::discovery::daemon_dir(&f.folder, "shop").join("record.json"),
            &local(given, &f.runs[0], Some(seen))
                .of_store("shop", 4)
                .to_record(),
        )
        .unwrap();
        let result = layerfs_sandbox::lifecycle::serve::reclaim_daemon(&host(&f.home), "shop");
        if mode == "live" {
            assert!(result.is_err());
            assert!(child.try_wait().unwrap().is_none(), "live owner killed");
            assert!(point.exists(), "a refused Stop cleared the daemon mount");
            assert!(
                layerfs_sandbox::record::discovery::daemon_dir(&f.folder, "shop")
                    .join("record.json")
                    .is_file()
            );
            assert_eq!(intents(&f.home, "shop").len(), 1);
            child.kill().unwrap();
            child.wait().unwrap();
        } else {
            result.unwrap();
            assert!(
                layerfs_sandbox::record::discovery::daemon_record(&f.folder, "shop")
                    .unwrap()
                    .is_none()
            );
            assert!(intents(&f.home, "shop").is_empty());
        }
        assert_eq!(intents(&f.home, "docs").len(), 1);
    }
}

#[test]
fn destroy_fault_child() {
    let Some(root) = std::env::var_os("LAYERFS_DESTROY_TEST_ROOT") else {
        return;
    };
    try_destroy_with(Path::new(&root), Runtime::Stop(0)).unwrap();
}

#[test]
fn run_deletion_failure_keeps_bindings_and_records_for_retry() {
    let f = fixture("run-error");
    let marker = f.runs[0].parent().unwrap().parent().unwrap().join("owner");
    let saved = std::fs::read(&marker).unwrap();
    std::fs::write(&marker, b"other").unwrap();
    let Err(refusal) = try_destroy_with(&f.home, Runtime::Gone { stopped: false }) else {
        panic!("deleted another owner's run");
    };
    assert!(refusal.detail.get("left").is_some(), "{refusal:?}");
    std::fs::write(&marker, saved).unwrap();
    assert!(f.folder.join("record.json").is_file());
    assert_eq!(intents(&f.home, "shop").len(), 1);
    assert_eq!(intents(&f.home, "docs").len(), 1);

    destroy_root(&f.home);
    assert!(intents(&f.home, "shop").is_empty());
    assert!(intents(&f.home, "docs").is_empty());
    assert!(!f.folder.exists());
}

#[test]
fn silent_nonempty_private_root_keeps_bindings_and_records_for_retry() {
    let f = fixture("nonempty-private");
    let environment = f.runs[0].parent().unwrap().parent().unwrap();
    let mut private = environment.as_os_str().to_owned();
    private.push(".root");
    let private = PathBuf::from(private);
    std::fs::create_dir(&private).unwrap();
    std::fs::write(private.join("residue"), b"kept").unwrap();

    let Err(refusal) = try_destroy_with(&f.home, Runtime::Gone { stopped: false }) else {
        panic!("a non-empty private root was discarded as if cleanup succeeded");
    };
    assert!(refusal.detail.get("left").is_some(), "{refusal:?}");
    assert!(private.exists());
    assert!(f.folder.join("record.json").is_file());
    assert_eq!(intents(&f.home, "shop").len(), 1);
    assert_eq!(intents(&f.home, "docs").len(), 1);

    std::fs::remove_file(private.join("residue")).unwrap();
    destroy_root(&f.home);
    assert!(!private.exists());
    assert!(intents(&f.home, "shop").is_empty());
    assert!(intents(&f.home, "docs").is_empty());
    assert!(!f.folder.exists());
}

#[test]
#[cfg(unix)]
fn destroy_converges_after_a_kill_at_each_stage() {
    use std::io::{BufRead, BufReader};
    use std::os::unix::net::UnixListener;
    use std::process::{Command, Stdio};

    for point in [
        "destroy:Validated",
        "destroy:AfterKill",
        "destroy:RunFolderDeleted",
        "destroy:AfterRunDeletion",
        "destroy:StoreDiscarded",
        "destroy:AfterDiscard",
        "destroy:BeforeRecordsDeletion",
        "destroy:RecordDeleted",
        "destroy:AfterRecordsDeletion",
    ] {
        let tag = point.rsplit(':').next().unwrap();
        let f = fixture(tag);
        let socket = root(&format!("gate-{tag}")).with_extension("sock");
        let _ = std::fs::remove_file(&socket);
        let listener = UnixListener::bind(&socket).unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "destroy::destroy_fault_child",
                "--test-threads=1",
            ])
            .env("LAYERFS_DESTROY_TEST_ROOT", &f.home)
            .env("LAYERFS_STAGE_GATE", &socket)
            .env("LAYERFS_STAGE_POINT", point)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let (stream, _) = listener.accept().unwrap();
        let mut announced = String::new();
        // Keep the peer open until SIGKILL. EOF would release the gate.
        BufReader::new(&stream).read_line(&mut announced).unwrap();
        assert_eq!(announced.trim(), point);
        child.kill().unwrap();
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(child.wait().unwrap().signal(), Some(9), "{point}");
        drop(stream);
        std::fs::remove_file(&socket).unwrap();

        if point == "destroy:Validated" {
            assert!(f.folder.exists());
            assert_eq!(intents(&f.home, "shop").len(), 1);
            assert_eq!(intents(&f.home, "docs").len(), 1);
        }
        if point == "destroy:RecordDeleted" {
            assert_eq!(std::fs::read_dir(&f.folder).unwrap().count(), 1);
            assert!(layerfs_sandbox::lifecycle::destroy::in_progress(&f.folder).unwrap());
            let answer =
                layerfs_sandbox::lifecycle::force_remove::close(&host(&f.home), &[]).unwrap();
            assert_eq!(answer.get_text("kind"), Some("Closed"), "{answer:?}");
        } else if point != "destroy:AfterRecordsDeletion" {
            destroy_root(&f.home);
        }
        assert!(
            intents(&f.home, "shop").is_empty(),
            "{point}: shop row left"
        );
        assert!(
            intents(&f.home, "docs").is_empty(),
            "{point}: docs row left"
        );
        assert!(!f.folder.exists(), "{point}: record folder left");
    }
}

#[test]
fn host_workspace_cleanup_without_daemon_record() {
    use layerfs_home::names::HOST_ENVIRONMENT;
    let home = root("no-daemon");
    disk::private_dir(&home).unwrap();
    disk::ensure(&home).unwrap();
    let folder = paths::sandbox_dir(&home, HOST_ENVIRONMENT);
    std::fs::create_dir_all(folder.join("workspace")).unwrap();
    let path = folder.join("workspace").join(format!("{:064x}.json", 1));
    WorkspaceRecord::mounted(
        format!("{:064x}", 1),
        Some("old"),
        ("api", "docs"),
        ("main", home.join("mount").to_str().unwrap()),
        1,
    )
    .write(&path)
    .unwrap();
    let host = Host {
        store: "docs".into(),
        ..local_host(&home, HOST_ENVIRONMENT).unwrap()
    };
    let result = layerfs_sandbox::lifecycle::serve::reclaim_daemon(&host, "docs");
    let kept = path.exists();
    std::fs::remove_dir_all(&home).unwrap();
    assert!(result.is_ok() && !kept, "kept={kept}, result={result:?}");
}

#[test]
fn dead_orphan_partial_delete() {
    use std::os::unix::fs::PermissionsExt;
    let home = root("dead-orphan");
    std::fs::create_dir_all(home.join("shop")).unwrap();
    std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o755)).unwrap();
    let dead = ended();
    std::fs::write(
        home.join("shop/daemon.process"),
        format!("{} {} {:032x}\n", dead.pid, dead.start, dead.boot.unwrap()),
    )
    .unwrap();
    assert!(dead.gone());
    let local = layerfs_sandbox::spawn::Local::process(&home)
        .unwrap()
        .naming("shop")
        .unwrap();
    let fail = local
        .create(
            Path::new("/bin/false"),
            b"x",
            Duration::from_secs(1),
            vec![],
        )
        .unwrap_err();
    std::fs::remove_dir_all(&home).unwrap();
    assert_eq!(
        fail.phase,
        layerfs_sandbox::spawn::LocalPhase::Listener,
        "{fail:?}"
    );
}

#[test]
fn native_nonempty_private() {
    use layerfs_machine::{MachineUsers, Reach};
    let f = fixture("native-private");
    let env = f.runs[0].parent().unwrap().parent().unwrap();
    let private = PathBuf::from(format!("{}.root", env.display()));
    std::fs::create_dir(&private).unwrap();
    std::fs::write(private.join("residue"), b"kept").unwrap();
    let mut sink = |_| {};
    let mut events = layerfs_home::reply::events::Events::new(&mut sink);
    let close = layerfs_sandbox::users::MACHINE.related().close_on;
    let closed = close(&f.home, "docker", Reach::Native, &mut events).unwrap();
    assert!(closed.closed.is_empty() && f.folder.exists() && intents(&f.home, "shop").len() == 1);
}

#[test]
fn post_stop_overlay_message() {
    use std::os::unix::fs::PermissionsExt;
    let home = root("late-overlay");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o755)).unwrap();
    let exe = home.join("fixture");
    crate::script::write(&exe, "#!/bin/sh\ntrap 'echo pending > overlay/7.sqlite; exit 0' TERM\necho LAYERFS_DAEMON_LISTEN 127.0.0.1:40404\nwhile true; do sleep 0.05; done\n", 0o755);
    let local = layerfs_sandbox::spawn::Local::process(&home)
        .unwrap()
        .naming("shop")
        .unwrap();
    let daemon = local
        .create(&exe, b"x", Duration::from_secs(2), vec![])
        .unwrap();
    let process = daemon.process().unwrap();
    let failed = local
        .create(
            Path::new("/bin/false"),
            b"x",
            Duration::from_secs(2),
            vec![],
        )
        .unwrap_err();
    let gone = process.gone();
    let kept = home.join("shop/overlay/7.sqlite").is_file();
    std::fs::remove_dir_all(&home).unwrap();
    assert!(
        gone && kept && !format!("{failed:?}").contains("neither stopped"),
        "gone={gone} kept={kept} failure={failed:?}"
    );
}
