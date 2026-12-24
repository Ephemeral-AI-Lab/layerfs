//! Remedy proofs (layerfs-project#227 §2.4, §8.1, D6): each remedy in
//! `doctor::remedy::PROOFS` is proven here by its named test, which reaches
//! the finding, runs the remedy's steps as an SDK calls them, and sees the
//! node `ok`. A remedy without its proof is never emitted
//! (`Remedy::proven`). Needs a filesystem that carries a sqlite Store (the
//! privileged Linux container's ext4 `/tmp`) and an isolated PostgreSQL
//! database for the shared Store proof. Missing prerequisites fail the proof.
#![cfg(any(target_os = "linux", target_os = "macos"))]
#[cfg(target_os = "linux")]
#[path = "../support/postgres_url.rs"]
mod postgres_url;
#[path = "../support/store_holders.rs"]
mod store_holders;
use layerfs_inspect::doctor::probe::store::mount_holders::REMEDY;
use layerfs_inspect::doctor::verdict::{Status, Verdict};
use layerfs_inspect::node::kind::Kind;
use store_holders::{
    hold, machine, native_store, probe, remove_sandbox, run_step, sandbox, try_step, Home,
};

/// `store.mount_holders.settle_release` (Ephemeral-AI-Lab/layerfs#748): a
/// Sandbox a `machine stop` closed by its records left its mount admission;
/// `store repair-mount-holders <store>/<project> <branch> settle --op <op>`
/// then `release` end it, and the Store's holders are `ok`.
#[test]
fn store_mount_holders_settle_release() {
    let home = Home::new("proof-748");
    assert!(native_store(&home.root, "s"), "the remedy proof requires a supported SQLite Store filesystem; run it in the privileged lane");
    let generation = home.generation(300);
    machine(&home.root, "dev", "stopped");
    sandbox(&home.root, "sb", "dev", &generation, true);
    hold(&home.root, "s", 0x77, ("sb", "dev"), &generation);
    remove_sandbox(&home.root, "sb");

    let found = probe(&home.root, Kind::Store, "s");
    assert_eq!(found.status, Status::Error, "{found:?}");
    assert_eq!(found.check, Some("store.mount_holders"));
    let remedy = found.remedy.expect("the remedy");
    assert_eq!(remedy.id, REMEDY);
    let [settle, release] = remedy.steps.as_slice() else {
        panic!("expected settle and release: {remedy:?}");
    };
    let tombstone = layerfs_home::disk::paths::sandbox_tombstone(&home.root, "dev", "sb");
    let evidence = std::fs::read(&tombstone).unwrap();
    std::fs::remove_file(&tombstone).unwrap();
    let denied = try_step(&home.root, settle).unwrap_err();
    assert_eq!(denied.code, "Conflict", "{denied:?}");

    std::fs::write(&tombstone, &evidence).unwrap();
    assert_eq!(
        run_step(&home.root, settle).get_text("status"),
        Some("uncertain")
    );
    std::fs::remove_file(&tombstone).unwrap();
    let denied = try_step(&home.root, release).unwrap_err();
    assert_eq!(denied.code, "Conflict", "{denied:?}");

    std::fs::write(&tombstone, &evidence).unwrap();
    assert_eq!(
        run_step(&home.root, release).get_text("status"),
        Some("done")
    );

    assert_eq!(probe(&home.root, Kind::Store, "s"), Verdict::ok());
}

