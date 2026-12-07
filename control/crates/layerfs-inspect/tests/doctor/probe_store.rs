//! The Store probe (layerfs-project#227 §2.3, §8.1): each check code with
//! its status, message, evidence and remedy or `no_fix_reason`, on fixture
//! homes: hand-written records, real sqlite Store files, a worker endpoint
//! nothing listens on, a PostgreSQL address nothing answers, and mount
//! holders registered as a daemon's mount registers them. A probe changes
//! no record and no row. Ported from `fixes_store.rs`: the detection of
//! each case is kept; its free-text fix became `no_fix_reason` (D6).
#[path = "../support/store_holders.rs"]
pub(crate) mod store_holders;
use layerfs_history::HistoryCatalogConfig;
use layerfs_home::disk::{self, paths, with_field, write_entity};
use layerfs_inspect::doctor::probe::store::mount_holders::{CALL, REMEDY};
use layerfs_inspect::doctor::remedy::Safety;
use layerfs_inspect::doctor::verdict::{Reason, Status, Verdict};
use layerfs_inspect::node::kind::Kind;
use layerfs_persistence::{PersistenceConfig, SqliteHandles, SqlitePersistenceProfile};
use layerfs_protocol::sdk::SdkValue;
use layerfs_storage::StoragePolicy;
use std::path::Path;
use store_holders::{hold, holders, native_store, op_hex, probe, sandbox, t, Home};

const BINDING: &[u8] = b"doctor-store";
const PASSWORD: &str = "s3cret-pw-4711";

fn fields(name: &str) -> SdkValue {
    SdkValue::map([
        ("name", t(name)),
        ("kind", t("sqlite")),
        ("machine", t(layerfs_home::names::HOST_MACHINE)),
        ("binding", SdkValue::Bytes(BINDING.to_vec())),
        ("cursor", SdkValue::Bytes(vec![9; 32])),
    ])
}

/// A real, empty sqlite Store file of the fixture's identity; None (with
/// `NOT_RUN`) where the filesystem cannot carry one.
fn store_file(path: &Path) -> Option<SqliteHandles> {
    disk::private_dir(path.parent().unwrap()).unwrap();
    let made = SqliteHandles::create(
        PersistenceConfig::sqlite(path).with_sqlite_profile(SqlitePersistenceProfile::Normal),
        StoragePolicy::frozen_default(),
        &HistoryCatalogConfig {
            binding_key: BINDING.to_vec(),
            cursor_key: [9; 32],
            incarnation: 1,
        },
    );
    match made {
        Ok(handles) => Some(handles),
        Err(error) => {
            eprintln!("NOT_RUN: no sqlite Store file here: {error:?}");
            None
        }
    }
}

fn store(home: &Path, name: &str) -> Verdict {
    probe(home, Kind::Store, name)
}

/// A finding of `check` with `status`, no remedy and a reason why.
fn unfixed(verdict: &Verdict, status: Status, check: &str) {
    assert_eq!(verdict.status, status, "{verdict:?}");
    assert_eq!(verdict.check, Some(check), "{verdict:?}");
    assert!(verdict.message.is_some(), "{verdict:?}");
    assert!(verdict.remedy.is_none(), "{verdict:?}");
    if matches!(status, Status::Error | Status::Warning) {
        assert!(verdict.no_fix_reason.is_some(), "{verdict:?}");
    }
}

fn text<'a>(verdict: &'a Verdict, key: &str) -> Option<&'a str> {
    verdict.evidence.get_text(key)
}

#[test]
fn a_store_with_nothing_wrong_is_ok_and_its_record_unchanged() {
    let home = Home::new("ok");
    if !native_store(&home.root, "s") {
        return;
    }
    let before = std::fs::read(paths::store_record(&home.root, "s")).unwrap();
    assert_eq!(store(&home.root, "s"), Verdict::ok());
    assert_eq!(
        before,
        std::fs::read(paths::store_record(&home.root, "s")).unwrap()
    );
}

#[test]
fn a_missing_file_fails_the_connection_with_no_remedy() {
    let home = Home::new("missing");
    write_entity(&paths::store_record(&home.root, "one"), &fields("one")).unwrap();
    let verdict = store(&home.root, "one");
    unfixed(&verdict, Status::Error, "store.connection");
    assert_eq!(text(&verdict, "reason"), Some("missing"));
    assert_eq!(
        text(&verdict, "machine"),
        Some(layerfs_home::names::HOST_MACHINE)
    );
    assert!(
        (verdict.no_fix_reason.as_deref())
            .is_some_and(|why| why.contains("restore a backup under a new Store name")),
        "{verdict:?}"
    );
}

