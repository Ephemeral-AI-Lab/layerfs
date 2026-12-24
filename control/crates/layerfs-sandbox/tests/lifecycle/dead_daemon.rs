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
            ("layout", SdkValue::Int(4)),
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
            host: Host {
                store: store.to_owned(),
                store_path: open.store_path.clone(),
                store_record: Some(record),
                ..local_host(&home, sandbox).unwrap()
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
    let cross = Host {
        others: vec![("docs".to_owned(), docs_record, None)],
        ..f.held[0].host.clone()
    };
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
    let sandbox = SandboxRecord::from_record(
        HOST_ENVIRONMENT,
        SdkValue::map([
            ("layout", SdkValue::Int(4)),
            ("name", t(HOST_ENVIRONMENT)),
            ("id", t(HOST_ENVIRONMENT)),
            ("machine", t(HOST_MACHINE)),
            (
                "daemons",
                SdkValue::List(vec![
                    SdkValue::map([("store", t("shop")), ("state", t("started"))]),
                    SdkValue::map([("store", t("pg")), ("state", t("started"))]),
                ]),
            ),
        ]),
    );
    let build = f.home.join("build");
    std::fs::create_dir_all(build.join("bin")).unwrap();
    std::os::unix::fs::symlink("/bin/sh", build.join("bin").join("layerfs-daemon")).unwrap();
    let prev_build = std::env::var_os("LAYERFS_BUILD");
    std::env::set_var("LAYERFS_BUILD", &build);
    let mut emit = |_| {};
    let mut events = Events::new(&mut emit);
    let answer = on_machine(
        &f.home,
        &mut events,
        &sandbox,
        Call::Unmount {
            path: Some("/w/shop".to_owned()),
            discard: Some(false),
            force: Some(false),
        },
        unmount_without_pg_url,
    );
    match prev_build {
        Some(value) => std::env::set_var("LAYERFS_BUILD", value),
        None => std::env::remove_var("LAYERFS_BUILD"),
    }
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
    // Reclaiming a gone PostgreSQL daemon via a forwarded no-path `Host`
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
    let pg_host = Host {
        store: "pg".to_owned(),
        store_path: None,
        store_record: None,
        postgresql: None,
        ..local_host(&f.home, HOST_ENVIRONMENT).unwrap()
    };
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
fn reclaim_daemon_clears_records_updates_sandbox_record_and_ends_store_holders() {
    use layerfs_sandbox::record::SandboxRecord;
    let home = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(format!("lfs-dead-reclaim-{}", std::process::id()));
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
        let daemon = local(&given, &env.join("daemon").join(store), Some((ended(), 9)));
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
    layerfs_sandbox::lifecycle::serve::reclaim_daemon(&host, "demo").unwrap();

    assert!(!p1.exists() && !ws1.exists());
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
        &local(&given, &env.join("daemon").join("demo"), Some((ended(), 9)))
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
        &local(&given, &foreign, Some((ended(), 9)))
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
fn close_foreign_daemon_run_root_refusal_keeps_holder_and_mount_point() {
    let (home, host, point, ws_file) = foreign_run_root_fixture("close-unmount", "fbox2", 0x72);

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
        &local(&given, &alpha_run, Some((ended(), 9)))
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
