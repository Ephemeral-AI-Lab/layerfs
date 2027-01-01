//! Forward settlement for interrupted `project.init`, idempotent convergence,
//! worker pre-creation removal, and `init_staged` leftovers (#225 Step 7).
use super::worker::{
    call, home_with_box, init_args, move_store_file, place_store, serve, t, tempdir,
};
use layerfs_api::home::{self, paths, write_record};
use layerfs_content::filesystem::{profile_id, scope_for_seed};
use layerfs_content::ObjectId;
use layerfs_history::{HistoryName, LayerStackId, NamedSnapshot, StackInitialization};
use layerfs_home::record::intent::{Op, FIELD};
use layerfs_protocol::sdk::{unhex, SdkValue};
use layerfs_store::admin::open::args::OpenArgs;
use layerfs_store::admin::open::service::with_service;
use layerfs_store::admin::record::settle::{leftovers, Kind};
use layerfs_store::admin::record::store::StoreRecord;
use layerfs_store::data::project::record::project::ProjectRecord;
use layerfs_store::data::project::record::restored::complete;
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

fn ok(home: &Path, name: &str, args: SdkValue) -> SdkValue {
    call(home, name, args, &mut |_| {}).unwrap_or_else(|e| panic!("{name}: {e:?}"))
}

fn ok_pairs(home: &Path, name: &str, pairs: &[(&str, SdkValue)]) -> SdkValue {
    let args = SdkValue::Map(
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), v.clone()))
            .collect(),
    );
    ok(home, name, args)
}

fn call_pairs(
    home: &Path,
    name: &str,
    pairs: &[(&str, SdkValue)],
) -> Result<SdkValue, (String, String)> {
    let args = SdkValue::Map(
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), v.clone()))
            .collect(),
    );
    call(home, name, args, &mut |_| {})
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

fn write_torn_init_record(home: &Path, store: &str, project: &str, args: SdkValue) {
    let dir = paths::project_dir(home, store, project);
    home::private_dir(&dir).unwrap();
    let rec = SdkValue::map([("name", t(project)), (FIELD, dead_init_op(args))]);
    write_record(&paths::project_record(home, store, project), &rec).unwrap();
}

fn create_stack_without_main(
    open: &OpenArgs,
    project: &str,
    root: ObjectId,
    seed: [u8; 16],
) -> LayerStackId {
    let stack_id = LayerStackId::from_authority(seed);
    let name = HistoryName::new(project).expect("valid history name");
    let mut scope_seed = [0u8; 32];
    scope_seed[..16].copy_from_slice(&seed);
    with_service(open, |service| {
        service
            .store
            .history()
            .initialize_layerstack(&StackInitialization {
                stack: stack_id,
                name,
                scope: scope_for_seed(scope_seed).object(),
                profile: profile_id(),
                genesis_root: root,
                logical: 0,
            })
            .expect("initialize_layerstack");
        Ok(())
    })
    .expect("with_service initialize_layerstack");
    layerfs_api::close_idle(Duration::ZERO);
    stack_id
}

fn has_main_branch(open: &OpenArgs, project: &str) -> bool {
    let p_name = HistoryName::new(project).unwrap();
    let main_name = HistoryName::new("main").unwrap();
    let found = with_service(open, |service| {
        let res = service
            .store
            .published(|h| h.branch_snapshot_named(&p_name, &main_name))
            .expect("branch_snapshot_named");
        Ok(matches!(res, NamedSnapshot::Found(_)))
    })
    .unwrap();
    layerfs_api::close_idle(Duration::ZERO);
    found
}

fn setup_local_home(tag: &str) -> (PathBuf, PathBuf, ObjectId) {
    let home = tempdir(&format!("{tag}-home"));
    std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
    home::open(&home).unwrap();
    ok_pairs(&home, "store.create", &[("name", t("shop"))]);
    let seed_dir = tempdir(&format!("{tag}-seed"));
    std::fs::write(seed_dir.join("seed.txt"), b"seed\n").unwrap();
    let seeded = ok(&home, "project.init", init_args("shop/seed", &seed_dir));
    let root = root_of_hex(seeded.get_text("root").expect("seed root"));
    layerfs_api::close_idle(Duration::ZERO);
    (home, seed_dir, root)
}

