//! Remedy proofs (layerfs-project#227 §2.4, §8.1, D6): each remedy in
//! `doctor::remedy::PROOFS` is proven here by its named test, which reaches
//! the finding, runs the remedy's steps as an SDK calls them, and sees the
//! node `ok`. A remedy without its proof is never emitted
//! (`Remedy::proven`). Needs a filesystem that carries a sqlite Store (the
//! privileged Linux container's ext4 `/tmp`) and an isolated PostgreSQL
//! database for the shared Store proof. Missing prerequisites fail the proof.
#[cfg(target_os = "linux")]
#[path = "../support/postgres_url.rs"]
mod postgres_url;
use crate::store_holders;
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
    use layerfs_protocol::sdk::SdkValue;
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

    // Count actual statements, not elapsed time. With no mounts, the old
    // repair preview queried every Branch and read its project separately.
    let discovery_work = || {
        use layerfs_store::admin::maintenance::repair_mount_holders::preview_mounts;
        use layerfs_store::backend::postgresql::diagnostic::catalog_before;
        use std::time::{Duration, Instant};

        let (record, _) = store_holders::opened(&home.root, "s");
        let store = catalog_before(&record, Instant::now() + Duration::from_secs(5)).unwrap();
        let before = store.diagnostics().unwrap();
        let page = preview_mounts(&store, 64).unwrap();
        assert_eq!(page.get("items"), Some(&SdkValue::List(Vec::new())));
        let after = store.diagnostics().unwrap();
        assert!(after.statements > before.statements);
        after.statements - before.statements
    };
    let one = discovery_work();
    for i in 0..16 {
        use layerfs_store::data::branch::{fork, BranchFork};
        fork(
            &home.root,
            &mut Events::new(&mut |_| {}),
            &BranchFork {
                project: "s/app".to_owned(),
                name: format!("empty-{i}"),
                ..BranchFork::default()
            },
        )
        .unwrap();
    }
    assert_eq!(discovery_work(), one);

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

    // Retained releases must not take room in the live page. Exactly 64
    // mounts are still judged. The next one makes the answer incomplete.
    for op in 1..=64 {
        hold(&home.root, "s", op, ("sb", "dev"), &generation);
    }
    let full = probe(&home.root, Kind::Store, "s");
    assert_eq!(full.check, Some("store.mount_holders"), "{full:?}");
    assert_ne!(full.status, Status::NotChecked, "{full:?}");
    hold(&home.root, "s", 65, ("sb", "dev"), &generation);
    let over = probe(&home.root, Kind::Store, "s");
    assert_eq!(over.status, Status::NotChecked, "{over:?}");
    assert_eq!(
        over.reason,
        Some(layerfs_inspect::doctor::verdict::Reason::Incomplete)
    );
}
