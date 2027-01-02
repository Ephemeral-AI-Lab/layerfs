//! Checked PostgreSQL operator repair with no new audit rows.
//!
//! Needs a writable PostgreSQL server: set `LAYERFS_TEST_POSTGRES_URL` to a
//! libpq connection string or URL. The test creates and drops its own
//! database, because the Store uses the one `layerfs` schema. Without the
//! variable it reports NOT_RUN.
use layerfs_history::records::{GcIntent, GcIntentKind, GcScopeKind};
use layerfs_history::{HistoryCatalogConfig, PlaceAuthority};
use layerfs_home::disk;
use layerfs_home::names::ProjectRef;
use layerfs_persistence::{PostgresHandles, PostgresSelection};
use layerfs_protocol::sdk::SdkValue;
use layerfs_storage::StoragePolicy;
use layerfs_store::admin::maintenance::repair_mount_holders::{repair_at, Repair};
use layerfs_store::admin::open::args::OpenArgs;
use layerfs_store::admin::open::service::with_service;
use layerfs_store::admin::record::store::StoreRecord;
use layerfs_store::data::branch::branch_named;
use layerfs_store::data::project::init::run::{init, ProjectInit};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::server::{self, database_url};

const BINDING: &[u8] = b"repair-postgresql";

static NEXT: AtomicU64 = AtomicU64::new(0);

fn url() -> Option<String> {
    let url = std::env::var("LAYERFS_TEST_POSTGRES_URL").ok();
    if url.is_none() {
        eprintln!("NOT_RUN: LAYERFS_TEST_POSTGRES_URL is unset");
    }
    url
}

fn tempdir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "layerfs-repair-pg-{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    dir
}

/// A folder to initialize the project from.
fn folder(tag: &str) -> PathBuf {
    let dir = tempdir(&format!("folder-{tag}"));
    std::fs::write(dir.join("a.txt"), b"a\n").unwrap();
    dir
}

/// One disposable database: the Store uses the fixed `layerfs` schema, so a
/// test run needs a database nothing else uses.
struct Database {
    source: String,
    name: String,
}

