//! A restored Store's project records (#668) without a bucket, a daemon or
//! root: the record a restore writes, read back the way `sandbox.create`
//! reads a project (`layerfs_store::data::project::record::discovery::project`, then the
//! installed manifest).
use layerfs_history::{BranchId, LayerStackId};
use layerfs_home::disk::{paths, private_dir};
use layerfs_home::reply::outcome::FIX;
use layerfs_protocol::provision::manifest::{ProviderKind, StoreManifest, StoreProfile};
use layerfs_protocol::sdk::SdkValue;
use layerfs_store::admin::record::identity::{Identity, Kind};
use layerfs_store::admin::record::store::StoreRecord;
use layerfs_store::data::project::init::sqlite;
use layerfs_store::data::project::record::discovery;
use layerfs_store::data::project::record::project::ProjectRecord;
use layerfs_store::data::project::record::restored::{records, Found, Main, Restored};
use std::path::{Path, PathBuf};

const STORE: &str = "box";
const PROJECT: &str = "proj";
const SQLITE: &str = "3.45.1";

/// A private home of this test's own under the system's temporary folder.
fn home(tag: &str) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "layerfs-restored-{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    private_dir(&dir).expect("a private home");
    dir
}

/// The Store file a restore installs, as its staging folder holds it.
fn staged(home: &Path) -> PathBuf {
    let file = home.join("staged.sqlite");
    std::fs::write(&file, b"a restored Store file").expect("a staged Store file");
    file
}

fn identity() -> Identity {
    Identity {
        kind: Kind::Sqlite,
        binding: vec![7; 32],
        cursor_key: [9; 32],
    }
}

fn main_branch() -> Main {
    Main {
        stack: LayerStackId::from_authority([3; 16]),
        branch: BranchId::from_authority([4; 16]),
        root: [5; 32],
    }
}

/// What a restore of one project's Store hands [`records`].
fn restore(home: &Path, sqlite: &str) -> Restored {
    Restored {
        identity: identity(),
        file: staged(home),
        sqlite: sqlite.to_owned(),
    }
}

/// One project the restored Store holds, with its `main` Branch.
fn listed() -> Vec<Found> {
    vec![Found {
        name: PROJECT.to_owned(),
        stack: SdkValue::text("stack"),
        main: Some(main_branch()),
    }]
}

/// A Store record of `machine`, as its record holds it.
fn store_record(machine: &str) -> StoreRecord {
    StoreRecord::from_record(
        STORE,
        SdkValue::map([
            ("name", SdkValue::text(STORE)),
            ("kind", SdkValue::text("sqlite")),
            ("machine", SdkValue::text(machine)),
        ]),
    )
}

/// A project record with `fields` beside its name.
fn project(fields: Vec<(&str, SdkValue)>) -> ProjectRecord {
    let mut record = vec![("name".to_owned(), SdkValue::text(PROJECT))];
    record.extend((fields.into_iter()).map(|(name, value)| (name.to_owned(), value)));
    ProjectRecord::from_record(STORE, PROJECT, SdkValue::Map(record))
}

/// A decodable sqlite `StoreManifest`.
fn manifest() -> StoreManifest {
    StoreManifest {
        provider: ProviderKind::Sqlite,
        locator: "/layerfs/store/box.sqlite".into(),
        profile: StoreProfile::Normal,
        binding: vec![7; 32],
        cursor_key: [9; 32],
        stack: [3; 17],
        branch: [4; 17],
        root: [5; 32],
        bytes: 1234,
        host_sqlite: SQLITE.into(),
        daemon_sqlite: None,
    }
}

