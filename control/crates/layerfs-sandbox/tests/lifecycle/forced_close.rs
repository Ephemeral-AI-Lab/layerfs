//! A forced close with no daemon control answer still ends the mount intent
//! recorded for every Workspace binding after the runtime stops.
#![cfg(any(target_os = "linux", target_os = "macos"))]
use layerfs_history::records::GcScopeKind;
use layerfs_history::{
    BranchId, ForkRequest, ForkSource, HistoryName, PlaceAuthority, WorkspaceId,
};
use layerfs_home::disk::{self, paths, write_record};
use layerfs_home::names::StoreName;
use layerfs_machine::record::machine::MachineRecord;
use layerfs_os::process::LocalProcess;
use layerfs_protocol::sdk::{hex, SdkValue};
use layerfs_sandbox::lifecycle::force_remove::local_host;
use layerfs_sandbox::lifecycle::serve;
use layerfs_sandbox::record::{discovery, mount_place, DaemonRecord, Local, WorkspaceRecord};
use layerfs_sandbox::route::machine::Host;
use layerfs_store::admin::open::args::OpenArgs;
use layerfs_store::admin::open::service::with_service;
use layerfs_store::admin::record::store::StoreRecord;
use layerfs_store::data::project::init::sqlite::{add_project, ProjectAdd};
use layerfs_store_service::history::gc_admission;
use layerfs_store_service::lookup;
use std::path::Path;
use std::time::Duration;

const B1: [u8; 16] = [64; 16];

fn t(s: &str) -> SdkValue {
    SdkValue::text(s)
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
        process: process.map(|p| (p.pid, p.start, format!("{:032x}", p.boot.unwrap()))),
        port: process.map(|_| 9),
        image: "local".to_owned(),
        labels: Vec::new(),
        network: None,
    })
}

struct NoDrain;
impl serve::WorkspaceDrain for NoDrain {
    fn drain(&self, _: &Host, _: &str, _: &layerfs_store::data::project::record::discovery::Guard) {
    }
}