impl Database {
    fn create(source: &str) -> Self {
        let name = format!(
            "lfs_repair_pg_{}_{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let mut admin = postgres::Client::connect(source, postgres::NoTls).unwrap();
        admin
            .batch_execute(&format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)"))
            .unwrap();
        admin
            .batch_execute(&format!("CREATE DATABASE {name}"))
            .unwrap();
        Self {
            source: source.to_owned(),
            name,
        }
    }

    fn url(&self) -> String {
        database_url(&self.source, &self.name)
    }
}

impl Drop for Database {
    fn drop(&mut self) {
        if let Ok(mut admin) = postgres::Client::connect(&self.source, postgres::NoTls) {
            let _ = admin.batch_execute(&format!(
                "DROP DATABASE IF EXISTS {} WITH (FORCE)",
                self.name
            ));
        }
    }
}

fn mount(branch: &[u8], stack: &[u8], op: u8) -> GcIntent {
    GcIntent::shared(
        [op; 16],
        GcIntentKind::Mount,
        GcScopeKind::Branch,
        branch.to_vec(),
    )
    .in_project(stack.to_vec())
    .named(Some("app"), Some("main"))
}

fn holders(value: &SdkValue) -> &[SdkValue] {
    match value.get("items") {
        Some(SdkValue::List(rows)) => rows,
        other => panic!("no holder list: {other:?}"),
    }
}

/// A PostgreSQL Store `pgs` in a fresh database and home, with project
/// `app` initialized on it, and its `main` Branch and project ids.
fn initialized(
    source: &str,
) -> (
    Database,
    PathBuf,
    OpenArgs,
    layerfs_history::BranchId,
    layerfs_history::LayerStackId,
) {
    let database = Database::create(source);
    let url = database.url();
    // The Store schema the PostgreSQL engine writes, with this test's own
    // catalog identity.
    let setup = PostgresHandles::create(
        &PostgresSelection::new(&url, "layerfs"),
        StoragePolicy::frozen_default(),
        &HistoryCatalogConfig {
            binding_key: BINDING.to_vec(),
            cursor_key: [71; 32],
            incarnation: 7,
        },
    )
    .unwrap();
    drop(setup);

    let home = tempdir("home");
    disk::ensure(&home).unwrap();
    // `store.connect`'s record shape, which `project.init` dials with: the
    // address alone and the user in the record (the URL after its user
    // part), the password saved under the Store's name (a trust-auth server
    // takes any password)
    let login = server::login(&url);
    layerfs_store::backend::postgresql::login::save(&home, "pgs", &login.password).unwrap();
    let record = StoreRecord::connected("pgs", &login.address, &login.user, "layerfs", "local")
        .with("binding", SdkValue::Bytes(BINDING.to_vec()))
        .with("cursor", SdkValue::Bytes(vec![71; 32]));
    record.write(&home).unwrap();
    let mut sink = |_| {};
    let mut events = layerfs_home::reply::events::Events::new(&mut sink);
    init(
        &home,
        &mut events,
        &ProjectInit {
            project: ProjectRef::parse("pgs/app").unwrap(),
            folder: folder("app").display().to_string(),
            timeout: Some(60_000),
        },
    )
    .expect("project.init on the PostgreSQL Store");
    let record = StoreRecord::read(&home, "pgs").unwrap().unwrap();
    let open = OpenArgs::of_record(&home, "pgs", &record).unwrap();
    let branch = branch_named(&open, "app", "main").unwrap();
    let stack = with_service(&open, |service| {
        Ok(layerfs_store_service::lookup::project(&service.store, "app")?.id)
    })
    .unwrap();

    (database, home, open, branch, stack)
}

#[test]
fn operator_repair_round_trips_on_postgresql() {
    let Some(source) = url() else {
        return;
    };
    let (_database, home, open, branch, stack) = initialized(&source);

    let live = mount(branch.as_slice(), stack.as_slice(), 0x21)
        .placed(Some([0x22; 32]), Some("sandbox"), Some("box"))
        .owned(Some("pid:1@0"), Some("boot:1"))
        .authorized(PlaceAuthority {
            machine_incarnation: Some("worker:1".to_owned()),
            sandbox_generation: Some("generation:1".to_owned()),
        });
    let legacy = mount(branch.as_slice(), stack.as_slice(), 0x31);
    with_service(&open, |service| {
        service.store.history().gc_register(&live).unwrap();
        service.store.history().gc_register(&legacy).unwrap();
        Ok(())
    })
    .unwrap();

    let repair = |action: &str, op: Option<u8>, force: bool| {
        repair_at(
            &open,
            &Repair {
                project: "app".to_owned(),
                branch: "main".to_owned(),
                action: action.to_owned(),
                op: op.map(|op| [op; 16]),
                force,
                expect_dead: action == "drop" && !force,
                limit: 100,
                ..Repair::default()
            },
        )
    };
    let preview = repair("preview", None, false).expect("preview");
    let rows = holders(&preview);
    assert_eq!(rows.len(), 2, "{rows:?}");
    let row = rows
        .iter()
        .find(|row| row.get_text("operation") == Some("21".repeat(16).as_str()))
        .expect("the live holder");
    assert_eq!(row.get_text("status"), Some("live"));
    // a shared Store proves no owner gone from here: it still looks live
    assert_eq!(row.get_text("liveness"), Some("live"));
    assert_eq!(row.get("safe"), Some(&SdkValue::Bool(false)));
    assert_eq!(row.get_text("machine_incarnation"), Some("worker:1"));
    assert_eq!(row.get_text("sandbox_generation"), Some("generation:1"));
    assert_eq!(row.get("legacy"), Some(&SdkValue::Bool(false)));

    for action in ["settle", "release", "settle_legacy"] {
        assert_eq!(
            repair(action, Some(0x21), false).unwrap_err().code,
            "InvalidInput"
        );
    }
    // Close the admitting session. A keyless label still requires operator proof.
    layerfs_store::admin::open::close::close_idle(std::time::Duration::ZERO);
    assert_eq!(
        repair("drop", Some(0x21), false).unwrap_err().code,
        "Conflict"
    );
    assert_eq!(repair("drop", Some(0x31), true).unwrap_err().code, "Busy");
    assert_eq!(
        repair("drop", Some(0x21), true).unwrap().get_text("status"),
        Some("released")
    );
    assert_eq!(
        repair("drop", Some(0x21), true).unwrap_err().code,
        "NotFound"
    );
    assert_eq!(holders(&repair("preview", None, false).unwrap()).len(), 1);
    assert!(holders(&repair("audit", None, false).unwrap()).is_empty());
    let _ = std::fs::remove_dir_all(&home);
}

/// #776 G1: a merge's project-scope intent left by an owner this process
/// cannot judge (another PID namespace or host; a shared Store never proves
/// it gone) holds removals and compactions of the project; a mount no longer
/// conflicts with it. Only an explicit operator drop can clear it.
#[test]
fn an_orphaned_operation_row_is_repaired_on_postgresql() {
    let Some(source) = url() else {
        return;
    };
    let (_database, home, open, branch, stack) = initialized(&source);
    let merge = GcIntent::shared(
        [0x41; 16],
        GcIntentKind::Merge,
        GcScopeKind::Project,
        stack.as_slice().to_vec(),
    )
    .in_project(stack.as_slice().to_vec())
    .named(Some("app"), None)
    .owned(Some("pid:1@1@ns:4000000000"), Some("boot:1:op:41"));
    with_service(&open, |service| {
        service.store.history().gc_register(&merge).unwrap();
        Ok(())
    })
    .unwrap();
    let repair = |action: &str, op: Option<u8>, force: bool| {
        repair_at(
            &open,
            &Repair {
                project: "app".to_owned(),
                branch: "main".to_owned(),
                action: action.to_owned(),
                op: op.map(|op| [op; 16]),
                force,
                expect_dead: action == "drop" && !force,
                limit: 100,
                ..Repair::default()
            },
        )
    };
    let preview = repair("preview", None, false).expect("preview");
    let rows = holders(&preview);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(
        rows[0].get_text("operation"),
        Some("41".repeat(16).as_str())
    );
    assert_eq!(rows[0].get_text("kind"), Some("merge"));
    assert_eq!(rows[0].get_text("liveness"), Some("live"));
    assert_eq!(rows[0].get("legacy"), Some(&SdkValue::Bool(false)));
    layerfs_store::admin::open::close::close_idle(std::time::Duration::ZERO);
    assert_eq!(
        repair("drop", Some(0x41), false).unwrap_err().code,
        "Conflict"
    );
    repair("drop", Some(0x41), true).expect("abandoned merge");
    assert!(holders(&repair("preview", None, false).unwrap()).is_empty());

    let mounted = mount(branch.as_slice(), stack.as_slice(), 0x43);
    with_service(&open, |service| {
        service.store.history().gc_register(&mounted).unwrap();
        service.store.history().gc_release(&mounted.op_id).unwrap();
        Ok(())
    })
    .unwrap();
    let _ = std::fs::remove_dir_all(&home);
}

/// What a closed daemon left is ended on the caller's one bounded session:
/// each named row and no other, and a Branch that is gone stops nothing.
#[test]
fn handed_mounts_end_in_time_on_postgresql() {
    use layerfs_history::{BranchId, ForkRequest, ForkSource, HistoryName};
    use layerfs_store::admin::route::mount_intents::discard_in_time;
    let Some(source) = url() else {
        return;
    };
    let (_database, home, open, _, stack) = initialized(&source);
    let branch = BranchId::from_authority([3; 16]);
    with_service(&open, |service| {
        let history = service.store.history();
        let head = layerfs_store_service::lookup::project(&service.store, "app")?.head_layer;
        let fork = ForkRequest {
            stack,
            branch,
            name: HistoryName::new("b1").unwrap(),
            source: ForkSource::Layer(head),
        };
        history.fork(&fork).unwrap();
        for op in [0x41, 0x42, 0x43] {
            let held = mount(branch.as_slice(), stack.as_slice(), op);
            let held = held.placed(Some([op; 32]), Some("sandbox"), Some("box"));
            history.gc_register(&held).unwrap();
        }
        Ok(())
    })
    .unwrap();
    let handed = [(0x41, "b1"), (0x42, "gone"), (0x43, "b1")];
    let handed = handed.map(|(id, branch)| ([id; 32], "app", branch));
    discard_in_time(&open, handed.into_iter()).unwrap();
    let left = with_service(&open, |service| {
        let history = service.store.history();
        Ok(history
            .gc_intents(GcScopeKind::Branch, branch.as_slice())
            .unwrap())
    })
    .unwrap();
    let left: Vec<_> = left.iter().map(|intent| intent.workspace).collect();
    assert_eq!(left, [Some([0x42; 32])]);
    std::fs::remove_dir_all(home).unwrap();
}