/// The refusal's fix line, if it carries one.
fn fix(refusal: &layerfs_protocol::sdk::SdkRefusal) -> Option<String> {
    refusal.detail.get_text(FIX).map(str::to_owned)
}
#[test]
fn a_restored_project_reads_as_a_sandbox_reads_it() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let home = home("reads");
    let restored = restore(&home, SQLITE);
    let written = records(&home, STORE, &restored, &listed())
        .expect("the records")
        .write(&home)
        .expect("written");
    assert_eq!(written, SdkValue::List(vec![SdkValue::text(PROJECT)]));

    // the read `sandbox.create` makes: the project record with its manifest,
    // then the installed manifest a Sandbox opens
    let project = discovery::project(Some(&home), Some(STORE), Some(PROJECT))
        .expect("a Sandbox finds the restored project");
    assert_eq!(project.manifest.provider, ProviderKind::Sqlite);
    assert_eq!(project.manifest.profile, StoreProfile::Normal);
    assert_eq!(project.manifest.binding, vec![7; 32]);
    assert_eq!(project.manifest.cursor_key, [9; 32]);
    assert_eq!(project.manifest.stack, main_branch().stack.to_bytes());
    assert_eq!(project.manifest.branch, main_branch().branch.to_bytes());
    assert_eq!(project.manifest.root, [5; 32]);
    assert_eq!(
        project.manifest.bytes,
        std::fs::metadata(&restored.file)
            .expect("the Store file")
            .len()
    );
    assert_eq!(project.manifest.host_sqlite, SQLITE);
    assert_eq!(project.manifest.daemon_sqlite, None);
    let installed = project.installed.expect("an installed manifest");
    assert_eq!(installed.host_sqlite, SQLITE);
    assert_eq!(installed.daemon_sqlite.as_deref(), Some(SQLITE));
    // the record is `project.init`'s: its time is when it was restored
    let record = ProjectRecord::read(&home, STORE, PROJECT)
        .expect("the record")
        .expect("a record");
    assert!(record.created().is_some());
}

#[test]
fn a_complete_record_is_left_as_it_is() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let home = home("kept");
    let restored = restore(&home, SQLITE);
    let (manifest, installed) = sqlite::manifest(
        &identity(),
        &restored.file,
        main_branch().stack,
        main_branch().branch,
        main_branch().root,
        SQLITE,
    )
    .expect("the manifests");
    ProjectRecord::from_record(
        STORE,
        PROJECT,
        SdkValue::map([
            (
                "manifest",
                SdkValue::Bytes(manifest.encode().expect("a manifest")),
            ),
            (
                "installed",
                SdkValue::Bytes(installed.encode().expect("an installed manifest")),
            ),
            ("created", SdkValue::Int(11)),
            ("note", SdkValue::text("kept")),
        ]),
    )
    .write(&home)
    .expect("a complete record");
    let path = paths::project_record(&home, STORE, PROJECT);
    let before = std::fs::read(&path).expect("the record");
    records(&home, STORE, &restored, &listed())
        .expect("the records")
        .write(&home)
        .expect("written");
    assert_eq!(std::fs::read(&path).expect("the record"), before);
    let record = ProjectRecord::read(&home, STORE, PROJECT)
        .expect("the record")
        .expect("a record");
    assert_eq!(record.created(), Some(&SdkValue::Int(11)));
}

#[test]
fn an_incomplete_record_is_completed_and_keeps_its_own_fields() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let home = home("incomplete");
    ProjectRecord::from_record(
        STORE,
        PROJECT,
        SdkValue::map([
            ("name", SdkValue::text(PROJECT)),
            ("stack", SdkValue::text("stack")),
            ("created", SdkValue::Int(42)),
        ]),
    )
    .write(&home)
    .expect("a record from an older restore");
    let restored = restore(&home, SQLITE);
    records(&home, STORE, &restored, &listed())
        .expect("the records")
        .write(&home)
        .expect("written");
    let project = discovery::project(Some(&home), Some(STORE), Some(PROJECT))
        .expect("a Sandbox finds the completed project");
    assert!(project.installed.is_some());
    let record = ProjectRecord::read(&home, STORE, PROJECT)
        .expect("the record")
        .expect("a record");
    assert_eq!(record.created(), Some(&SdkValue::Int(42)));
}

#[test]
fn a_manifest_that_does_not_encode_refuses_the_restore() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    // a backup's SQLite version is not checked when its metadata is read:
    // one a manifest cannot hold refuses, naming the project and the field,
    // rather than leaving the project without its manifest
    for (label, sqlite) in [("too long", "1".repeat(65)), ("empty", String::new())] {
        let home = home("refused");
        let restored = restore(&home, &sqlite);
        let refusal = records(&home, STORE, &restored, &listed())
            .err()
            .unwrap_or_else(|| panic!("{label}: the record was rebuilt"));
        assert_eq!(refusal.code, "Failed", "{label}");
        assert!(
            refusal.message.contains("project proj of Store box"),
            "{label}: {}",
            refusal.message
        );
        assert!(
            refusal.message.contains("its manifest does not encode"),
            "{label}: {}",
            refusal.message
        );
        // nothing was written: the restore refuses before it installs
        assert!(
            !paths::project_record(&home, STORE, PROJECT).exists(),
            "{label}"
        );
    }
}