#[test]
fn an_unreadable_record_fails_the_connection_and_never_names_a_store_remove_as_its_fix() {
    let home = Home::new("unreadable");
    write_entity(&paths::store_record(&home.root, "one"), &fields("one")).unwrap();
    std::fs::write(paths::store_record(&home.root, "one"), b"{ not json").unwrap();
    let verdict = store(&home.root, "one");
    unfixed(&verdict, Status::Error, "store.connection");
    assert!(text(&verdict, "code").is_some(), "{verdict:?}");
}

#[test]
fn a_record_of_another_name_fails_its_identity_and_says_why() {
    let home = Home::new("name");
    write_entity(&paths::store_record(&home.root, "one"), &fields("two")).unwrap();
    let verdict = store(&home.root, "one");
    unfixed(&verdict, Status::Error, "store.identity");
    assert_eq!(
        verdict.evidence.get("name_matches"),
        Some(&SdkValue::Bool(false))
    );
    assert_eq!(
        verdict.evidence.get("version_matches"),
        Some(&SdkValue::Bool(true))
    );
}

#[test]
fn an_unsupported_engine_fails_the_connection() {
    let home = Home::new("engine");
    let record = with_field(fields("one"), "kind", t("duckdb"));
    write_entity(&paths::store_record(&home.root, "one"), &record).unwrap();
    let verdict = store(&home.root, "one");
    unfixed(&verdict, Status::Error, "store.connection");
    assert_eq!(text(&verdict, "reason"), Some("engine_unsupported"));
}

#[test]
fn a_store_whose_machine_does_not_answer_fails_the_connection_naming_the_machine() {
    let home = Home::new("machine");
    let record = with_field(fields("remote"), "machine", t("box"));
    write_entity(&paths::store_record(&home.root, "remote"), &record).unwrap();
    store_holders::machine(&home.root, "box", "running");
    // a worker endpoint nothing listens on
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = closed.local_addr().unwrap();
    drop(closed);
    write_entity(
        &paths::worker_record(&home.root, "box"),
        &SdkValue::map([("address", t(&address.to_string())), ("secret", t("k"))]),
    )
    .unwrap();
    let verdict = store(&home.root, "remote");
    unfixed(&verdict, Status::Error, "store.connection");
    assert!(
        (verdict.message.as_deref()).is_some_and(|m| m.contains("machine box did not answer")),
        "{verdict:?}"
    );
    assert!(
        (verdict.no_fix_reason.as_deref())
            .is_some_and(|m| m.contains("layerfs machine doctor box")),
        "{verdict:?}"
    );
    assert_eq!(text(&verdict, "machine"), Some("box"));
}

#[test]
fn a_file_of_another_store_fails_its_identity_and_its_format_is_not_checked() {
    let home = Home::new("identity");
    let Some(writer) = store_file(&paths::store_file(&home.root, "two")) else {
        return;
    };
    let record = with_field(
        fields("two"),
        "binding",
        SdkValue::Bytes(b"another".to_vec()),
    );
    write_entity(&paths::store_record(&home.root, "two"), &record).unwrap();
    let verdict = store(&home.root, "two");
    unfixed(&verdict, Status::Error, "store.identity");
    assert_eq!(text(&verdict, "reason"), Some("id_differs"));
    drop(writer);
}

#[test]
fn a_file_with_another_schema_fails_its_format_with_its_format_as_evidence() {
    let home = Home::new("format");
    let path = paths::store_file(&home.root, "three");
    let Some(writer) = store_file(&path) else {
        return;
    };
    drop(writer);
    write_entity(&paths::store_record(&home.root, "three"), &fields("three")).unwrap();
    let broken = std::process::Command::new("python3")
        .arg("-I")
        .arg("-c")
        .arg("import sqlite3,sys; c=sqlite3.connect(sys.argv[1]); c.execute('PRAGMA user_version=999'); c.commit()")
        .arg(&path)
        .status();
    if !broken.is_ok_and(|status| status.success()) {
        eprintln!("NOT_RUN: python3 with sqlite3 is not available");
        return;
    }
    let verdict = store(&home.root, "three");
    unfixed(&verdict, Status::Error, "store.format");
    assert_eq!(text(&verdict, "reason"), Some("schema_unreadable"));
    assert!(verdict.evidence.get("format").is_some(), "{verdict:?}");
    assert!(
        (verdict.no_fix_reason.as_deref()).is_some_and(|m| m.contains("build that wrote it")),
        "{verdict:?}"
    );
}