#[test]
fn forced_close_ends_recorded_mount_intent_without_a_daemon_answer() {
    let home = std::env::temp_dir().join(format!("lfs-force-close-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    disk::private_dir(&home).unwrap();
    disk::ensure(&home).unwrap();
    let base = local_host(&home, "s1").unwrap();
    let given = serve::sandbox_name(base.deploy(), "s1").unwrap();
    let env = paths::run_root(&home).join(&given);
    let run = env.join("daemon").join("shop");
    std::fs::create_dir_all(&run).unwrap();
    let folder = paths::sandbox_dir(&home, "s1");
    MachineRecord::built_in("dev", "home-id")
        .with_incarnation("p1:aa11.worker:10:aa")
        .write(&home)
        .unwrap();
    write_record(
        &paths::sandbox_record(&home, "s1"),
        &SdkValue::map([
            ("layout", SdkValue::Int(5)),
            ("name", t("s1")),
            ("id", t("s1")),
            ("machine", t("dev")),
            ("generation", t("p1:aa11.sandbox:10:bb")),
            ("environment", local(&given, &env, None).to_record()),
            (
                "daemons",
                SdkValue::List(vec![SdkValue::map([
                    ("store", t("shop")),
                    ("state", t("started")),
                ])]),
            ),
        ]),
    )
    .unwrap();

    let source = home.join("source");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(source.join("a.txt"), b"a\n").unwrap();
    layerfs_store::backend::sqlite::create::create(&home, "shop", None).unwrap();
    add_project(&ProjectAdd {
        home: home.clone(),
        store: StoreName::parse("shop").unwrap(),
        name: "app".to_owned(),
        source,
        timeout_ms: Some(60_000),
        store_record: None,
    })
    .unwrap();
    layerfs_store::admin::open::close::close_idle(Duration::ZERO);
    let store_record = StoreRecord::read(&home, "shop").unwrap().unwrap();
    let open = OpenArgs::of_record(&home, "shop", &store_record).unwrap();
    let workspace = [7; 32];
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

    let records = discovery::daemon_dir(&folder, "shop");
    disk::private_dir(records.parent().unwrap()).unwrap();
    disk::private_dir(&records).unwrap();
    let mut child = std::process::Command::new("/bin/sleep")
        .arg("30")
        .spawn()
        .unwrap();
    let ended = LocalProcess::observe(child.id()).unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    write_record(
        &records.join("record.json"),
        &local(&given, &run, Some(ended))
            .of_store("shop", 4)
            .to_record(),
    )
    .unwrap();
    let point = folder.join("workspaces").join("w");
    std::fs::create_dir_all(&point).unwrap();
    let id = hex(&workspace);
    std::fs::create_dir_all(folder.join("workspace")).unwrap();
    WorkspaceRecord::mounted(
        id.clone(),
        Some("w"),
        ("app", "shop"),
        ("b1", point.to_str().unwrap()),
        1,
    )
    .write(&folder.join("workspace").join(format!("{id}.json")))
    .unwrap();
    let host = Host {
        store: "shop".to_owned(),
        store_path: open.store_path.clone(),
        store_record: Some(store_record),
        ..base
    };
    let answer = serve::close(&host, true, &[], &NoDrain).unwrap();
    assert_eq!(
        answer.get("left"),
        Some(&SdkValue::List(Vec::new())),
        "{answer:?}"
    );
    with_service(&open, |service| {
        assert!(service
            .store
            .history()
            .gc_intents(GcScopeKind::Branch, BranchId::from_authority(B1).as_slice())
            .unwrap()
            .is_empty());
        Ok(())
    })
    .unwrap();
    let _ = std::fs::remove_dir_all(home);
}

struct CountingDrain {
    calls: std::sync::atomic::AtomicUsize,
}
impl serve::WorkspaceDrain for CountingDrain {
    fn drain(&self, _: &Host, _: &str, _: &layerfs_store::data::project::record::discovery::Guard) {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Unreadable daemon identity must refuse `close` before any drain or file
/// effect (`#1732`: "Unreadable identity must leave files intact"). With a
/// second Store's daemon record undecodable by this build and a healthy
/// Store's recorded mount, a forced close is refused `Busy` *before* the
/// healthy Store's Workspace is drained, and every record and binding stays.
#[test]
fn unreadable_daemon_record_stops_force_close_before_any_drain() {
    let home = std::env::temp_dir().join(format!("lfs-unreadable-close-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    disk::private_dir(&home).unwrap();
    disk::ensure(&home).unwrap();
    let base = local_host(&home, "s1").unwrap();
    let given = serve::sandbox_name(base.deploy(), "s1").unwrap();
    let env = paths::run_root(&home).join(&given);
    let run = env.join("daemon").join("shop");
    std::fs::create_dir_all(&run).unwrap();
    let folder = paths::sandbox_dir(&home, "s1");
    MachineRecord::built_in("dev", "home-id")
        .with_incarnation("p1:aa11.worker:10:aa")
        .write(&home)
        .unwrap();
    write_record(
        &paths::sandbox_record(&home, "s1"),
        &SdkValue::map([
            ("layout", SdkValue::Int(5)),
            ("name", t("s1")),
            ("id", t("s1")),
            ("machine", t("dev")),
            ("generation", t("p1:aa11.sandbox:10:bb")),
            ("environment", local(&given, &env, None).to_record()),
            (
                "daemons",
                SdkValue::List(vec![
                    SdkValue::map([("store", t("shop")), ("state", t("started"))]),
                    SdkValue::map([("store", t("docs")), ("state", t("started"))]),
                ]),
            ),
        ]),
    )
    .unwrap();

    let source = home.join("source");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(source.join("a.txt"), b"a\n").unwrap();
    layerfs_store::backend::sqlite::create::create(&home, "shop", None).unwrap();
    add_project(&ProjectAdd {
        home: home.clone(),
        store: StoreName::parse("shop").unwrap(),
        name: "app".to_owned(),
        source,
        timeout_ms: Some(60_000),
        store_record: None,
    })
    .unwrap();
    layerfs_store::admin::open::close::close_idle(Duration::ZERO);
    let store_record = StoreRecord::read(&home, "shop").unwrap().unwrap();
    let open = OpenArgs::of_record(&home, "shop", &store_record).unwrap();
    let workspace = [9; 32];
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

    let records = discovery::daemon_dir(&folder, "shop");
    disk::private_dir(records.parent().unwrap()).unwrap();
    disk::private_dir(&records).unwrap();
    let mut child = std::process::Command::new("/bin/sleep")
        .arg("30")
        .spawn()
        .unwrap();
    let ended = LocalProcess::observe(child.id()).unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    write_record(
        &records.join("record.json"),
        &local(&given, &run, Some(ended))
            .of_store("shop", 4)
            .to_record(),
    )
    .unwrap();
    let point = folder.join("workspaces").join("w");
    std::fs::create_dir_all(&point).unwrap();
    let id = hex(&workspace);
    std::fs::create_dir_all(folder.join("workspace")).unwrap();
    WorkspaceRecord::mounted(
        id.clone(),
        Some("w"),
        ("app", "shop"),
        ("b1", point.to_str().unwrap()),
        1,
    )
    .write(&folder.join("workspace").join(format!("{id}.json")))
    .unwrap();

    // A second recorded daemon Store whose record.json this build cannot decode.
    let docs_records = discovery::daemon_dir(&folder, "docs");
    disk::private_dir(&docs_records).unwrap();
    let docs_record_path = docs_records.join("record.json");
    write_record(&docs_record_path, &t("not a daemon record")).unwrap();
    assert!(discovery::daemon_record(&folder, "docs").unwrap().is_none());

    let host = Host {
        store: "shop".to_owned(),
        store_path: open.store_path.clone(),
        store_record: Some(store_record),
        ..base
    };
    let drain = CountingDrain {
        calls: std::sync::atomic::AtomicUsize::new(0),
    };
    let refusal = serve::close(&host, true, &[], &drain)
        .expect_err("unreadable daemon record must refuse close");
    assert_eq!(refusal.code, "Busy", "{refusal:?}");
    assert_eq!(
        drain.calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "close drained a Workspace before refusing an unreadable daemon record"
    );
    assert!(paths::sandbox_record(&home, "s1").is_file());
    assert!(records.join("record.json").is_file());
    assert!(docs_record_path.is_file());
    assert!(run.is_dir());
    with_service(&open, |service| {
        assert_eq!(
            service
                .store
                .history()
                .gc_intents(GcScopeKind::Branch, BranchId::from_authority(B1).as_slice())
                .unwrap()
                .len(),
            1,
            "a failed close ended the healthy Store's mount intent"
        );
        Ok(())
    })
    .unwrap();
    let _ = std::fs::remove_dir_all(home);
}
