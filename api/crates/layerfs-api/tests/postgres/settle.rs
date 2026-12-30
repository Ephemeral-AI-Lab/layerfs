//! PostgreSQL forward settlement for interrupted `project.init`, R4 read-only preservation,
//! missing-`main` forward-forking, absent-stack cleanup, and same-folder convergence (#225 Step 7).
use super::connect::{call, ok, t, tempdir};
use crate::postgres_url::TestPostgres;
use layerfs_api::home::{self, paths, write_record};
use layerfs_content::filesystem::{profile_id, scope_for_seed};
use layerfs_content::ObjectId;
use layerfs_history::{HistoryName, LayerStackId, NamedSnapshot, StackInitialization};
use layerfs_home::record::intent::{Op, FIELD};
use layerfs_protocol::sdk::{unhex, SdkValue};
use layerfs_store::admin::open::args::OpenArgs;
use layerfs_store::admin::open::service::with_service;
use layerfs_store::admin::record::store::StoreRecord;
use layerfs_store::data::project::record::project::ProjectRecord;
use postgres::{Config, NoTls};
use std::path::Path;
use std::time::Duration;

struct DbGuard {
    admin: Config,
    database: String,
}

impl Drop for DbGuard {
    fn drop(&mut self) {
        if let Ok(mut client) = self.admin.connect(NoTls) {
            let _ = client.batch_execute(&format!(
                "DROP DATABASE IF EXISTS {} WITH (FORCE)",
                self.database
            ));
        }
    }
}

fn root_of_hex(root_hex: &str) -> ObjectId {
    let bytes = unhex(root_hex).expect("hex root id");
    ObjectId::from_bytes(&bytes).expect("32-byte object id")
}

fn dead_init_op(args: SdkValue) -> SdkValue {
    let op = Op::begin("project.init", "install", args)
        .expect("begin op")
        .as_uncertain();
    home::with_field(op.to_record().clone(), "owner", SdkValue::Null)
}

fn write_torn_init(home: &Path, store: &str, project: &str, folder: &Path) {
    let dir = paths::project_dir(home, store, project);
    home::private_dir(&dir).unwrap();
    let rec = SdkValue::map([
        ("name", t(project)),
        (
            FIELD,
            dead_init_op(SdkValue::map([(
                "folder",
                t(&folder.display().to_string()),
            )])),
        ),
    ]);
    write_record(&paths::project_record(home, store, project), &rec).unwrap();
}