#[test]
fn a_postgresql_store_that_is_not_reached_fails_the_connection_and_hides_its_password() {
    let home = Home::new("pg");
    let record = SdkValue::map([
        ("name", t("pg")),
        ("kind", t("postgresql")),
        ("url", t("postgresql://127.0.0.1:1/layerfs")),
        ("user", t("layerfs_pg")),
        ("schema", t("layerfs")),
        ("synchronous_commit", t("local")),
        ("binding", SdkValue::Bytes(BINDING.to_vec())),
        ("cursor", SdkValue::Bytes(vec![9; 32])),
    ]);
    write_entity(&paths::store_record(&home.root, "pg"), &record).unwrap();
    layerfs_store::backend::postgresql::login::save(&home.root, "pg", PASSWORD).unwrap();
    let verdict = store(&home.root, "pg");
    unfixed(&verdict, Status::Error, "store.connection");
    assert!(text(&verdict, "step").is_some(), "{verdict:?}");
    let shown = format!("{verdict:?}");
    assert!(!shown.contains(PASSWORD), "{shown}");
    assert!(!shown.contains("127.0.0.1:1/layerfs"), "{shown}");
}

#[test]
fn a_backup_that_is_behind_is_a_notice_naming_its_bucket() {
    let home = Home::new("backup");
    let Some(writer) = store_file(&paths::store_file(&home.root, "one")) else {
        return;
    };
    // one link whose heads are not the Store's now, one with none recorded
    let link = |heads: SdkValue| SdkValue::map([("file", t("one")), ("heads", heads)]);
    let record = with_field(
        fields("one"),
        "backups",
        SdkValue::map([
            ("r2-main", link(t(&"00".repeat(32)))),
            ("old", link(SdkValue::Null)),
        ]),
    );
    write_entity(&paths::store_record(&home.root, "one"), &record).unwrap();
    let verdict = store(&home.root, "one");
    unfixed(&verdict, Status::Notice, "store.backup");
    assert_eq!(
        verdict.message.as_deref(),
        Some("its backup in r2-main is behind")
    );
    assert_eq!(
        verdict.evidence.get("buckets"),
        Some(&SdkValue::List(vec![t("r2-main")]))
    );
    drop(writer);
}

/// Ephemeral-AI-Lab/layerfs#748: a holder of a Sandbox this home retired
/// (its tombstone names the holder's generation) is dead; the error names
/// it and carries the proven remedy, `settle` then `release` of its op.
#[test]
fn a_holder_of_a_retired_sandbox_is_an_error_with_its_settle_and_release() {
    let home = Home::new("orphan");
    if !native_store(&home.root, "s") {
        return;
    }
    let generation = home.generation(10);
    hold(&home.root, "s", 0x48, ("sb", "dev"), &generation);
    write_entity(
        &paths::sandbox_tombstone(&home.root, "dev", "sb"),
        &SdkValue::map([
            ("name", t("sb")),
            ("machine", t("dev")),
            ("generation", t(&generation)),
            ("retired_ms", SdkValue::Int(11)),
        ]),
    )
    .unwrap();
    let verdict = store(&home.root, "s");
    assert_eq!(verdict.status, Status::Error, "{verdict:?}");
    assert_eq!(verdict.check, Some("store.mount_holders"));
    let rows = holders(&verdict);
    assert_eq!(rows.len(), 1, "{verdict:?}");
    assert_eq!(rows[0].get_text("operation"), Some(op_hex(0x48).as_str()));
    assert_eq!(rows[0].get_text("sandbox"), Some("sb"));
    assert_eq!(rows[0].get_text("liveness"), Some("dead"));
    let remedy = verdict.remedy.clone().expect("the proven remedy");
    assert_eq!(remedy.id, REMEDY);
    assert_eq!(
        remedy.proven_by,
        "tests/standalone/doctor_remedy_proofs.rs::store_mount_holders_settle_release"
    );
    assert_eq!(remedy.safety(), Safety::Disruptive);
    let actions: Vec<_> = (remedy.steps.iter())
        .map(|step| {
            assert_eq!(step.call, CALL);
            assert_eq!(step.args.get_text("project"), Some("s/app"));
            assert_eq!(step.args.get_text("branch"), Some("main"));
            assert_eq!(step.args.get_text("op"), Some(op_hex(0x48).as_str()));
            step.args.get_text("action").unwrap().to_owned()
        })
        .collect();
    assert_eq!(actions, ["settle", "release"]);
    assert!(remedy.impact.contains("Sandbox sb"), "{remedy:?}");
    assert!(verdict.no_fix_reason.is_none());
}