#[test]
fn incomplete_and_interrupted_entries_recover_the_same_published_stack() {
    use layerfs_store::data::project::record::settle::{settle_project, SettleOutcome};
    let (home, folder, _) = setup_local_home("repair-published");
    let seed = ProjectRecord::read(&home, "shop", "seed").unwrap().unwrap();
    let stack = seed.stack_id().expect("published Stack");
    let incomplete = ProjectRecord::found(
        "shop",
        "seed",
        t(&layerfs_protocol::sdk::hex(stack.as_slice())),
    );
    assert_eq!(incomplete.stack_id(), Some(stack));
    assert!(!complete(&incomplete));
    let dead = incomplete.clone().with(FIELD, dead_init_op(SdkValue::Null));
    for record in [incomplete, dead] {
        record.write(&home).unwrap();
        assert_eq!(
            settle_project(&home, "shop", "seed").unwrap(),
            SettleOutcome::Settled { forked_main: false }
        );
        let repaired = ProjectRecord::read(&home, "shop", "seed").unwrap().unwrap();
        assert_eq!(repaired.stack_id(), seed.stack_id());
        assert!(repaired.op().is_none());
        assert!(complete(&repaired));
        assert_eq!(
            settle_project(&home, "shop", "seed").unwrap(),
            SettleOutcome::Unchanged
        );
    }
    layerfs_api::close_idle(Duration::ZERO);
    std::fs::remove_dir_all(home).unwrap();
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn a_local_install_claim_only_recovers_its_own_stack() {
    use layerfs_store::data::project::record::settle::{settle_project, SettleOutcome};
    let (home, folder, _) = setup_local_home("local-install-claim");
    let seed = ProjectRecord::read(&home, "shop", "seed").unwrap().unwrap();
    let stack = seed.stack_id().unwrap();
    let pin = |name: &str, id: LayerStackId| {
        let args = SdkValue::map([("folder", t("/src"))]);
        write_torn_init_record(&home, "shop", name, args);
        ProjectRecord::read(&home, "shop", name)
            .unwrap()
            .unwrap()
            .with("stack", t(&layerfs_protocol::sdk::hex(id.as_slice())))
            .write(&home)
            .unwrap();
    };
    pin("seed", stack);
    assert_eq!(
        settle_project(&home, "shop", "seed").unwrap(),
        SettleOutcome::Settled { forked_main: false }
    );
    let repaired = ProjectRecord::read(&home, "shop", "seed").unwrap().unwrap();
    assert!(complete(&repaired));
    assert_eq!(repaired.stack_id(), Some(stack));
    assert!(repaired.op().is_none());

    let other = LayerStackId::from_authority([77; 16]);
    pin("absent", other);
    assert_eq!(
        settle_project(&home, "shop", "absent").unwrap(),
        SettleOutcome::RemovedEntry
    );
    pin("seed", other);
    assert_eq!(
        settle_project(&home, "shop", "seed").unwrap_err().code,
        "Conflict"
    );
    let result = call_pairs(&home, "project.delete", &[("project", t("shop/seed"))]);
    assert_eq!(result.unwrap_err().0, "Unresolved");
    assert!(has_main_branch(
        &OpenArgs::of_record(&home, "shop", &StoreRecord::of(&home, "shop").unwrap()).unwrap(),
        "seed"
    ));
    std::fs::remove_dir_all(home).unwrap();
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn unidentified_init_cannot_authorize_a_different_stack() {
    let (home, folder, _) = setup_local_home("unidentified-delete");
    write_torn_init_record(&home, "shop", "seed", SdkValue::Null);
    let result = call_pairs(&home, "project.delete", &[("project", t("shop/seed"))]);
    assert_eq!(result.unwrap_err().0, "Unresolved");
    assert!(paths::project_record(&home, "shop", "seed").is_file());
    std::fs::remove_dir_all(home).unwrap();
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn interrupted_check_cannot_claim_another_homes_project_or_fork_its_main() {
    use layerfs_store::data::project::record::intent;
    use layerfs_store::data::project::record::settle::{settle_project, SettleOutcome};

    let (home, seed_dir, root) = setup_local_home("interrupted-check");
    let store = StoreRecord::of(&home, "shop").unwrap();
    let open = OpenArgs::of_record(&home, "shop", &store).unwrap();
    let folder = tempdir("interrupted-check-other");
    std::fs::write(folder.join("other.txt"), b"other").unwrap();
    let interrupted = |name| {
        let args = SdkValue::map([("folder", t(&folder.display().to_string()))]);
        intent::claim_with(&home, "shop", name, "check", args)
            .unwrap()
            .end_in_process();
    };

    // A published project with no local index belongs to another home.
    intent::remove_entry(&home, "shop", "seed").unwrap();
    interrupted("seed");
    // Rebuilding manifests must not bypass the same provenance check.
    let left = layerfs_store::data::project::record::restored::complete_existing(
        &home,
        "shop",
        &store,
        &paths::store_file(&home, "shop"),
    );
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].0, "seed");
    assert!(ProjectRecord::read(&home, "shop", "seed")
        .unwrap()
        .unwrap()
        .op()
        .is_some());
    let refused = call(
        &home,
        "project.init",
        init_args("shop/seed", &folder),
        &mut |_| {},
    )
    .unwrap_err();
    assert_eq!(refused.0, "Exists", "{refused:?}");
    assert!(!paths::project_record(&home, "shop", "seed").exists());
    assert!(has_main_branch(&open, "seed"));

    interrupted("torn");
    create_stack_without_main(&open, "torn", root, [68; 16]);
    assert_eq!(
        settle_project(&home, "shop", "torn").unwrap(),
        SettleOutcome::RemovedEntry
    );
    assert!(!has_main_branch(&open, "torn"));
    for dir in [home, seed_dir, folder] {
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn a_damaged_stack_pin_never_becomes_a_legacy_fork() {
    use layerfs_store::data::project::record::settle::settle_project;
    let (home, folder, root) = setup_local_home("damaged-pin");
    let store = StoreRecord::of(&home, "shop").unwrap();
    let open = OpenArgs::of_record(&home, "shop", &store).unwrap();
    create_stack_without_main(&open, "torn", root, [67; 16]);
    for name in ["torn", "seed", "absent"] {
        write_torn_init_record(&home, "shop", name, SdkValue::Null);
        let record = ProjectRecord::read(&home, "shop", name)
            .unwrap()
            .unwrap()
            .with("stack", t("broken"));
        record.write(&home).unwrap();
        let path = paths::project_record(&home, "shop", name);
        let before = std::fs::read(&path).unwrap();
        assert_eq!(
            settle_project(&home, "shop", name).unwrap_err().code,
            "Conflict"
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }
    assert!(!has_main_branch(&open, "torn"));
    assert!(has_main_branch(&open, "seed"));
    std::fs::remove_dir_all(home).unwrap();
    std::fs::remove_dir_all(folder).unwrap();
}

#[test]
fn reused_name_never_converges_or_repairs_the_replacement() {
    let (home, folder, root) = setup_local_home("stale-init");
    let store = StoreRecord::of(&home, "shop").unwrap();
    let open = OpenArgs::of_record(&home, "shop", &store).unwrap();
    let seed = ProjectRecord::read(&home, "shop", "seed").unwrap().unwrap();
    let record = paths::project_record(&home, "shop", "seed");
    let stale = ProjectRecord::found(
        "shop",
        "seed",
        t(&layerfs_protocol::sdk::hex(
            LayerStackId::from_authority([99; 16]).as_slice(),
        )),
    )
    .with("folder", t(&folder.display().to_string()));
    stale.write(&home).unwrap();
    let before = std::fs::read(&record).unwrap();
    let error = call(
        &home,
        "project.init",
        init_args("shop/seed", &folder),
        &mut |_| {},
    )
    .unwrap_err();
    assert_eq!(error.0, "Exists", "{error:?}");
    assert_eq!(std::fs::read(&record).unwrap(), before);

    // A complete index for another Stack cannot authorize a legacy fork.
    create_stack_without_main(&open, "other", root, [17; 16]);
    home::private_dir(&paths::project_dir(&home, "shop", "other")).unwrap();
    write_record(
        &paths::project_record(&home, "shop", "other"),
        &home::with_field(seed.to_record().clone(), "name", t("other")),
    )
    .unwrap();
    let error = call(
        &home,
        "project.init",
        init_args("shop/other", &folder),
        &mut |_| {},
    )
    .unwrap_err();
    assert_eq!(error.0, "Exists", "{error:?}");
    assert!(!has_main_branch(&open, "other"));
    let _ = std::fs::remove_dir_all(home);
    let _ = std::fs::remove_dir_all(folder);
}

#[test]
fn local_sqlite_reads_never_settle_while_writes_forward_fork_and_converge() {
    let (home, seed_dir, empty_root) = setup_local_home("local-settle");
    let store_record = StoreRecord::of(&home, "shop").unwrap();
    let open = OpenArgs::of_record(&home, "shop", &store_record).unwrap();

    // Case 1: Store holds stack without `main` + dead `project.init` op.
    let api_dir = tempdir("local-settle-api");
    std::fs::write(api_dir.join("a.txt"), b"a\n").unwrap();
    let stack_id = create_stack_without_main(&open, "api", empty_root, [1u8; 16]);
    write_torn_init_record(
        &home,
        "shop",
        "api",
        SdkValue::map([("folder", t(&api_dir.display().to_string()))]),
    );

    // R4: read calls must not settle or fork `main`.
    let got = ok_pairs(&home, "project.get", &[("project", t("shop/api"))]);
    assert_eq!(got.get_text("state"), Some("broken"), "{got:?}");
    assert_eq!(got.get_text("reason"), Some("unresolved"), "{got:?}");
    let listed = ok_pairs(&home, "project.list", &[("store", t("shop"))]);
    assert!(listed.get("items").is_some(), "{listed:?}");
    let export_dir = tempdir("local-settle-export").join("out");
    let _ = call_pairs(
        &home,
        "project.export",
        &[
            ("project", t("shop/api")),
            ("destination", t(&export_dir.display().to_string())),
        ],
    );
    let _ = call_pairs(&home, "branch.list", &[("project", t("shop/api"))]);
    let _ = ok_pairs(&home, "store.doctor", &[("store", t("shop"))]);
    let _ = ok_pairs(&home, "project.doctor", &[("project", t("shop/api"))]);
    assert!(
        ProjectRecord::read(&home, "shop", "api")
            .unwrap()
            .unwrap()
            .op()
            .is_some(),
        "reads must leave dead init op intact"
    );
    assert!(!has_main_branch(&open, "api"), "reads must not fork main");

    // Write call (`branch.fork`) settles forward: forks `main`, completes record, drops `op`.
    let forked = ok_pairs(
        &home,
        "branch.fork",
        &[("project", t("shop/api")), ("name", t("feat"))],
    );
    assert!(forked.get_text("commit").is_some(), "{forked:?}");
    assert!(has_main_branch(&open, "api"), "write forked missing main");
    let rec = ProjectRecord::read(&home, "shop", "api").unwrap().unwrap();
    assert!(rec.op().is_none(), "settled record cleared op");
    assert!(complete(&rec), "settled record has manifest and installed");

    // R2+R6: re-running `project.init` with same folder converges to `unchanged: true`;
    // different folder or retired stack refuses `Exists`.
    let same = ok(&home, "project.init", init_args("shop/api", &api_dir));
    assert_eq!(
        same.get("unchanged"),
        Some(&SdkValue::Bool(true)),
        "{same:?}"
    );
    assert_eq!(same.get_text("outcome"), Some("unchanged"), "{same:?}");

    let other_dir = tempdir("local-settle-other");
    std::fs::write(other_dir.join("other.txt"), b"x\n").unwrap();
    let diff = call(
        &home,
        "project.init",
        init_args("shop/api", &other_dir),
        &mut |_| {},
    )
    .unwrap_err();
    assert_eq!(diff.0, "Exists", "{diff:?}");

    // Delete stack in Store behind home's back -> retired/deleted project still refuses `Exists`.
    with_service(&open, |service| {
        service
            .store
            .history()
            .mark_stack_deleted(stack_id, 1_000)
            .unwrap();
        Ok(())
    })
    .unwrap();
    layerfs_api::close_idle(Duration::ZERO);
    let retired = call(
        &home,
        "project.init",
        init_args("shop/api", &api_dir),
        &mut |_| {},
    )
    .unwrap_err();
    assert_eq!(retired.0, "Exists", "{retired:?}");

    // Case 2: Store holds NO stack + dead `project.init` op -> reads keep entry, write removes it.
    let ghost_dir = tempdir("local-settle-ghost");
    std::fs::write(ghost_dir.join("g.txt"), b"g\n").unwrap();
    write_torn_init_record(
        &home,
        "shop",
        "ghost",
        SdkValue::map([("folder", t(&ghost_dir.display().to_string()))]),
    );
    let _ = ok_pairs(&home, "project.get", &[("project", t("shop/ghost"))]);
    assert!(paths::project_dir(&home, "shop", "ghost").exists());
    // `project.init` cleans the dead absent-stack entry and initializes cleanly.
    let created = ok(&home, "project.init", init_args("shop/ghost", &ghost_dir));
    assert_eq!(created.get_text("outcome"), Some("created"), "{created:?}");

    for d in [
        &home,
        &seed_dir,
        &api_dir,
        &other_dir,
        &ghost_dir,
        export_dir.parent().unwrap(),
    ] {
        let _ = std::fs::remove_dir_all(d);
    }
}

#[test]
fn review_517_before_install_cannot_adopt_an_unrelated_worker_project() {
    use layerfs_store::data::project::record::intent;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let home = home_with_box("review-before-install", &listener);
    let root = tempdir("review-worker-root");
    serve(listener, &root);
    ok_pairs(&home, "store.create", &[("name", t("shop"))]);
    move_store_file(&home, &root, "shop");
    place_store(&home, "shop", "box");
    let original = tempdir("review-original");
    std::fs::write(original.join("one"), b"original").unwrap();
    let first = ok(&home, "project.init", init_args("shop/app", &original));
    let published = ProjectRecord::read(&home, "shop", "app").unwrap().unwrap();
    intent::remove_entry(&home, "shop", "app").unwrap();
    let other = tempdir("review-other");
    std::fs::write(other.join("two"), b"different").unwrap();
    let folder = t(&other.display().to_string());
    let claim = intent::claim_with(
        &home,
        "shop",
        "app",
        "check",
        SdkValue::map([("folder", folder.clone())]),
    )
    .unwrap();
    let copy = claim.id().strip_prefix("op-").unwrap();
    let stage = root.join("incoming").join(format!("init-{copy}"));
    home::private_dir(&stage).unwrap();
    std::fs::write(stage.join("two"), b"different").unwrap();
    let sent = SdkValue::map([("folder", folder), ("machine", t("box")), ("copy", t(copy))]);
    intent::stage(&home, "shop", "app", &claim, sent).unwrap();
    intent::install(&home, "shop", "app", &claim, None).unwrap();
    // Simulate death at BeforeInstall. No install request was sent.
    claim.end_in_process();
    let answer = call(
        &home,
        "project.init",
        init_args("shop/app", &other),
        &mut |_| {},
    );
    let adopted = ProjectRecord::read(&home, "shop", "app")
        .unwrap()
        .is_some_and(|rec| {
            rec.field("folder") == Some(&t(&other.display().to_string())) && rec.op().is_none()
        });
    assert_eq!(answer.as_ref().unwrap_err().0, "Conflict");
    assert!(stage.is_dir());
    let record = ProjectRecord::read(&home, "shop", "app").unwrap().unwrap();
    // A new install reserves an exact Stack before dispatch. A different
    // published Stack must leave even that claim intact for diagnosis.
    let reserved = LayerStackId::from_authority([45; 16]);
    let pinned = record.with("stack", t(&layerfs_protocol::sdk::hex(reserved.as_slice())));
    pinned.write(&home).unwrap();
    let refused = call(
        &home,
        "project.init",
        init_args("shop/app", &other),
        &mut |_| {},
    );
    assert_eq!(refused.unwrap_err().0, "Conflict");
    let kept = ProjectRecord::read(&home, "shop", "app").unwrap().unwrap();
    assert_eq!(kept.to_record(), pinned.to_record());
    assert!(!stage.exists());

    // Deleting the absent reservation must not report the live project gone.
    let store = StoreRecord::of(&home, "shop").unwrap();
    let open = OpenArgs::in_root(&root, "shop", Some(store.to_record().clone()));
    let error = call_pairs(&home, "project.delete", &[("project", t("shop/app"))]).unwrap_err();
    assert_eq!(error.0, "Unresolved");
    let kept = ProjectRecord::read(&home, "shop", "app").unwrap().unwrap();
    assert_eq!(kept.to_record(), pinned.to_record());
    use layerfs_store::data::project::delete::run::{Intent, IntentState};
    let stale = Intent {
        store: "shop".to_owned(),
        project: "app".to_owned(),
        stack: reserved,
        deleted_ms: 77,
        attempt_ms: 1,
        state: IntentState::Pending,
        op: Some([0x3c; 16]),
    };
    Intent::write(&home, &stale).unwrap();
    let error = call_pairs(&home, "project.delete", &[("project", t("shop/app"))]).unwrap_err();
    assert_eq!(error.0, "Unresolved");
    let kept = ProjectRecord::read(&home, "shop", "app").unwrap().unwrap();
    assert_eq!(kept.to_record(), pinned.to_record());
    let live = with_service(&open, |service| {
        let projects = service
            .store
            .published(layerfs_project::store::projects)
            .unwrap();
        Ok(projects.into_iter().find(|p| p.name.as_str() == "app"))
    })
    .unwrap()
    .expect("worker still lists the original project");
    assert_eq!(Some(live.id), published.stack_id());
    assert!(has_main_branch(&open, "app"));
    for dir in [home, root, original, other] {
        let _ = std::fs::remove_dir_all(dir);
    }
    assert!(
        !adopted,
        "adopted original commit {:?} under the new folder: {answer:?}",
        first.get_text("commit")
    );
}

#[test]
fn worker_sqlite_skips_precreate_on_failure_and_settles_missing_main() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let home = home_with_box("wk-settle-home", &listener);
    let root = tempdir("wk-settle-root");
    serve(listener, &root);

    ok_pairs(&home, "store.create", &[("name", t("shop"))]);
    let seed_dir = tempdir("wk-settle-seed");
    std::fs::write(seed_dir.join("seed.txt"), b"s\n").unwrap();
    let seeded = ok(&home, "project.init", init_args("shop/seed", &seed_dir));
    let empty_root = root_of_hex(seeded.get_text("root").expect("seed root"));
    layerfs_api::close_idle(Duration::ZERO);

    move_store_file(&home, &root, "shop");
    place_store(&home, "shop", "box");

    // A refused delete must leave the worker Init and its staging address
    // available to the next explicit settlement.
    let copy = "0102030405060711";
    let stage = root.join("incoming").join(format!("init-{copy}"));
    std::fs::create_dir_all(&stage).unwrap();
    write_torn_init_record(
        &home,
        "shop",
        "seed",
        SdkValue::map([
            ("folder", t(&seed_dir.display().to_string())),
            ("copy", t(copy)),
            ("machine", t("box")),
        ]),
    );
    let seed = || ProjectRecord::read(&home, "shop", "seed").unwrap().unwrap();
    let before = seed().op().unwrap();
    let error = call_pairs(&home, "project.delete", &[("project", t("shop/seed"))]).unwrap_err();
    assert_eq!(error.0, "Unresolved");
    assert_eq!(seed().op(), Some(before));
    assert!(stage.is_dir());
    let again = ok(&home, "project.init", init_args("shop/seed", &seed_dir));
    assert!(again.get_bool("unchanged"));
    assert!(complete(&seed()));
    assert!(!stage.exists());

    // 1) Pre-creation fix: colliding init in worker fails BEFORE creating `<root>/store/shop/project/taken/`.
    let worker_store = StoreRecord::of(&home, "shop").unwrap();
    let worker_open = OpenArgs::in_root(&root, "shop", Some(worker_store.to_record().clone()));
    let _ = create_stack_without_main(&worker_open, "taken", empty_root, [2u8; 16]);
    let taken_dir = tempdir("wk-taken-src");
    std::fs::write(taken_dir.join("t.txt"), b"t\n").unwrap();
    let refused = call(
        &home,
        "project.init",
        init_args("shop/taken", &taken_dir),
        &mut |_| {},
    )
    .unwrap_err();
    assert_eq!(refused.0, "Exists", "{refused:?}");
    assert!(
        !paths::project_dir(&root, "shop", "taken").exists(),
        "worker must not pre-create project entry directory before Store commit"
    );

    // 2) Worker torn `project.init`: Store holds stack `torn` without `main`, caller holds dead op + staged copy.
    let _ = create_stack_without_main(&worker_open, "torn", empty_root, [3u8; 16]);
    let torn_dir = tempdir("wk-torn-src");
    std::fs::write(torn_dir.join("w.txt"), b"w\n").unwrap();
    let copy_id = "0102030405060708090a0b0c0d0e0f10";
    let staged_dir = root.join("incoming").join(format!("init-{copy_id}"));
    std::fs::create_dir_all(&staged_dir).unwrap();
    std::fs::write(staged_dir.join("w.txt"), b"w\n").unwrap();
    write_torn_init_record(
        &home,
        "shop",
        "torn",
        SdkValue::map([
            ("folder", t(&torn_dir.display().to_string())),
            ("copy", t(copy_id)),
            ("machine", t("box")),
        ]),
    );

    // R4: reads do not settle or delete staged copy.
    let got = ok_pairs(&home, "project.get", &[("project", t("shop/torn"))]);
    assert_eq!(got.get_text("state"), Some("broken"), "{got:?}");
    assert_eq!(got.get_text("reason"), Some("unresolved"), "{got:?}");
    assert!(!has_main_branch(&worker_open, "torn"));
    assert!(staged_dir.is_dir());

    // Write (`branch.fork`) settles via `project.settle`, forks `main`, completes caller & worker records, and cleans staged copy.
    let forked = ok_pairs(
        &home,
        "branch.fork",
        &[("project", t("shop/torn")), ("name", t("work"))],
    );
    assert!(forked.get_text("commit").is_some(), "{forked:?}");
    assert!(has_main_branch(&worker_open, "torn"));
    assert!(!staged_dir.exists(), "settle discarded unheld staged copy");
    let swept = std::fs::read_to_string(paths::log_dir(&root).join("sweep.jsonl")).unwrap();
    assert!(swept.contains("\"init_copy\""), "{swept}");
    let lines = swept.matches(&format!("init-{copy_id}")).count();
    assert_eq!(lines, 1, "{swept}");
    let rec = ProjectRecord::read(&home, "shop", "torn").unwrap().unwrap();
    assert!(rec.op().is_none());
    assert!(complete(&rec));
    assert!(paths::project_record(&root, "shop", "torn").is_file());

    // Repeating Init must not replace the worker's discovery record.
    let worker_record = paths::project_record(&root, "shop", "torn");
    let indexed = ProjectRecord::read(&root, "shop", "torn").unwrap().unwrap();
    indexed.with("sentinel", t("keep")).write(&root).unwrap();
    let before = std::fs::read(&worker_record).unwrap();

    // R2+R6 convergence over worker route.
    let same = ok(&home, "project.init", init_args("shop/torn", &torn_dir));
    assert_eq!(
        same.get("unchanged"),
        Some(&SdkValue::Bool(true)),
        "{same:?}"
    );
    assert_eq!(std::fs::read(&worker_record).unwrap(), before);
    let other_dir = tempdir("wk-torn-other");
    std::fs::write(other_dir.join("o.txt"), b"o\n").unwrap();
    let diff = call(
        &home,
        "project.init",
        init_args("shop/torn", &other_dir),
        &mut |_| {},
    )
    .unwrap_err();
    assert_eq!(diff.0, "Exists", "{diff:?}");

    // A killed send only owns its staging copy. It must not republish the
    // worker index or associate another home's Stack with its source folder.
    use layerfs_store::data::project::record::intent;
    use layerfs_store::data::project::record::settle::{settle_project, SettleOutcome};
    intent::remove_entry(&home, "shop", "torn").unwrap();
    let folder = t(&other_dir.display().to_string());
    let args = SdkValue::map([("folder", folder.clone())]);
    let claim = intent::claim_with(&home, "shop", "torn", "check", args).unwrap();
    let copy = claim.id().strip_prefix("op-").unwrap();
    let sent = SdkValue::map([("folder", folder), ("machine", t("box")), ("copy", t(copy))]);
    intent::stage(&home, "shop", "torn", &claim, sent).unwrap();
    claim.end_in_process();
    assert_eq!(
        settle_project(&home, "shop", "torn").unwrap(),
        SettleOutcome::RemovedEntry
    );
    assert_eq!(std::fs::read(&worker_record).unwrap(), before);
    assert!(leftovers(&StoreRecord::of(&home, "shop").unwrap())
        .iter()
        .any(|item| item.kind == Kind::InitStaged && item.by == claim.id()));

    for d in [&home, &root, &seed_dir, &taken_dir, &torn_dir, &other_dir] {
        let _ = std::fs::remove_dir_all(d);
    }
}

/// B1: a host caller died while the worker's Init reads its copy. Settling
/// is refused `Busy` and keeps the `op` and the copy while the copy is
/// held; once the Init lets go, the next write settles the project as
/// present.
#[test]
fn worker_settle_refuses_busy_while_the_init_holds_its_copy() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let home = home_with_box("wk-held-home", &listener);
    // Status calls consult the worker only for a running machine.
    let machine = paths::machine_record(&home, "box");
    let record = home::read_record(&machine).unwrap().unwrap();
    write_record(&machine, &home::with_field(record, "state", t("running"))).unwrap();
    let root = tempdir("wk-held-root");
    serve(listener, &root);

    ok_pairs(&home, "store.create", &[("name", t("shop"))]);
    let seed_dir = tempdir("wk-held-seed");
    std::fs::write(seed_dir.join("seed.txt"), b"s\n").unwrap();
    let seeded = ok(&home, "project.init", init_args("shop/seed", &seed_dir));
    let empty_root = root_of_hex(seeded.get_text("root").expect("seed root"));
    layerfs_api::close_idle(Duration::ZERO);
    move_store_file(&home, &root, "shop");
    place_store(&home, "shop", "box");

    let worker_store = StoreRecord::of(&home, "shop").unwrap();
    let worker_open = OpenArgs::in_root(&root, "shop", Some(worker_store.to_record().clone()));
    let src = tempdir("wk-held-src");
    std::fs::write(src.join("h.txt"), b"h\n").unwrap();
    let copy_id = "1112131415161718";
    let staged_dir = root.join("incoming").join(format!("init-{copy_id}"));
    std::fs::create_dir_all(&staged_dir).unwrap();
    std::fs::write(staged_dir.join("h.txt"), b"h\n").unwrap();
    write_torn_init_record(
        &home,
        "shop",
        "held",
        SdkValue::map([
            ("folder", t(&src.display().to_string())),
            ("copy", t(copy_id)),
            ("machine", t("box")),
        ]),
    );

    // the worker's Init holds its copy as it reads it
    let hold = layerfs_store::data::project::init::staged::hold(&staged_dir)
        .unwrap()
        .expect("the copy is free before the test holds it");
    // The caller is gone and the Store does not list the Stack yet.
    // The worker can still publish it after either read.
    let get = ok_pairs(&home, "project.get", &[("project", t("shop/held"))]);
    let list = ok_pairs(&home, "project.list", &[]);
    let Some(SdkValue::List(rows)) = list.get("items") else {
        panic!("{list:?}")
    };
    // The ready seed proves the list came from the worker.
    assert!(
        rows.iter()
            .any(|r| r.get_text("project") == Some("shop/seed") && r.get("state").is_none()),
        "{rows:?}"
    );
    let held = rows
        .iter()
        .find(|r| r.get_text("project") == Some("shop/held"))
        .unwrap();
    for row in [&get, held] {
        assert_eq!(row.get_text("state"), Some("broken"));
        assert_eq!(row.get_text("reason"), Some("unresolved"));
        assert_eq!(row.get("fix"), None, "{row:?}");
    }
    assert!(staged_dir.is_dir());
    let before = ProjectRecord::read(&home, "shop", "held").unwrap().unwrap();
    let error = call_pairs(&home, "project.delete", &[("project", t("shop/held"))]).unwrap_err();
    assert_eq!(error.0, "Busy", "{error:?}");
    let after = ProjectRecord::read(&home, "shop", "held").unwrap().unwrap();
    assert_eq!(after.op(), before.op());
    assert_eq!(after.stack_id(), before.stack_id());
    assert!(staged_dir.is_dir());
    let _ = create_stack_without_main(&worker_open, "held", empty_root, [4u8; 16]);
    let busy = call_pairs(
        &home,
        "branch.fork",
        &[("project", t("shop/held")), ("name", t("work"))],
    )
    .unwrap_err();
    assert_eq!(busy.0, "Busy", "{busy:?}");
    let rec = ProjectRecord::read(&home, "shop", "held").unwrap().unwrap();
    assert!(
        rec.op().is_some(),
        "a held copy keeps the Init's op: {rec:?}"
    );
    assert!(staged_dir.is_dir(), "a held copy is not discarded");
    let sr = StoreRecord::of(&home, "shop").unwrap();
    assert!(
        leftovers(&sr).iter().all(|l| l.kind != Kind::InitStaged),
        "a held copy is no leftover: {:?}",
        leftovers(&sr)
    );

    drop(hold);
    let forked = ok_pairs(
        &home,
        "branch.fork",
        &[("project", t("shop/held")), ("name", t("work"))],
    );
    assert!(forked.get_text("commit").is_some(), "{forked:?}");
    let rec = ProjectRecord::read(&home, "shop", "held").unwrap().unwrap();
    assert!(rec.op().is_none());
    assert!(complete(&rec));
    assert!(!staged_dir.exists(), "the released copy is discarded");

    for d in [&home, &root, &seed_dir, &src] {
        let _ = std::fs::remove_dir_all(d);
    }
}

/// D2: settling on the lease path reads records only. Ten leases of a
/// Store whose dead compaction ran on machine `box` open no connection to
/// its worker (a count, not a timing); the `op` stays, blocking nothing.
#[test]
fn leases_ask_no_worker_about_a_dead_compaction() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let home = home_with_box("d2-home", &listener);
    let dials = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&dials);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            counted.fetch_add(1, Ordering::SeqCst);
            drop(stream);
        }
    });
    let op = SdkValue::map([
        ("id", t("op-dead")),
        ("name", t("store.compact")),
        ("phase", t("build")),
        ("args", SdkValue::Null),
        ("owner", SdkValue::map([("pid", SdkValue::Int(0))])),
        ("started", SdkValue::Int(1)),
        ("updated", SdkValue::Int(1)),
        ("uncertain", SdkValue::Bool(true)),
    ]);
    let record = SdkValue::map([
        ("name", t("shop")),
        ("kind", t("sqlite")),
        ("machine", t("box")),
        ("op", op),
    ]);
    home::private_dir(&paths::store_dir(&home, "shop")).unwrap();
    write_record(&paths::store_record(&home, "shop"), &record).unwrap();
    for _ in 0..10 {
        let kept = layerfs_store::admin::record::settle::settle_dead(&home, "shop")
            .unwrap()
            .unwrap();
        assert_eq!(
            kept.op().map(|op| op.id().to_owned()).as_deref(),
            Some("op-dead")
        );
    }
    assert_eq!(dials.load(Ordering::SeqCst), 0, "a lease asked the worker");
    let _ = std::fs::remove_dir_all(&home);
}