#[test]
fn postgresql_torn_init_reads_do_not_settle_and_writes_forward_fork_or_remove() {
    let Some(base_url) = std::env::var("LAYERFS_TEST_POSTGRES_URL")
        .ok()
        .or_else(|| std::env::var("LAYERFS_TEST_PG_URL").ok())
    else {
        eprintln!("NOT_RUN: LAYERFS_TEST_POSTGRES_URL / LAYERFS_TEST_PG_URL unset");
        return;
    };
    let given_password = std::env::var("LAYERFS_TEST_POSTGRES_PASSWORD")
        .ok()
        .or_else(|| std::env::var("LAYERFS_TEST_PG_PASSWORD").ok());
    let mut admin_config: Config = base_url.parse().expect("valid PostgreSQL URL");
    // LAYERFS_TEST_PG_URL names its user but no password: it comes apart.
    // A password given apart wins over one in the URL, for the admin
    // connection as for the Store's login below
    if let Some(password) = &given_password {
        admin_config.password(password);
    }
    let database = format!("lfs_pg_settle_{}", std::process::id());
    let mut admin = admin_config.connect(NoTls).unwrap();
    let _ = admin.batch_execute(&format!("DROP DATABASE IF EXISTS {database} WITH (FORCE)"));
    admin
        .batch_execute(&format!("CREATE DATABASE {database}"))
        .unwrap();
    let _db_guard = DbGuard {
        admin: admin_config,
        database: database.clone(),
    };

    let pg = TestPostgres::with_database(&base_url, &database);
    let password = given_password.unwrap_or_else(|| pg.password.clone());

    let mut home = tempdir("pg-settle");
    home::open(&home).unwrap();
    let _ = &mut home;

    ok(
        &home,
        "store.connect",
        &[
            ("store", t("pg")),
            ("url", t(&pg.address)),
            ("user", t(&pg.user)),
            ("password", t(&password)),
        ],
    );

    let seed_dir = tempdir("pg-settle-seed");
    std::fs::write(seed_dir.join("seed.txt"), b"seed\n").unwrap();
    let seeded = ok(
        &home,
        "project.init",
        &[
            ("project", t("pg/seed")),
            ("folder", t(&seed_dir.display().to_string())),
            ("detail", SdkValue::Bool(true)),
        ],
    );
    let empty_root = root_of_hex(seeded.get_text("root").expect("seed root"));

    use layerfs_store::data::project::record::{
        intent,
        settle::{settle_project, SettleOutcome},
    };
    let seed = ProjectRecord::read(&home, "pg", "seed").unwrap().unwrap();
    let reserved = LayerStackId::from_authority([65; 16]);
    for (name, stack) in [
        ("uninstalled", reserved),
        ("seed", reserved),
        ("seed", seed.stack_id().unwrap()),
    ] {
        intent::remove_entry(&home, "pg", name).unwrap();
        let args = SdkValue::map([("folder", t(&seed_dir.display().to_string()))]);
        let claim = intent::claim_with(&home, "pg", name, "check", args).unwrap();
        let pin = intent::install(&home, "pg", name, &claim, Some(stack)).unwrap();
        claim.end_in_process();
        let result = settle_project(&home, "pg", name);
        if name == "uninstalled" {
            assert_eq!(result.unwrap(), SettleOutcome::RemovedEntry);
        } else if stack == reserved {
            assert_eq!(result.unwrap_err().code, "Conflict");
            assert_eq!(
                ProjectRecord::read(&home, "pg", name)
                    .unwrap()
                    .unwrap()
                    .to_record(),
                pin.to_record()
            );
            Op::clear_ended_in_process(claim.id());
        } else {
            assert_eq!(
                result.unwrap(),
                SettleOutcome::Settled { forked_main: false }
            );
        }
    }

    let store_record = StoreRecord::of(&home, "pg").unwrap();
    let open = OpenArgs::of_record(&home, "pg", &store_record).unwrap();
    let stack_id = LayerStackId::from_authority([9u8; 16]);
    let torn_name = HistoryName::new("torn").unwrap();
    let main_name = HistoryName::new("main").unwrap();
    with_service(&open, |service| {
        service
            .store
            .history()
            .initialize_layerstack(&StackInitialization {
                stack: stack_id,
                name: torn_name.clone(),
                scope: scope_for_seed([9u8; 32]).object(),
                profile: profile_id(),
                genesis_root: empty_root,
                logical: 0,
            })
            .unwrap();
        Ok(())
    })
    .unwrap();
    layerfs_api::close_idle(Duration::ZERO);

    let torn_dir = tempdir("pg-settle-torn");
    std::fs::write(torn_dir.join("a.txt"), b"a\n").unwrap();
    write_torn_init(&home, "pg", "torn", &torn_dir);

    // R4: reads leave `op` and no `main`.
    let got = ok(&home, "project.get", &[("project", t("pg/torn"))]);
    assert_eq!(got.get_text("state"), Some("broken"), "{got:?}");
    assert_eq!(got.get_text("reason"), Some("unresolved"), "{got:?}");
    assert!(ProjectRecord::read(&home, "pg", "torn")
        .unwrap()
        .unwrap()
        .op()
        .is_some());
    let has_main = with_service(&open, |service| {
        let res = service
            .store
            .published(|h| h.branch_snapshot_named(&torn_name, &main_name))
            .unwrap();
        Ok(matches!(res, NamedSnapshot::Found(_)))
    })
    .unwrap();
    assert!(!has_main, "read must not fork main on PG");

    // Re-running `project.init` with same folder settles forward (`main` forked + record written) and converges `unchanged: true`.
    let converged = ok(
        &home,
        "project.init",
        &[
            ("project", t("pg/torn")),
            ("folder", t(&torn_dir.display().to_string())),
            ("detail", SdkValue::Bool(true)),
        ],
    );
    assert_eq!(
        converged.get("unchanged"),
        Some(&SdkValue::Bool(true)),
        "{converged:?}"
    );
    assert_eq!(
        converged.get_text("outcome"),
        Some("unchanged"),
        "{converged:?}"
    );
    let rec = ProjectRecord::read(&home, "pg", "torn").unwrap().unwrap();
    assert!(rec.op().is_none());
    assert!(rec.field("stack").is_some());

    // Different folder refuses `Exists`.
    let other_dir = tempdir("pg-settle-other");
    std::fs::write(other_dir.join("o.txt"), b"o\n").unwrap();
    assert_eq!(
        call(
            &home,
            "project.init",
            &[
                ("project", t("pg/torn")),
                ("folder", t(&other_dir.display().to_string())),
            ],
        )
        .unwrap_err()
        .0,
        "Exists"
    );

    // Absent stack with dead `init` op -> write removes dead entry and creates cleanly.
    let ghost_dir = tempdir("pg-settle-ghost");
    std::fs::write(ghost_dir.join("g.txt"), b"g\n").unwrap();
    write_torn_init(&home, "pg", "ghost", &ghost_dir);
    let created = ok(
        &home,
        "project.init",
        &[
            ("project", t("pg/ghost")),
            ("folder", t(&ghost_dir.display().to_string())),
            ("detail", SdkValue::Bool(true)),
        ],
    );
    assert_eq!(created.get_text("outcome"), Some("created"), "{created:?}");

    layerfs_api::close_idle(Duration::ZERO);
    for d in [&home, &seed_dir, &torn_dir, &other_dir, &ghost_dir] {
        let _ = std::fs::remove_dir_all(d);
    }
}