#[test]
fn an_uncertain_holder_keeps_its_custody_and_has_no_release_remedy() {
    let home = Home::new("restore");
    if !native_store(&home.root, "s") {
        return;
    }
    sandbox(&home.root, "sb", "docker", &home.generation(20), false);
    hold(
        &home.root,
        "s",
        0x58,
        ("sb", "docker"),
        &home.generation(20),
    );
    // The home was restored to an older place generation. The newer
    // holder can still be active, even though its authority differs.
    sandbox(&home.root, "sb", "docker", &home.generation(10), false);
    let verdict = store(&home.root, "s");
    unfixed(&verdict, Status::Error, "store.mount_holders");
    let rows = holders(&verdict);
    assert_eq!(rows.len(), 1, "{verdict:?}");
    assert_eq!(rows[0].get_text("operation"), Some(op_hex(0x58).as_str()));
    assert_eq!(rows[0].get_text("liveness"), Some("uncertain"));
}

/// A holder of a Sandbox this home still records, at its generation, is
/// a healthy Workspace's: never reported.
#[test]
fn a_live_holder_of_this_home_is_not_reported() {
    let home = Home::new("live");
    if !native_store(&home.root, "s") {
        return;
    }
    let generation = home.generation(20);
    sandbox(&home.root, "dk", "docker", &generation, false);
    hold(&home.root, "s", 0x21, ("dk", "docker"), &generation);
    assert_eq!(store(&home.root, "s"), Verdict::ok());
}

/// Holders of Sandboxes this home never recorded are another home's on a
/// shared Store: a notice, which only that home can judge.
#[test]
fn another_homes_holders_are_a_notice() {
    let home = Home::new("foreign");
    if !native_store(&home.root, "s") {
        return;
    }
    hold(
        &home.root,
        "s",
        0x31,
        ("theirs", "box"),
        "p1:ffff.sandbox:1:aa",
    );
    let verdict = store(&home.root, "s");
    unfixed(&verdict, Status::Notice, "store.mount_holders");
    let rows = holders(&verdict);
    assert_eq!(rows.len(), 1, "{verdict:?}");
    assert_eq!(rows[0].get_text("sandbox"), Some("theirs"));
    assert_eq!(rows[0].get("liveness"), Some(&SdkValue::Null));
}

#[test]
fn more_than_64_holders_are_not_checked() {
    let home = Home::new("many");
    if !native_store(&home.root, "s") {
        return;
    }
    for op in 1..=65u8 {
        hold(
            &home.root,
            "s",
            op,
            ("theirs", "box"),
            "p1:ffff.sandbox:1:aa",
        );
    }
    let verdict = store(&home.root, "s");
    assert_eq!(verdict.status, Status::NotChecked, "{verdict:?}");
    assert_eq!(verdict.check, Some("store.mount_holders"));
    assert_eq!(verdict.reason, Some(Reason::Incomplete));
}

/// Store `s`'s record with `op` and `leftovers` (stopfix J3).
fn left_behind(home: &Path, op: Option<SdkValue>, leftovers: Vec<SdkValue>) {
    use layerfs_store::admin::record::store::StoreRecord;
    let mut record = StoreRecord::read(home, "s").unwrap().unwrap();
    if let Some(op) = op {
        record = record.with("op", op);
    }
    record = (record.with("leftovers", SdkValue::List(leftovers))).with(
        "last_transfer",
        SdkValue::map([
            ("call", t("store.move")),
            ("from", t("dev")),
            ("to", t(layerfs_home::names::HOST_MACHINE)),
            ("bytes", SdkValue::Int(4096)),
        ]),
    );
    record.write(home).unwrap();
}

fn leftover(kind: &str, on: &str) -> SdkValue {
    SdkValue::map([
        ("kind", t(kind)),
        ("on", t(on)),
        ("by", t("op-dead")),
        ("at", SdkValue::Int(1_700_000_000_000)),
    ])
}