fn seed_init_staged(home: &Path, root: &Path, project: &str, copy: &str) -> PathBuf {
    let dir = root.join("incoming").join(format!("init-{copy}"));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("staged.txt"), b"staged\n").unwrap();
    let rec_path = paths::store_record(home, "shop");
    let rec = home::read_record(&rec_path).unwrap().unwrap();
    let entry = SdkValue::map([
        ("kind", t("init_staged")),
        ("on", t("box")),
        ("by", t(copy)),
        ("at", SdkValue::Int(1_700_000_000_000)),
        ("project", t(project)),
        ("copy", t(copy)),
    ]);
    let next = home::with_field(rec, "leftovers", SdkValue::List(vec![entry]));
    write_record(&rec_path, &next).unwrap();
    dir
}

#[test]
fn init_staged_leftover_doctor_read_only_and_cleaned_by_delete_compact_move_and_remove() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let home = home_with_box("staged-clean-home", &listener);
    let root = tempdir("staged-clean-root");
    serve(listener, &root);

    ok_pairs(&home, "store.create", &[("name", t("shop"))]);
    layerfs_api::close_idle(Duration::ZERO);
    move_store_file(&home, &root, "shop");
    place_store(&home, "shop", "box");

    // 1) Read-only `store.get` reports `init_staged` without deleting, then `project.delete` cleans it.
    let copy1 = seed_init_staged(&home, &root, "p1", "1111111111111111");
    let got = ok_pairs(&home, "store.get", &[("store", t("shop"))]);
    let leftovers_view = format!("{:?}", got.get("leftovers"));
    assert!(
        leftovers_view.contains("init_staged") && leftovers_view.contains("1111111111111111"),
        "{got:?}"
    );
    assert!(
        copy1.is_dir(),
        "read-only store.get must never remove staged leftovers"
    );
    // B8: no entry was removed, so the delete answers its refusal
    let del = call_pairs(&home, "project.delete", &[("project", t("shop/p1"))]).unwrap_err();
    assert_eq!(del.0, "NotFound", "{del:?}");
    assert!(
        !copy1.exists(),
        "project.delete cleaned init_staged: {del:?}"
    );
    let sr = StoreRecord::of(&home, "shop").unwrap();
    assert!(leftovers(&sr).is_empty(), "{:?}", leftovers(&sr));

    // 2) `store.compact` cleans `init_staged`.
    let copy2 = seed_init_staged(&home, &root, "p2", "2222222222222222");
    let _ = ok_pairs(&home, "store.compact", &[("store", t("shop"))]);
    assert!(!copy2.exists(), "store.compact cleaned init_staged");
    let sr = StoreRecord::of(&home, "shop").unwrap();
    assert!(leftovers(&sr).iter().all(|l| l.kind != Kind::InitStaged));

    // 3) `store.move` cleans `init_staged`.
    let copy3 = seed_init_staged(&home, &root, "p3", "3333333333333333");
    let _ = ok_pairs(
        &home,
        "store.move",
        &[
            ("store", t("shop")),
            ("machine", t(layerfs_home::names::HOST_MACHINE)),
        ],
    );
    assert!(!copy3.exists(), "store.move cleaned init_staged");
    let sr = StoreRecord::of(&home, "shop").unwrap();
    assert!(leftovers(&sr).iter().all(|l| l.kind != Kind::InitStaged));

    // Move back to worker, seed copy4, and verify `store.remove` cleans `init_staged` too.
    let _ = ok_pairs(
        &home,
        "store.move",
        &[("store", t("shop")), ("machine", t("box"))],
    );
    let copy4 = seed_init_staged(&home, &root, "p4", "4444444444444444");
    let _ = ok_pairs(&home, "store.remove", &[("store", t("shop"))]);
    assert!(!copy4.exists(), "store.remove cleaned init_staged");

    for d in [&home, &root] {
        let _ = std::fs::remove_dir_all(d);
    }
}
