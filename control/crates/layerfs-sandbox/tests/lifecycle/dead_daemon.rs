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
//!
//! The mount intents those Workspaces left in a real Store (made as a user
//! makes one, each intent registered as a daemon's bind registers it, with
//! the place the home records) end once the dead daemon is proven gone and
//! its folder deleted, so their Branch can be removed while the Sandbox
//! runs; another Store's stay. A daemon whose process cannot be read refuses
//! the close `Busy`, and one whose record this build cannot read is only
//! forgotten: neither ends a mount intent.
#![cfg(target_os = "macos")]
use layerfs_history::records::{GcIntent, GcScopeKind};
use layerfs_history::{
    BranchId, ForkRequest, ForkSource, HistoryName, PlaceAuthority, WorkspaceId,
};
use layerfs_home::disk::{self, paths, write_record};
use layerfs_home::names::{StoreName, HOST_ENVIRONMENT, HOST_MACHINE};
use layerfs_home::reply::events::Events;
use layerfs_home::reply::outcome::Outcome;
use layerfs_machine::record::machine::MachineRecord;
use layerfs_os::process::LocalProcess;
use layerfs_protocol::sdk::{hex, SdkRefusal, SdkValue};
use layerfs_sandbox::lifecycle::force_remove::local_host;
use layerfs_sandbox::lifecycle::mount_intents::{
    end_reclaimed_handed, handed_reclaimed, Bound, Branch, HANDED,
};
use layerfs_sandbox::lifecycle::serve;
use layerfs_sandbox::record::{
    built_ins, discovery, mount_place, DaemonRecord, Local, SandboxRecord, WorkspaceRecord,
};
use layerfs_sandbox::route::machine::send::on_machine;
use layerfs_sandbox::route::machine::{Call, Host, Op, StoreUrl};
use layerfs_store::admin::open::args::OpenArgs;
use layerfs_store::admin::open::close::close_idle;
use layerfs_store::admin::open::service::with_service;
use layerfs_store::admin::record::store::StoreRecord;
use layerfs_store::admin::route::place_view;
use layerfs_store::backend::sqlite::create::create;
use layerfs_store::data::project::init::sqlite::{add_project, ProjectAdd};
use layerfs_store_service::history::gc_admission;
use layerfs_store_service::history::removal;
use layerfs_store_service::lookup;
use std::path::{Path, PathBuf};
use std::time::Duration;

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

/// A running process standing for a daemon the close may not end.
fn running() -> std::process::Child {
    std::process::Command::new("/bin/sleep")
        .arg("60")
        .spawn()
        .unwrap()
}