#[test]
fn a_dead_operation_and_leftovers_are_a_warning_that_names_the_call_and_changes_nothing() {
    use layerfs_home::record::intent::Op;
    let home = Home::new("left");
    if !native_store(&home.root, "s") {
        return;
    }
    let here = (layerfs_store::admin::record::store::StoreRecord::read(&home.root, "s"))
        .unwrap()
        .unwrap()
        .machine()
        .unwrap();
    let dead = Op::begin("store.upgrade", "convert", SdkValue::Null)
        .unwrap()
        .unowned()
        .as_uncertain();
    let rows = vec![
        leftover("restore_staging", &here),
        leftover("partial", &here),
        leftover("store_copy", "dev"),
    ];
    left_behind(&home.root, Some(dead.to_record().clone()), rows);
    let incoming = paths::store_file(&home.root, "s").with_file_name("store.sqlite.incoming");
    std::fs::write(&incoming, b"partial").unwrap();
    let record = paths::store_record(&home.root, "s");
    let before = std::fs::read(&record).unwrap();

    let verdict = store(&home.root, "s");
    unfixed(&verdict, Status::Warning, "store.leftovers");
    let op = verdict.evidence.get("op").cloned().unwrap_or_default();
    assert_eq!(op.get_text("name"), Some("store.upgrade"), "{verdict:?}");
    assert_eq!(op.get_text("phase"), Some("convert"), "{verdict:?}");
    assert_eq!(op.get_text("id"), Some(dead.id()), "{verdict:?}");
    assert_eq!(op.get_text("standing"), Some("unresolved"), "{verdict:?}");
    assert_eq!(text(&verdict, "settled_by"), Some("store.compact"));
    assert_eq!(text(&verdict, "cleaned_by"), Some("store.compact"));
    // the rows and sizes `store get` shows: the move's bytes for its copy,
    // the file's for a partial copy here, none for a restore folder
    let Some(SdkValue::List(shown)) = verdict.evidence.get("leftovers") else {
        panic!("{verdict:?}");
    };
    let sizes: Vec<(&str, &str, Option<i64>)> = (shown.iter())
        .map(|row| {
            let kind = row.get_text("kind").unwrap_or_default();
            (
                kind,
                row.get_text("on").unwrap_or_default(),
                row.get_int("size"),
            )
        })
        .collect();
    assert_eq!(
        sizes,
        [
            ("restore_staging", here.as_str(), None),
            ("partial", here.as_str(), Some(7)),
            ("store_copy", "dev", Some(4096)),
        ],
        "{verdict:?}"
    );
    assert_eq!(verdict.evidence.get_int("leftover_bytes"), Some(4103));
    let get = layerfs_store::admin::status::get::leftovers_shown(
        &home.root,
        &layerfs_store::admin::record::store::StoreRecord::read(&home.root, "s")
            .unwrap()
            .unwrap(),
    );
    assert_eq!(verdict.evidence.get("leftovers"), Some(&get.0));
    let message = verdict.message.clone().unwrap_or_default();
    assert!(message.contains("layerfs store compact s"), "{message}");
    let why = verdict.no_fix_reason.clone().unwrap_or_default();
    assert!(why.contains("layerfs store compact s"), "{why}");
    // read-only: the record and the bytes are as they were
    assert_eq!(std::fs::read(&record).unwrap(), before);
    assert!(incoming.exists());
}

#[test]
fn a_running_operation_and_a_settled_one_are_no_leftover_finding() {
    use layerfs_home::record::intent::Op;
    let home = Home::new("running");
    if !native_store(&home.root, "s") {
        return;
    }
    // this process runs it: not dead, and nothing is left
    let mine = Op::begin("store.compact", "build", SdkValue::Null).unwrap();
    left_behind(&home.root, Some(mine.to_record().clone()), Vec::new());
    let verdict = store(&home.root, "s");
    assert_ne!(verdict.check, Some("store.leftovers"), "{verdict:?}");
    // a dead one settled into `last_op` is history, not a finding
    let record = layerfs_store::admin::record::store::StoreRecord::read(&home.root, "s")
        .unwrap()
        .unwrap();
    let settled = record.without("op").with(
        "last_op",
        SdkValue::map([
            ("name", t("store.compact")),
            ("phase", t("build")),
            ("at", SdkValue::Int(1)),
            ("outcome", t("stopped")),
        ]),
    );
    settled.write(&home.root).unwrap();
    assert_eq!(store(&home.root, "s"), Verdict::ok());
}