#[test]
fn a_project_without_a_main_branch_keeps_the_listing_record() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let home = home("no-main");
    let restored = restore(&home, SQLITE);
    let found = [Found {
        name: PROJECT.to_owned(),
        stack: SdkValue::text("stack"),
        main: None,
    }];
    records(&home, STORE, &restored, &found)
        .expect("the records")
        .write(&home)
        .expect("written");
    let record = ProjectRecord::read(&home, STORE, PROJECT)
        .expect("the record")
        .expect("a record");
    assert!(record.to_record().get("manifest").is_none());
    // A missing manifest cannot justify retiring the Store's project.
    let refusal = discovery::project(Some(&home), Some(STORE), Some(PROJECT))
        .err()
        .expect("refused");
    assert_eq!(refusal.code, "Failed");
    assert_eq!(refusal.message, "no complete project manifest");
    assert_eq!(fix(&refusal), None);
}

#[test]
fn an_entry_of_a_project_the_store_lacks_is_removed() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let home = home("stale");
    private_dir(&paths::project_dir(&home, STORE, "gone")).expect("a stale entry");
    let restored = restore(&home, SQLITE);
    records(&home, STORE, &restored, &listed())
        .expect("the records")
        .write(&home)
        .expect("written");
    assert!(!paths::project_dir(&home, STORE, "gone").exists());
}

#[test]
fn repair_project_completes_an_incomplete_record_from_sqlite_store() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let home = home("repair");
    let store_record = match layerfs_store::backend::sqlite::create::create(&home, STORE, None) {
        Ok(_) => layerfs_store::admin::record::store::StoreRecord::read(&home, STORE)
            .unwrap()
            .unwrap(),
        Err(refusal) if refusal.code == "Unsupported" => {
            eprintln!("NOT_RUN: unsupported Store filesystem: {refusal:?}");
            let _ = std::fs::remove_dir_all(&home);
            return;
        }
        Err(refusal) => panic!("create: {refusal:?}"),
    };
    let source = home.join("source");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(source.join("a.txt"), b"hello\n").unwrap();
    let added = layerfs_store::data::project::init::sqlite::add_project(
        &layerfs_store::data::project::init::sqlite::ProjectAdd {
            home: home.clone(),
            store: layerfs_home::names::StoreName::parse(STORE).unwrap(),
            name: PROJECT.to_owned(),
            source,
            timeout_ms: Some(60_000),
            store_record: None,
        },
    )
    .unwrap();
    layerfs_store::admin::open::close::close_idle(std::time::Duration::ZERO);

    let stack = added.get_text("stack").unwrap().to_owned();
    ProjectRecord::from_record(
        STORE,
        PROJECT,
        SdkValue::map([
            ("v", SdkValue::Int(1)),
            ("name", SdkValue::text(PROJECT)),
            ("stack", SdkValue::text(&stack)),
            ("created", SdkValue::Int(77)),
        ]),
    )
    .write(&home)
    .unwrap();
    assert_eq!(
        discovery::project(Some(&home), Some(STORE), Some(PROJECT))
            .err()
            .map(|r| r.code),
        Some("Failed".to_owned())
    );

    // The name alone cannot repair a different Stack, even with a valid main.
    let record = ProjectRecord::read(&home, STORE, PROJECT).unwrap().unwrap();
    let other = LayerStackId::from_authority([33; 16]);
    let stale = ProjectRecord::found(
        STORE,
        PROJECT,
        SdkValue::text(layerfs_protocol::sdk::hex(other.as_slice())),
    );
    stale.write(&home).unwrap();
    let path = paths::project_record(&home, STORE, PROJECT);
    let before = std::fs::read(&path).unwrap();
    let skipped = layerfs_store::data::project::record::restored::repair_project(
        &home,
        STORE,
        PROJECT,
        layerfs_store::admin::record::identity::identity_in(&store_record).unwrap(),
        &paths::store_file(&home, STORE),
    )
    .unwrap();
    assert!(skipped.is_none());
    assert_eq!(std::fs::read(&path).unwrap(), before);
    record.write(&home).unwrap();

    let id = layerfs_store::admin::record::identity::identity_in(&store_record).unwrap();
    let repaired = layerfs_store::data::project::record::restored::repair_project(
        &home,
        STORE,
        PROJECT,
        id,
        &paths::store_file(&home, STORE),
    )
    .unwrap();
    assert!(repaired
        .is_some_and(|record| layerfs_store::data::project::record::restored::complete(&record)));
    let project = discovery::project(Some(&home), Some(STORE), Some(PROJECT))
        .expect("repaired record opens in Sandbox");
    assert!(project.installed.is_some());
    let record = ProjectRecord::read(&home, STORE, PROJECT).unwrap().unwrap();
    assert_eq!(record.created(), Some(&SdkValue::Int(77)));
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn a_local_sqlite_record_needs_its_manifests_to_be_usable() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let home = home("complete");
    let store = store_record(layerfs_home::names::HOST_MACHINE);
    let bare = project(vec![]);

    let incomplete = bare.complete(&home, &store).expect_err("no manifest");
    assert_eq!(incomplete.code, "Failed");
    assert!(
        incomplete.message.contains("`manifest`"),
        "{}",
        incomplete.message
    );
    assert!(
        incomplete.message.contains("missing"),
        "{}",
        incomplete.message
    );
    assert_eq!(fix(&incomplete), None);
    let ready = bare.ready(&home, &store).expect_err("not ready");
    assert!(ready.message.contains("`manifest`"), "{}", ready.message);
    assert_eq!(fix(&ready), None);

    let with_manifest = manifest();
    let record = project(vec![(
        "manifest",
        SdkValue::Bytes(with_manifest.encode().expect("a manifest")),
    )]);
    record.complete(&home, &store).expect("a manifest");
    let missing = record.ready(&home, &store).expect_err("no installed");
    assert!(
        missing.message.contains("`installed`"),
        "{}",
        missing.message
    );
    assert_eq!(fix(&missing), None);

    let mut installed = with_manifest.clone();
    installed.daemon_sqlite = Some(SQLITE.to_owned());
    let record = record.with(
        "installed",
        SdkValue::Bytes(installed.encode().expect("an installed manifest")),
    );
    record.ready(&home, &store).expect("ready");
}