/// A shared Store treats retired place evidence as uncertain. The same
/// catalog preview proves a dead owner in this process's kernel and namespace.
#[cfg(target_os = "linux")]
#[test]
fn postgresql_mount_holder_preview_uses_local_owner_evidence() {
    use layerfs_home::names::{ProjectRef, StoreName};
    use layerfs_home::reply::events::Events;
    use layerfs_store::admin::with_users::{repair, RepairRequest};
    use layerfs_store::backend::postgresql::connect::{connect, StoreConnect};
    use layerfs_store::data::project::init::run::{init, ProjectInit};
    use std::os::unix::fs::MetadataExt;
    use store_holders::{hold_owned, holders, op_hex};

    let url = std::env::var("LAYERFS_TEST_POSTGRES_URL")
        .expect("the privileged remedy lane requires an isolated PostgreSQL database");
    // `store connect` takes a URL, its login given apart: libpq keywords
    // are read as the same URL
    let url = postgres_url::as_url(&url);
    let (scheme, rest) = url.split_once("://").expect("a PostgreSQL URL");
    let (login, address) = rest.rsplit_once('@').expect("a PostgreSQL URL with a role");
    let (role, password) = login.split_once(':').unwrap_or((login, "unused"));
    let password =
        std::env::var("LAYERFS_TEST_POSTGRES_PASSWORD").unwrap_or_else(|_| password.to_owned());
    let home = Home::new("proof-pg-748");
    connect(
        &home.root,
        &StoreConnect {
            store: StoreName::parse("s").unwrap(),
            url: format!("{scheme}://{address}"),
            user: Some(role.to_owned()),
            password: Some(password),
            synchronous_commit: None,
            dry_run: false,
        },
    )
    .expect("connect the fixture Store");
    let source = home.root.join("source");
    std::fs::create_dir(&source).unwrap();
    std::fs::write(source.join("file"), b"proof\n").unwrap();
    init(
        &home.root,
        &mut Events::new(&mut |_| {}),
        &ProjectInit {
            project: ProjectRef::parse("s/app").unwrap(),
            folder: source.to_str().unwrap().to_owned(),
            timeout: Some(30_000),
        },
    )
    .expect("initialize the fixture project");

    let generation = home.generation(300);
    machine(&home.root, "dev", "stopped");
    sandbox(&home.root, "sb", "dev", &generation, true);
    hold(&home.root, "s", 0x77, ("sb", "dev"), &generation);
    remove_sandbox(&home.root, "sb");

    let uncertain = probe(&home.root, Kind::Store, "s");
    assert_eq!(
        uncertain.check,
        Some("store.mount_holders"),
        "{uncertain:?}"
    );
    assert_eq!(
        holders(&uncertain)[0].get_text("liveness"),
        Some("uncertain")
    );
    assert!(uncertain.remedy.is_none());
    assert!(uncertain.no_fix_reason.is_some());
    // this home closed the Sandbox, so the message names the operator's
    // repair and what to know before it
    let message = uncertain.message.expect("the finding");
    assert!(message.contains("no other copy of this home"), "{message}");
    for action in ["settle", "release"] {
        let line = format!(
            "`layerfs store repair-mount-holders s/app main {action} --op {}`",
            op_hex(0x77)
        );
        assert!(message.contains(&line), "{message}");
    }

    // a holder newer than the tombstone may be active: no repair is named
    hold(&home.root, "s", 0x79, ("sb", "dev"), &home.generation(400));
    let newer = probe(&home.root, Kind::Store, "s");
    assert_eq!(holders(&newer).len(), 2, "{newer:?}");
    let message = newer.message.expect("the finding");
    assert!(!message.contains("repair-mount-holders"), "{message}");

    let mut request = RepairRequest {
        project: "s/app".to_owned(),
        branch: "main".to_owned(),
        action: "settle".to_owned(),
        op: Some(op_hex(0x77)),
        expect_dead: true,
        ..RepairRequest::default()
    };
    let refused = repair(&home.root, &request).unwrap_err();
    assert_eq!(refused.code, "Conflict", "{refused:?}");
    // the named repair needs no --force
    request.expect_dead = false;
    for op in [0x77, 0x79] {
        request.op = Some(op_hex(op));
        for action in ["settle", "release"] {
            request.action = action.to_owned();
            repair(&home.root, &request).unwrap();
        }
    }

    let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap();
    let boot = format!("boot:{}", boot.trim().replace('-', ""));
    let namespace = std::fs::metadata("/proc/self/ns/pid").unwrap().ino();
    let stat = std::fs::read_to_string("/proc/self/stat").unwrap();
    let fields = stat.rsplit_once(')').unwrap().1;
    let start: u64 = fields.split_whitespace().nth(19).unwrap().parse().unwrap();
    let before = start + 1;
    let runtime = format!("pid:{}@{before}@ns:{namespace}", std::process::id());
    hold_owned(
        &home.root,
        "s",
        0x78,
        ("sb", "dev"),
        &generation,
        Some((&runtime, &boot)),
    );
    let dead = probe(&home.root, Kind::Store, "s");
    assert_eq!(dead.check, Some("store.mount_holders"), "{dead:?}");
    assert_eq!(holders(&dead)[0].get_text("liveness"), Some("dead"));
    let remedy = dead
        .remedy
        .expect("the same remedy after a local owner proof");
    for step in &remedy.steps {
        run_step(&home.root, step);
    }
    assert_eq!(probe(&home.root, Kind::Store, "s"), Verdict::ok());
}