/// A native record named `name` in `directory`, of `process` on `port`.
fn local(name: &str, directory: &Path, process: Option<(LocalProcess, u16)>) -> DaemonRecord {
    DaemonRecord::local(Local {
        platform: "mac".to_owned(),
        name: name.to_owned(),
        container: "ab".repeat(32),
        runtime: "process",
        uid: layerfs_home::lock::flock::euid(),
        gid: layerfs_home::lock::flock::egid(),
        directory: directory.display().to_string(),
        port: process.map(|(_, port)| port),
        process: process.map(|(p, _)| (p.pid, p.start, format!("{:032x}", p.boot.unwrap()))),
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
            ("layout", SdkValue::Int(5)),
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
        let daemon = local(&given, &env.join("daemon").join(store), Some((ended(), 9)));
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

    let mut host = host;
    host.store = "shop".to_owned();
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

const STORES: [&str; 2] = ["shop", "docs"];
const MACHINE: &str = "docker";
const B1: [u8; 16] = [64; 16];

/// One Store's dead daemon and the Workspace whose mount intent it left:
/// the host of a call on that Store in the Sandbox, as a workspace call
/// carries it, the daemon's run folder, and the Workspace's mount point.
struct Held {
    host: Host,
    run: PathBuf,
    point: PathBuf,
}

/// A home whose Sandbox `sandbox` records a dead daemon of each of
/// [`STORES`], each with one Workspace of project `app`'s Branch `b1` whose
/// mount left a placed intent in its Store. Removed when dropped.
struct Placed {
    home: PathBuf,
    folder: PathBuf,
    /// The environment's run folder, as its records name it.
    given: String,
    held: [Held; 2],
}

impl Drop for Placed {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

/// The fixture: each Store is made as a user makes one (`store create`, a
/// project add), and each intent is built and registered as a daemon's bind
/// does, with the place the home records.
fn placed(tag: &str, sandbox: &'static str) -> Placed {
    let home = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(format!("lfs-reclaim-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    disk::private_dir(&home).unwrap();
    disk::ensure(&home).unwrap();
    let given = serve::sandbox_name(local_host(&home, sandbox).unwrap().deploy(), sandbox).unwrap();
    let env = paths::run_root(&home).join(&given);
    let folder = paths::sandbox_dir(&home, sandbox);
    // a current machine incarnation and Sandbox generation: what keeps a
    // placed mount intent live while its Sandbox runs
    let machine = if sandbox == HOST_ENVIRONMENT {
        HOST_MACHINE
    } else {
        MACHINE
    };
    MachineRecord::built_in(machine, "home-id")
        .with_incarnation("p1:aa11.worker:10:aa")
        .write(&home)
        .unwrap();
    write_record(
        &paths::sandbox_record(&home, sandbox),
        &SdkValue::map([
            ("layout", SdkValue::Int(5)),
            ("name", t(sandbox)),
            ("id", t(sandbox)),
            ("machine", t(machine)),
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
    let held = std::array::from_fn(|n| {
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
            let place = mount_place(&home, &folder, sandbox)?;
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
        // its daemon's run folder and record, its Workspace's record and mount point
        let run = env.join("daemon").join(store);
        std::fs::create_dir_all(&run).unwrap();
        let daemons = discovery::daemon_dir(&folder, store);
        disk::private_dir(daemons.parent().unwrap()).unwrap();
        disk::private_dir(&daemons).unwrap();
        write_record(
            &daemons.join("record.json"),
            &local(&given, &run, Some((ended(), 9)))
                .of_store(store, 4)
                .to_record(),
        )
        .unwrap();
        let point = folder.join("workspaces").join(store);
        std::fs::create_dir_all(&point).unwrap();
        let id = hex(&workspace);
        let file = folder.join("workspace").join(format!("{id}.json"));
        WorkspaceRecord::mounted(id, None, ("app", store), ("b1", point.to_str().unwrap()), 1)
            .write(&file)
            .unwrap();
        Held {
            host: {
                let mut host = local_host(&home, sandbox).unwrap();
                host.store = store.to_owned();
                host.store_path = open.store_path.clone();
                host.store_record = Some(record);
                host
            },
            run,
            point,
        }
    });
    Placed {
        home,
        folder,
        given,
        held,
    }
}

/// The mount intents of Store `n`'s Branch `b1`.
fn intents(placed: &Placed, n: usize) -> Vec<GcIntent> {
    let open = placed.held[n].host.open_args();
    with_service(&open, |service| {
        Ok(service
            .store
            .history()
            .gc_intents(GcScopeKind::Branch, BranchId::from_authority(B1).as_slice())
            .unwrap())
    })
    .unwrap()
}

/// `branch remove <store>/app b1` as a Store call runs it, under the view
/// of the home's places.
fn branch_remove(placed: &Placed, n: usize) -> Result<SdkValue, SdkRefusal> {
    let open = placed.held[n].host.open_args();
    with_service(&open, |service| {
        let stack = lookup::project(&service.store, "app")?;
        place_view::scoped(&open, || removal::remove(&service.store, &stack, "b1"))
    })
}

/// A dead daemon's Workspaces are closed and their mount intents end, once
/// each, so their Branch is removable while the Sandbox still runs; until
/// then the row is live and holds it. Another Store's daemon, mount point
/// and mount intent in the same Sandbox are untouched, until a call on the
/// first Store closes that daemon too: it finds the Store by its record.
#[test]
fn a_dead_daemon_s_mount_intents_end_and_its_branch_removes() {
    let f = placed("ended", "s1");
    assert_eq!(intents(&f, 0).len(), 1);
    assert_eq!(branch_remove(&f, 0).unwrap_err().code, "MountsActive");
    serve::reclaim_daemon(&f.held[0].host, "shop").unwrap();
    assert!(intents(&f, 0).is_empty(), "its mount intents stay");
    let removed = branch_remove(&f, 0).unwrap();
    assert_eq!(removed.get_text("kind"), Some("Removed"), "{removed:?}");
    // docs' daemon and mount point are untouched
    assert!(f.held[1].point.is_dir() && f.held[1].run.is_dir());
    assert_eq!(
        intents(&f, 1).len(),
        1,
        "another Store's mount intent ended"
    );
    // worker thin StoreRecord on disk: cross-Store reclaim still succeeds
    // using the full StoreRecord carried in `Host::others`
    let docs_record = f.held[1].host.store_record.clone().unwrap();
    StoreRecord::from_record(
        "docs",
        SdkValue::map([
            ("v", SdkValue::Int(1)),
            ("name", t("docs")),
            ("kind", t("sqlite")),
        ]),
    )
    .write(&f.home)
    .unwrap();
    let mut cross = f.held[0].host.clone();
    cross.others = vec![("docs".to_owned(), docs_record, None)];
    serve::reclaim_daemon(&cross, "docs").unwrap();
    assert!(intents(&f, 1).is_empty(), "its mount intents stay");
}

/// Stopping a live daemon process (`live.stop`) also ends its Workspaces'
/// mount intents once the process is gone; `Op::Unmount` stays
/// `StoreUrl::Unused` so an unmount never resolves or sends PostgreSQL logins.
#[test]
fn a_live_daemon_stopped_by_reclaim_ends_its_mount_intent_and_unmount_keeps_unused_url() {
    assert_eq!(Op::Unmount.store_url(), StoreUrl::Unused);
    let f = placed("live-stop", "s1");
    let mut alive = running();
    let seen = LocalProcess::observe(alive.id()).unwrap();
    let record = discovery::daemon_dir(&f.folder, "shop").join("record.json");
    write_record(
        &record,
        &local(&f.given, &f.held[0].run, Some((seen, 9)))
            .of_store("shop", 4)
            .to_record(),
    )
    .unwrap();
    serve::reclaim_daemon(&f.held[0].host, "shop").unwrap();
    let _ = alive.wait();
    assert!(intents(&f, 0).is_empty(), "its mount intents stay");
    assert_eq!(
        branch_remove(&f, 0).unwrap().get_text("kind"),
        Some("Removed")
    );
}

/// Review F2: a process the close cannot read refuses it `Busy`, and a
/// daemon record this build cannot read is only forgotten; neither ends a
/// mount intent, so the Branch stays held.
#[test]
fn an_unreadable_process_or_daemon_record_ends_no_mount_intent() {
    let f = placed("kept", "s1");
    let reclaim = |daemon: DaemonRecord| {
        let record = discovery::daemon_dir(&f.folder, "shop").join("record.json");
        write_record(&record, &daemon.of_store("shop", 4).to_record()).unwrap();
        serve::reclaim_daemon(&f.held[0].host, "shop")
    };
    // a live process under the recorded pid, on a port no reopen admits
    let mut alive = running();
    let seen = LocalProcess::observe(alive.id()).unwrap();
    let refusal = reclaim(local(&f.given, &f.held[0].run, Some((seen, 0)))).unwrap_err();
    assert_eq!(refusal.code, "Busy", "{refusal:?}");
    assert!(alive.try_wait().unwrap().is_none(), "it was signalled");
    let _ = alive.kill();
    let _ = alive.wait();
    assert_eq!(intents(&f, 0).len(), 1, "`Busy` ended a mount intent");
    assert_eq!(branch_remove(&f, 0).unwrap_err().code, "MountsActive");
    // a daemon record this build cannot read: only it goes
    reclaim(local(&f.given, &f.held[0].run, None)).unwrap();
    assert!(discovery::daemon_record(&f.folder, "shop")
        .unwrap()
        .is_none());
    assert!(f.held[0].run.is_dir(), "a folder was deleted");
    assert_eq!(
        intents(&f, 0).len(),
        1,
        "an unreadable daemon record ended a mount intent"
    );
    assert_eq!(branch_remove(&f, 0).unwrap_err().code, "MountsActive");
}

/// The host environment: a Store call that finds the Store free forgets its
/// gone daemon (`built_ins::forget_gone`, whose host resolved no Store path),
/// and its Workspaces' mount intents end from the home's Store record.
#[test]
fn a_forgotten_host_daemon_s_mount_intents_end_from_the_store_s_record() {
    let f = placed("forgotten", HOST_ENVIRONMENT);
    built_ins::forget_gone(&f.home, "shop").unwrap();
    assert!(intents(&f, 0).is_empty(), "its mount intents stay");
    assert_eq!(
        branch_remove(&f, 0).unwrap().get_text("kind"),
        Some("Removed")
    );
    assert_eq!(
        intents(&f, 1).len(),
        1,
        "another Store's mount intent ended"
    );
}

/// The Workspace records of a daemon that ended before it was recorded go with
/// it, those of another Store stay. Each is closed under the environment's own
/// lock, which the forgetting must not hold by then.
#[test]
fn a_forgotten_daemon_that_never_recorded_leaves_no_workspace_record() {
    let f = placed("unrecorded", HOST_ENVIRONMENT);
    let daemon = discovery::daemon_dir(&f.folder, "shop");
    std::fs::remove_file(daemon.join("record.json")).unwrap();
    built_ins::forget_gone(&f.home, "shop").unwrap();
    let left = discovery::workspaces(&f.folder).unwrap();
    let stores: Vec<_> = left.iter().map(|(_, record)| record.store()).collect();
    assert_eq!(stores, [Some("docs")]);
    let record = layerfs_sandbox::record::SandboxRecord::read(&f.home, HOST_ENVIRONMENT);
    let record = record.unwrap().unwrap();
    assert!(record.daemon_of("shop").is_none() && record.daemon_of("docs").is_some());
}

/// The host environment's record, with a started daemon of each of `stores`.
fn serving(stores: &[&str]) -> SandboxRecord {
    let daemon = |store: &&str| SdkValue::map([("store", t(store)), ("state", t("started"))]);
    SandboxRecord::from_record(
        HOST_ENVIRONMENT,
        SdkValue::map([
            ("layout", SdkValue::Int(5)),
            ("name", t(HOST_ENVIRONMENT)),
            ("id", t(HOST_ENVIRONMENT)),
            ("machine", t(HOST_MACHINE)),
            (
                "daemons",
                SdkValue::List(stores.iter().map(daemon).collect()),
            ),
        ]),
    )
}

/// `call` in Sandbox `record` as the CLI sends it, `side` standing for the
/// side that runs it. The call needs a build folder with a daemon in it, not
/// that it runs; one test at a time names its own.
fn with_build(
    home: &Path,
    record: &SandboxRecord,
    call: Call,
    side: fn(Host, Call) -> Outcome,
) -> Outcome {
    static BUILD: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _one = BUILD.lock().unwrap_or_else(|e| e.into_inner());
    let build = home.join("build");
    std::fs::create_dir_all(build.join("bin")).unwrap();
    std::os::unix::fs::symlink("/bin/sh", build.join("bin").join("layerfs-daemon")).unwrap();
    let before = std::env::var_os("LAYERFS_BUILD");
    std::env::set_var("LAYERFS_BUILD", &build);
    let mut emit = |_| {};
    let answer = on_machine(home, &mut Events::new(&mut emit), record, call, side);
    match before {
        Some(value) => std::env::set_var("LAYERFS_BUILD", value),
        None => std::env::remove_var("LAYERFS_BUILD"),
    }
    answer
}

/// A mount as the CLI sends it.
fn a_mount() -> Call {
    Call::Mount {
        branch: Some("b1".to_owned()),
        name: Some("shop".to_owned()),
        writeback: false,
        allow_other: false,
        workspaces: None,
        target: None,
        force: false,
        caller: None,
    }
}

fn unmount_without_pg_url(host: Host, _call: Call) -> Outcome {
    assert!(
        host.postgresql.is_none(),
        "unmount must not send a PostgreSQL selection"
    );
    assert!(
        host.others.iter().all(|(_, _, pg)| pg.is_none()),
        "unmount must not send any other Store's PostgreSQL selection"
    );
    let handed = [Bound {
        path: "/w/shop".to_owned(),
        bound: Some(([7; 32], Branch::Named("app".to_owned(), "b1".to_owned()))),
    }];
    Ok(SdkValue::map([
        ("kind", t("Unmounted")),
        (HANDED, handed_reclaimed("shop", &handed).unwrap()),
    ]))
}

/// An unmount never builds or ships PostgreSQL logins even when another daemon
/// in the Sandbox serves a PostgreSQL Store with no saved login, and any
/// reclaimed intents handed back in `ending` are stripped and ended on the
/// caller side without refusing when a Store cannot be opened.
#[test]
fn an_unmount_never_reads_or_sends_postgresql_url_and_ends_handed_reclaimed_intents() {
    let f = placed("unmount-pg", HOST_ENVIRONMENT);
    let pg = StoreRecord::from_record(
        "pg",
        SdkValue::map([
            ("v", SdkValue::Int(1)),
            ("name", t("pg")),
            ("kind", t("postgresql")),
            ("url", t("postgresql://alice@db.example.com:5432/layerfs")),
        ]),
    );
    pg.write(&f.home).unwrap();
    let sandbox = serving(&["shop", "pg"]);
    // Only a named binding can be reclaimed, even for a known Store and valid ids.
    let id_only = SdkValue::map([
        ("store", t("shop")),
        ("workspace", t(&hex(&[7; 32]))),
        ("branch", t(&hex(&B1))),
    ]);
    let ignored = end_reclaimed_handed(
        &f.home,
        &sandbox,
        SdkValue::map([(HANDED, SdkValue::List(vec![id_only]))]),
    );
    assert!(ignored.get(HANDED).is_none());
    assert_eq!(intents(&f, 0).len(), 1);
    let unmount = Call::Unmount {
        path: Some("/w/shop".to_owned()),
    };
    let answer = with_build(&f.home, &sandbox, unmount, unmount_without_pg_url);
    let answer = answer.expect("missing login for sibling PG Store must not refuse unmount");
    assert_eq!(answer.get_text("kind"), Some("Unmounted"), "{answer:?}");
    assert!(
        answer.get(HANDED).is_none(),
        "ending field leaked: {answer:?}"
    );
    assert!(
        intents(&f, 0).is_empty(),
        "caller-side handed intent stayed"
    );
    assert_eq!(
        branch_remove(&f, 0).unwrap().get_text("kind"),
        Some("Removed")
    );
    // Out-of-Sandbox Store in `ending` (`docs` is not in `sandbox.stores()`)
    // is ignored: a worker reply cannot release another Sandbox's Store.
    let unrelated = [Bound {
        path: "/w/docs".to_owned(),
        bound: Some(([8; 32], Branch::Named("app".to_owned(), "b1".to_owned()))),
    }];
    let ignored = end_reclaimed_handed(
        &f.home,
        &sandbox,
        SdkValue::map([
            ("kind", t("Unmounted")),
            (HANDED, handed_reclaimed("docs", &unrelated).unwrap()),
        ]),
    );
    assert!(ignored.get(HANDED).is_none());
    assert_eq!(
        intents(&f, 1).len(),
        1,
        "unrelated Store intent must stay untouched"
    );
    // Reclaiming a gone PostgreSQL daemon via a no-path `Host`
    // (`store_path: None`, `store_record: None`, `postgresql: None`) still
    // hands its bound intents back; missing login on the caller side strips
    // `ending` without refusing the unmount.
    let pg_run = f.held[0].run.parent().unwrap().join("pg");
    std::fs::create_dir_all(&pg_run).unwrap();
    let pg_daemon = discovery::daemon_dir(&f.folder, "pg");
    disk::private_dir(&pg_daemon).unwrap();
    write_record(
        &pg_daemon.join("record.json"),
        &local(&f.given, &pg_run, Some((ended(), 9)))
            .of_store("pg", 4)
            .to_record(),
    )
    .unwrap();
    let pg_point = f.folder.join("workspaces").join("pg");
    std::fs::create_dir_all(&pg_point).unwrap();
    let ws_id = hex(&[99; 32]);
    WorkspaceRecord::mounted(
        ws_id.clone(),
        None,
        ("app", "pg"),
        ("b1", pg_point.to_str().unwrap()),
        1,
    )
    .write(&f.folder.join("workspace").join(format!("{ws_id}.json")))
    .unwrap();
    let mut pg_host = local_host(&f.home, HOST_ENVIRONMENT).unwrap();
    pg_host.store = "pg".to_owned();
    pg_host.store_path = None;
    pg_host.store_record = None;
    pg_host.postgresql = None;
    let handed = serve::reclaim_daemon_handed(&pg_host, "pg").unwrap();
    assert_eq!(handed.len(), 1);
    let ending = handed_reclaimed("pg", &handed).expect("handed list");
    let stripped = end_reclaimed_handed(
        &f.home,
        &sandbox,
        SdkValue::map([("kind", t("Unmounted")), (HANDED, ending)]),
    );
    assert_eq!(stripped.get_text("kind"), Some("Unmounted"));
    assert!(stripped.get(HANDED).is_none());
}

/// What a mount that was `refused` or answered hands back: it closed the dead
/// daemon of `shop` for its name.
fn handing(refused: bool) -> Outcome {
    let handed = [Bound {
        path: "/w/shop".to_owned(),
        bound: Some(([7; 32], Branch::Named("app".to_owned(), "b1".to_owned()))),
    }];
    let value = SdkValue::map([
        ("kind", t("Mounted")),
        (HANDED, handed_reclaimed("shop", &handed).unwrap()),
    ]);
    match refused {
        false => Ok(value),
        true => Err(layerfs_protocol::sdk::SdkRefusal {
            code: "Capacity".to_owned(),
            message: "full".to_owned(),
            detail: value,
        }),
    }
}

/// A mount that freed its name from another Store's dead daemon ends what
/// that daemon left in its Store, on the caller's side, whether the mount was
/// then answered or refused, and neither shows it.
#[test]
fn a_mount_ends_the_handed_intents_of_the_daemon_it_closed() {
    fn answered(_: Host, _: Call) -> Outcome {
        handing(false)
    }
    fn refused(_: Host, _: Call) -> Outcome {
        handing(true)
    }
    for (tag, side) in [
        ("mount-answered", answered as fn(Host, Call) -> Outcome),
        ("mount-refused", refused),
    ] {
        let f = placed(tag, HOST_ENVIRONMENT);
        let record = SandboxRecord::read(&f.home, HOST_ENVIRONMENT).unwrap();
        assert_eq!(intents(&f, 0).len(), 1);
        let answer = with_build(&f.home, &record.unwrap(), a_mount(), side);
        let shown = match (answer, tag) {
            (Ok(value), "mount-answered") => value,
            (Err(refusal), "mount-refused") if refusal.code == "Capacity" => refusal.detail,
            (other, _) => panic!("{tag}: {other:?}"),
        };
        assert_eq!(shown.get_text("kind"), Some("Mounted"), "{tag}");
        assert!(shown.get(HANDED).is_none(), "{tag}: {shown:?}");
        assert!(intents(&f, 0).is_empty(), "{tag}: its mount intent stays");
        assert_eq!(intents(&f, 1).len(), 1, "{tag}: another Store's ended");
    }
}

/// The other Store's server takes the login and says nothing more: a mount
/// that hands back three of its Workspaces asks it once and is answered at that
/// one ask's limit.
#[test]
fn a_mount_waits_once_for_the_silent_server_of_the_daemon_it_closed() {
    use std::io::{Read, Write};
    fn side(_: Host, _: Call) -> Outcome {
        let handed = [7, 8, 9].map(|id| Bound {
            path: "/w/pg".to_owned(),
            bound: Some(([id; 32], Branch::Named("app".to_owned(), "b1".to_owned()))),
        });
        let handed = handed_reclaimed("pg", &handed).unwrap();
        Ok(SdkValue::map([("kind", t("Mounted")), (HANDED, handed)]))
    }
    let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = server.local_addr().unwrap().port();
    let (login, logins) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for mut client in server.incoming().flatten() {
            let _ = client.read(&mut [0; 1024]);
            // `AuthenticationOk`, `ReadyForQuery`
            let _ = client.write_all(b"R\0\0\0\x08\0\0\0\0Z\0\0\0\x05I");
            let _ = login.send(client);
        }
    });
    let home = std::env::temp_dir().join(format!("lfs-silent-pg-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    disk::private_dir(&home).unwrap();
    disk::ensure(&home).unwrap();
    MachineRecord::built_in(HOST_MACHINE, "home-id")
        .write(&home)
        .unwrap();
    let url = format!("postgresql://127.0.0.1:{port}/db?connect_timeout=1&sslmode=disable");
    StoreRecord::connected("pg", &url, "a", "layerfs", "on")
        .with("binding", SdkValue::Bytes(vec![7; 32]))
        .with("cursor", SdkValue::Bytes(vec![9; 32]))
        .write(&home)
        .unwrap();
    layerfs_store::backend::postgresql::login::save(&home, "pg", "pw").unwrap();
    std::env::set_var("LAYERFS_TEST_LOGIN_CHECK_MS", "200");
    let asked = std::time::Instant::now();
    let answer = with_build(&home, &serving(&["pg"]), a_mount(), side).unwrap();
    // 1 s to dial and 0.2 s to answer, once
    assert!(
        asked.elapsed() < Duration::from_secs(5),
        "{:?}",
        asked.elapsed()
    );
    assert_eq!(answer.get_text("kind"), Some("Mounted"));
    assert!(answer.get(HANDED).is_none(), "{answer:?}");
    assert_eq!(logins.try_iter().count(), 1, "the server is asked once");
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn reclaimed_idle_and_dead_daemons_end_only_their_retired_intents() {
    for (tag, sandbox, matches) in [
        ("held-idle", HOST_ENVIRONMENT, true),
        ("held-crash", "s1", true),
        ("held-other", "s1", false),
    ] {
        let f = placed(tag, sandbox);
        let instance = [41u8; 32];
        layerfs_home::secret::keys::save_daemon_keys(
            &discovery::daemon_dir(&f.folder, "shop"),
            &SdkValue::map([("instance", SdkValue::Bytes(instance.to_vec()))]),
        )
        .unwrap();
        let json = f
            .folder
            .join("workspace")
            .join(format!("{}.json", hex(&[7; 32])));
        let receipt = json.with_extension("unmount");
        let binding = disk::read_record(&json).unwrap().unwrap();
        let recorded = if matches { instance } else { [42; 32] };
        layerfs_store::data::project::record::discovery::save(
            &receipt,
            SdkValue::map([
                ("v", SdkValue::Int(1)),
                ("state", t("Unmounted")),
                ("path", t(f.held[0].point.to_str().unwrap())),
                ("binding", binding),
                ("instance", t(&hex(&recorded))),
                ("controlCleanup", SdkValue::Bool(false)),
                ("answer", SdkValue::map([("cleanup", t("Held"))])),
            ]),
        )
        .unwrap();
        std::fs::remove_file(json).unwrap();
        // The old kernel path has been reused. Never add this receipt's
        // path to the list of mounts to clear.
        let marker = f.held[0].point.join("replacement");
        std::fs::write(&marker, b"kept").unwrap();
        assert_eq!(intents(&f, 0).len(), 1);
        serve::reclaim_daemon(&f.held[0].host, "shop").unwrap();
        assert_eq!(receipt.exists(), !matches);
        assert_eq!(intents(&f, 0).is_empty(), matches);
        assert_eq!(intents(&f, 1).len(), 1);
        assert_eq!(std::fs::read(marker).unwrap(), b"kept");
    }
}