#[test]
fn a_corrupt_manifest_is_named_with_its_field_and_decode_error() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let home = home("corrupt");
    let store = store_record(layerfs_home::names::HOST_MACHINE);
    let record = project(vec![("manifest", SdkValue::Bytes(vec![0; 8]))]);
    record.write(&home).unwrap();
    let unreadable = discovery::project(Some(&home), Some(STORE), Some(PROJECT))
        .err()
        .expect("corrupt manifest");
    assert_eq!(unreadable.code, "Failed");
    assert!(unreadable.message.contains("`manifest` does not decode"));
    assert_eq!(fix(&unreadable), None);
    let refusal = record.complete(&home, &store).expect_err("corrupt");
    assert_eq!(refusal.code, "Failed");
    assert!(
        refusal.message.contains("`manifest`"),
        "{}",
        refusal.message
    );
    assert!(
        refusal.message.contains("does not decode"),
        "{}",
        refusal.message
    );
    assert_eq!(fix(&refusal), None);

    let good = manifest();
    let record = project(vec![
        (
            "manifest",
            SdkValue::Bytes(good.encode().expect("a manifest")),
        ),
        ("installed", SdkValue::Bytes(vec![0; 8])),
    ]);
    let unreadable =
        discovery::project_of(Some(&home), Some(STORE), Some(PROJECT), record.to_record())
            .err()
            .expect("corrupt installed");
    assert_eq!(unreadable.code, "Failed");
    assert!(unreadable.message.contains("`installed` does not decode"));
    assert_eq!(fix(&unreadable), None);
    let refusal = record
        .complete(&home, &store)
        .expect_err("corrupt installed");
    assert_eq!(fix(&refusal), None);
    assert!(
        refusal.message.contains("`installed`"),
        "{}",
        refusal.message
    );
    assert!(
        refusal.message.contains("does not decode"),
        "{}",
        refusal.message
    );
}

#[test]
fn a_postgresql_and_a_worker_placed_record_stay_complete() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let home = home("elsewhere");
    let postgres = StoreRecord::from_record(
        STORE,
        SdkValue::map([
            ("name", SdkValue::text(STORE)),
            ("kind", SdkValue::text("postgresql")),
            ("url", SdkValue::text("postgresql://db.invalid/box")),
        ]),
    );
    let bare = project(vec![("stack", SdkValue::text("03"))]);
    bare.complete(&home, &postgres)
        .expect("a PostgreSQL record is complete");
    bare.ready(&home, &postgres)
        .expect("a PostgreSQL record is ready");

    let worker = store_record("docker");
    bare.complete(&home, &worker)
        .expect("a worker-placed record is complete");
    bare.ready(&home, &worker)
        .expect("a worker-placed record is ready");
}
