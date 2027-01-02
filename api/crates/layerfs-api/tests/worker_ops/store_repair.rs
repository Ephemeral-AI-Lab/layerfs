//! Exact holder repair and historical audit pages through a worker.
use crate::worker_store;

use layerfs_history::records::{GcIntent, GcIntentKind, GcScopeKind};
use layerfs_history::{HistoryName, NamedSnapshot, PlaceAuthority};
use layerfs_home::names::StoreName;
use layerfs_machine::route;
use layerfs_protocol::sdk::hex;
use layerfs_protocol::sdk::SdkValue;
use layerfs_store::admin::open::args::OpenArgs;
use layerfs_store::admin::open::service::with_service;
use layerfs_store::admin::record::store::StoreRecord;
use layerfs_store::admin::with_users::RepairRequest;
use layerfs_store::data::branch::branch_named;
use layerfs_store::data::project::init::sqlite::{add_project, ProjectAdd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT: AtomicU64 = AtomicU64::new(0);

/// A fresh folder to initialize the project from, on the test's own disk so
/// the kernel guard admits its Store.
fn source(tag: &str) -> PathBuf {
    let directory = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "layerfs-repair-worker-src-{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(directory.join("a.txt"), b"a\n").unwrap();
    directory
}

fn mount(stack: &[u8], branch: &[u8], op: u8) -> GcIntent {
    GcIntent::shared(
        [op; 16],
        GcIntentKind::Mount,
        GcScopeKind::Branch,
        branch.to_vec(),
    )
    .in_project(stack.to_vec())
    .named(Some("app"), Some("main"))
}

/// A project `app` in Store `shop` and two mount intents at its `main`:
/// `0x21` with owner and place evidence (live), `0x31` with none (legacy).
fn seed(home: &Path) {
    let shop = StoreName::parse("shop").unwrap();
    add_project(&ProjectAdd {
        home: home.to_path_buf(),
        store: shop,
        name: "app".to_owned(),
        source: source("seed"),
        timeout_ms: Some(60_000),
        store_record: None,
    })
    .unwrap();
    let record = StoreRecord::read(home, "shop").unwrap().unwrap();
    let open = OpenArgs::of_record(home, "shop", &record).unwrap();
    let branch = branch_named(&open, "app", "main").expect("the main Branch");
    // `main` is the project's line, not a Branch the public by-name rule
    // names (spec 4.4), yet `add_project` records a Branch `main` for the
    // stack and the operator repair route resolves the mount scope by that
    // name. Hold the lookup to the recorded row: a listing that drops main's
    // id fails here, beside the mount scope it would otherwise register at,
    // instead of at the first repair.
    let recorded = with_service(&open, |service| {
        let project = HistoryName::new("app").unwrap();
        let main = HistoryName::new("main").unwrap();
        Ok(
            match service
                .store
                .published(|history| history.branch_snapshot_named(&project, &main))
                .unwrap()
            {
                NamedSnapshot::Found(snapshot) => snapshot.branch.id,
                other => panic!("no recorded main Branch: {other:?}"),
            },
        )
    })
    .unwrap();
    assert_eq!(
        branch, recorded,
        "branch.list names the main Branch add_project recorded"
    );
    let stack = with_service(&open, |service| {
        Ok(layerfs_store_service::lookup::project(&service.store, "app")?.id)
    })
    .unwrap();
    let live = mount(stack.as_slice(), branch.as_slice(), 0x21)
        .placed(Some([0x22; 32]), Some("box"), Some("box"))
        .owned(Some("pid:1@0"), Some("boot:1"))
        .authorized(PlaceAuthority {
            machine_incarnation: Some("worker:1".to_owned()),
            sandbox_generation: Some("generation:1".to_owned()),
        });
    let legacy = mount(stack.as_slice(), branch.as_slice(), 0x31);
    with_service(&open, |service| {
        service.store.history().gc_register(&live).unwrap();
        service.store.history().gc_register(&legacy).unwrap();
        Ok(())
    })
    .unwrap();
}

fn serve(listener: std::net::TcpListener, root: PathBuf) {
    std::thread::spawn(move || {
        layerfs_api::worker::serve::serve(listener, worker_store::SECRET.to_owned(), root)
    });
}

fn request(action: &str, op: Option<u8>, legacy: bool) -> RepairRequest {
    RepairRequest {
        project: "shop/app".to_owned(),
        branch: "main".to_owned(),
        action: action.to_owned(),
        op: op.map(|op| hex(&[op; 16])),
        legacy,
        force: false,
        expect_dead: action == "drop",
        operator: None,
        limit: None,
        cursor: None,
    }
}

fn repair(placed: &worker_store::Placed, action: &str, op: Option<u8>, legacy: bool) -> SdkValue {
    layerfs_store::admin::with_users::repair(&placed.home, &request(action, op, legacy))
        .unwrap_or_else(|refusal| panic!("{action}: {refusal:?}"))
}

fn holders(value: &SdkValue) -> &[SdkValue] {
    match value.get("items") {
        Some(SdkValue::List(holders)) => holders,
        other => panic!("no holder list: {other:?}"),
    }
}

/// The worker's read-only diagnostic: `store.diagnose`, with the typed
/// `store.mount_holders` event it forwards from the machine.
fn diagnostic_holders(placed: &worker_store::Placed) -> Vec<SdkValue> {
    let record = StoreRecord::read(&placed.home, "shop").unwrap().unwrap();
    let bytes = |key: &str| match record.field(key) {
        Some(SdkValue::Bytes(bytes)) => SdkValue::Bytes(bytes.clone()),
        _ => panic!("the record holds {key} bytes"),
    };
    let value = route::call(
        &placed.endpoint,
        "store.diagnose",
        SdkValue::map([
            ("store", SdkValue::text("shop")),
            ("binding", bytes("binding")),
            ("cursor", bytes("cursor")),
            ("cut", SdkValue::text("schema")),
        ]),
        &mut |_event| {},
    )
    .expect("the worker diagnostics run");
    match value.get("mount_holders") {
        Some(SdkValue::List(holders)) => holders.clone(),
        other => panic!("no typed mount holders: {other:?}"),
    }
}

#[test]
fn repair_previews_and_drops_through_the_worker() {
    let placed = worker_store::placed_seeded("repair", seed, serve);

    // The typed read-only view over the live worker path: owner, place and
    // state, and it settles nothing.
    let diagnosed = diagnostic_holders(&placed);
    assert_eq!(diagnosed.len(), 2, "{diagnosed:?}");
    let live = diagnosed
        .iter()
        .find(|row| row.get_text("operation") == Some("21".repeat(16).as_str()))
        .expect("the live holder");
    assert_eq!(live.get_text("owner_runtime"), Some("pid:1@0"));
    assert_eq!(live.get_text("machine_incarnation"), Some("worker:1"));
    assert_eq!(live.get_text("state"), Some("live"));

    // Preview over the worker answers the typed view and writes nothing.
    let preview = repair(&placed, "preview", None, false);
    assert_eq!(preview.get_text("action"), Some("preview"), "{preview:?}");
    let audit = repair(&placed, "audit", None, false);
    assert!(
        matches!(audit.get("items"), Some(SdkValue::List(rows)) if rows.is_empty()),
        "preview wrote a row: {audit:?}"
    );
    let rows = holders(&preview);
    assert_eq!(rows.len(), 2);
    let live = rows
        .iter()
        .find(|row| row.get_text("operation") == Some("21".repeat(16).as_str()))
        .expect("the live holder");
    assert_eq!(live.get_text("status"), Some("live"));
    // nothing proves its owner gone: it still looks live, so not safe
    assert_eq!(live.get_text("liveness"), Some("live"));
    assert_eq!(live.get("safe"), Some(&SdkValue::Bool(false)));
    assert_eq!(live.get_text("sandbox"), Some("box"));
    assert_eq!(live.get_text("machine_incarnation"), Some("worker:1"));
    assert_eq!(live.get_text("sandbox_generation"), Some("generation:1"));
    assert_eq!(live.get("legacy"), Some(&SdkValue::Bool(false)));
    let legacy = rows
        .iter()
        .find(|row| row.get_text("operation") == Some("31".repeat(16).as_str()))
        .expect("the legacy holder");
    assert_eq!(legacy.get("legacy"), Some(&SdkValue::Bool(true)));

    for action in ["settle", "settle_legacy", "release"] {
        let error = layerfs_store::admin::with_users::repair(
            &placed.home,
            &request(action, Some(0x21), false),
        )
        .unwrap_err();
        assert_eq!(error.code, "InvalidInput");
    }
    let forced = RepairRequest {
        force: true,
        expect_dead: false,
        ..request("drop", Some(0x21), false)
    };
    let result = layerfs_store::admin::with_users::repair(&placed.home, &forced).unwrap();
    assert_eq!(result.get_text("status"), Some("released"));
    assert_eq!(holders(&repair(&placed, "preview", None, false)).len(), 1);
    assert!(holders(&repair(&placed, "audit", None, false)).is_empty());
    placed.remove();
}

/// The worker judges with the view this home sends, not its own: once the
/// host home records the tombstone of the live holder's Sandbox generation
/// (and no Sandbox record of that name), the worker's preview calls the
/// holder dead. A checked drop succeeds, and the old audit still pages.
#[test]
fn the_worker_judges_with_the_sent_view_and_pages_the_audit_by_key() {
    let placed = worker_store::placed_seeded(
        "repair-view",
        |home| {
            seed(home);
            let record = StoreRecord::read(home, "shop").unwrap().unwrap();
            let open = OpenArgs::of_record(home, "shop", &record).unwrap();
            let branch = branch_named(&open, "app", "main").unwrap();
            seed_audit(&open, "app", branch.as_slice());
        },
        serve,
    );
    let liveness = |placed: &worker_store::Placed| {
        let preview = repair(placed, "preview", None, false);
        let row = holders(&preview)
            .iter()
            .find(|row| row.get_text("operation") == Some("21".repeat(16).as_str()))
            .expect("the placed holder")
            .clone();
        (
            row.get_text("liveness").map(str::to_owned),
            row.get("safe").cloned(),
        )
    };
    assert_eq!(
        liveness(&placed),
        (Some("live".to_owned()), Some(SdkValue::Bool(false)))
    );
    let refused =
        layerfs_store::admin::with_users::repair(&placed.home, &request("drop", Some(0x21), false))
            .unwrap_err();
    assert_eq!(refused.code, "Conflict", "{refused:?}");

    // The host home now holds the tombstone of generation `generation:1` of
    // Sandbox `box` on machine `box`, and no Sandbox record: dead.
    let retired = layerfs_home::disk::paths::sandbox_retired_dir(&placed.home, "box");
    std::fs::create_dir_all(&retired).unwrap();
    layerfs_home::disk::write_record(
        &retired.join("box.json"),
        &SdkValue::map([("generation", SdkValue::text("generation:1"))]),
    )
    .unwrap();
    assert_eq!(
        liveness(&placed),
        (Some("dead".to_owned()), Some(SdkValue::Bool(true)))
    );
    assert_eq!(
        repair(&placed, "drop", Some(0x21), false).get_text("status"),
        Some("released")
    );

    // Two retained rows, one a page: the cursor names the first row's
    // place, the second page holds the other row and ends.
    let page = |cursor: Option<String>| {
        let request = RepairRequest {
            limit: Some(1),
            cursor,
            ..request("audit", None, false)
        };
        layerfs_store::admin::with_users::repair(&placed.home, &request)
    };
    let first = page(None).expect("the first audit page");
    let cursor = first
        .get_text("next_cursor")
        .map(str::to_owned)
        .unwrap_or_else(|| panic!("a next page: {first:?}"));
    let second = page(Some(cursor)).expect("the second audit page");
    let op = |page: &SdkValue| match page.get("items") {
        Some(SdkValue::List(rows)) if rows.len() == 1 => {
            rows[0].get_text("operation").map(str::to_owned)
        }
        other => panic!("one row: {other:?}"),
    };
    let mut ops = vec![op(&first), op(&second)];
    ops.sort();
    assert_eq!(
        ops,
        vec![Some("51".repeat(16)), Some("52".repeat(16))],
        "each row once"
    );
    assert_eq!(second.get("next_cursor"), Some(&SdkValue::Null));

    // A cursor this call made, around a place it cannot read.
    let filters = [
        ("project", SdkValue::text("shop/app")),
        ("branch", SdkValue::text("main")),
        ("action", SdkValue::text("audit")),
    ];
    for place in [
        SdkValue::text("nope"),
        SdkValue::text("12:abcd"),
        SdkValue::Int(1),
    ] {
        let made = layerfs_home::reply::cursor::make("store.repair_mount_holders", place, &filters);
        let refused = page(Some(made)).unwrap_err();
        assert_eq!(refused.code, "InvalidInput", "{refused:?}");
    }
    placed.remove();
}

fn seed_audit(open: &OpenArgs, project: &str, branch: &[u8]) {
    let db = rusqlite::Connection::open(open.store_path().unwrap()).unwrap();
    for n in [0x51u8, 0x52] {
        db.execute("INSERT INTO gc_intent(op_id,kind,scope_kind,scope_id,project,branch,state,uncertain,evidence,updated_ms)
          VALUES (?1,'mount','branch',?2,?3,'main','done',0,'action=release;operator=alice',?4)",
          rusqlite::params![[n;16].as_slice(),branch,project,n]).unwrap();
    }
}

#[test]
fn a_lost_drop_reply_names_the_branch_and_exact_op() {
    let placed = worker_store::placed_seeded("lost-drop", seed, |listener, _| {
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            route::read_frame_within(&mut stream, route::MAX_HELLO)
                .unwrap()
                .unwrap();
            let ready = route::Hello {
                protocol: Some(route::PROTOCOL),
                bundle: None,
            };
            route::write_frame(&mut stream, &ready.to_frame()).unwrap();
            let frame = route::read_frame(&mut stream).unwrap().unwrap();
            assert_eq!(frame.get_text("op"), Some("store.repair"));
            // The worker read the mutation. Lose the answer.
        });
    });
    let drop = request("drop", Some(0x21), false);
    let error = layerfs_store::admin::with_users::repair(&placed.home, &drop).unwrap_err();
    assert_eq!(error.code, "Unknown", "{error:?}");
    assert_eq!(error.detail.get_text("op"), drop.op.as_deref());
    let entity = error.detail.get("entity").unwrap();
    assert_eq!(entity.get_text("kind"), Some("branch"));
    assert_eq!(entity.get_text("name"), Some("main"));
    placed.remove();
}