/// `daemon.answer.reclaim_workspaces`: a local daemon whose process is
/// confirmed dead leaves a recorded Workspace and its Store mount holder;
/// `sandbox doctor --full` emits `workspace.unmount --discard --force`, and
/// running that step leaves both the Sandbox and the Store `ok`.
#[test]
fn daemon_answer_reclaim_workspaces() {
    use layerfs_home::disk::{self, paths, write_record};
    use layerfs_inspect::doctor::probe::daemon::{ANSWER, RECLAIM_WORKSPACES};
    use layerfs_inspect::doctor::remedy::Safety;
    #[cfg(feature = "machine")]
    use layerfs_inspect::doctor::{probe::Options, walk};
    #[cfg(feature = "machine")]
    use layerfs_inspect::node::kind::Id;
    use layerfs_os::process::LocalProcess;
    use layerfs_protocol::duplex;
    use layerfs_protocol::sdk::SdkValue;
    use layerfs_sandbox::record::{discovery, DaemonRecord, Local, WorkspaceRecord};

    let home = Home::new("proof-dead-daemon");
    assert!(
        native_store(&home.root, "s"),
        "the remedy proof requires a supported SQLite Store filesystem"
    );
    let mut child = std::process::Command::new("/bin/sleep")
        .arg("30")
        .spawn()
        .unwrap();
    let dead = LocalProcess::observe(child.id()).unwrap();
    child.kill().unwrap();
    child.wait().unwrap();

    let host = layerfs_sandbox::lifecycle::force_remove::local_host(&home.root, "sb").unwrap();
    let given = layerfs_sandbox::lifecycle::serve::sandbox_name(host.deploy(), "sb").unwrap();
    let env = paths::run_root(&home.root).join(&given);
    std::fs::create_dir_all(env.join("daemon").join("s")).unwrap();
    let make_local = |dir: &std::path::Path, proc: Option<LocalProcess>| {
        DaemonRecord::local(Local {
            platform: "mac".to_owned(),
            name: given.clone(),
            container: "cd".repeat(32),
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
    let generation = home.generation(400);
    write_record(
        &paths::sandbox_record(&home.root, "sb"),
        &SdkValue::map([
            ("layout", SdkValue::Int(4)),
            ("name", SdkValue::text("sb")),
            ("machine", SdkValue::text(layerfs_home::names::HOST_MACHINE)),
            ("id", SdkValue::text("sb")),
            ("generation", SdkValue::text(&generation)),
            ("environment", make_local(&env, None).to_record()),
            (
                "daemons",
                SdkValue::List(vec![SdkValue::map([
                    ("store", SdkValue::text("s")),
                    ("state", SdkValue::text("started")),
                ])]),
            ),
        ]),
    )
    .unwrap();
    let folder = paths::sandbox_dir(&home.root, "sb");
    let daemon_dir = discovery::daemon_dir(&folder, "s");
    disk::private_dir(daemon_dir.parent().unwrap()).unwrap();
    disk::private_dir(&daemon_dir).unwrap();
    write_record(
        &daemon_dir.join("record.json"),
        &make_local(&env.join("daemon").join("s"), Some(dead))
            .of_store("s", 4)
            .to_record(),
    )
    .unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    drop(listener);
    write_record(
        &daemon_dir.join("control.json"),
        &SdkValue::map([
            ("endpoint", SdkValue::text(&address)),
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
    let ws_id = format!("{:02x}", 0x7a).repeat(32);
    WorkspaceRecord::mounted(
        ws_id.clone(),
        Some("b1"),
        ("app", "s"),
        ("main", ws_point.to_str().unwrap()),
        1,
    )
    .write(&ws_dir.join(format!("{ws_id}.json")))
    .unwrap();
    hold(
        &home.root,
        "s",
        0x7a,
        ("sb", layerfs_home::names::HOST_MACHINE),
        &generation,
    );

    let daemon = probe(&home.root, Kind::Daemon, "sb/s");
    assert_eq!(daemon.status, Status::Error, "{daemon:?}");
    assert_eq!(daemon.check, Some(ANSWER));
    let remedy = daemon.remedy.as_ref().expect("remedy");
    assert_eq!(remedy.id, RECLAIM_WORKSPACES);
    assert_eq!(remedy.safety(), Safety::Destructive);
    assert!(remedy.impact.contains("uncommitted"), "{}", remedy.impact);
    let [step] = remedy.steps.as_slice() else {
        panic!("expected one unmount step: {remedy:?}");
    };
    assert_eq!(step.call, "workspace.unmount");
    assert_eq!(step.args.get_text("workspace"), Some("sb:b1"));
    assert_eq!(step.args.get("discard"), Some(&SdkValue::Bool(true)));
    assert_eq!(step.args.get("force"), Some(&SdkValue::Bool(true)));

    // Execute the dead-daemon reclamation that `workspace.unmount` dispatches to.
    let host = host.select("s", "app").unwrap();
    layerfs_sandbox::lifecycle::serve::reclaim_daemon(&host, "s").unwrap();
    layerfs_store::admin::open::close::close_idle(std::time::Duration::ZERO);

    assert_eq!(probe(&home.root, Kind::Sandbox, "sb"), Verdict::ok());
    assert!(
        layerfs_sandbox::record::SandboxRecord::read(&home.root, "sb")
            .unwrap()
            .unwrap()
            .stores()
            .is_empty()
    );
    assert_eq!(probe(&home.root, Kind::Store, "s"), Verdict::ok());

    #[cfg(feature = "machine")]
    {
        let mut sink = |_| {};
        let mut events = layerfs_home::reply::events::Events::new(&mut sink);
        let options = Options {
            full: true,
            ..Options::default()
        };
        let after = walk::run(
            &home.root,
            &Id::new(Kind::Sandbox, "sb"),
            &options,
            &mut events,
        )
        .expect("sandbox doctor after");
        assert_eq!(after.root.verdict, Verdict::ok());
        assert!(after.root.children.is_empty(), "{after:?}");
    }
}
