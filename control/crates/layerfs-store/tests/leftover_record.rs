//! Recorded `leftovers`, `settle::visible`, and `StoreRecord` unknown-field
//! preservation across reads and rewrites (#225 step 2e).
use layerfs_home::disk::{self, paths, write_entity};
use layerfs_protocol::sdk::SdkValue;
#[cfg(unix)]
use layerfs_store::admin::record::settle;
use layerfs_store::admin::record::store::{StoreRecord, LEFTOVERS};
use std::path::PathBuf;

#[cfg(unix)]
#[path = "support/not_run.rs"]
mod not_run;

static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn new_home(tag: &str) -> PathBuf {
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!(
        "layerfs-leftover-record-{tag}-{}-{n}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    disk::open(&root).unwrap();
    root
}

#[cfg(unix)]
#[test]
fn concurrent_missing_answers_respect_the_cap_and_preserve_unknowns() {
    use layerfs_home::reply::outcome::refused;
    use layerfs_store::admin::host_worker::retained::{keep, retained, retained_dir, RETAINED_CAP};
    let home = new_home("retained-cap");
    let dir = retained_dir(&home);
    disk::private_dir(&dir).unwrap();
    for n in 1..RETAINED_CAP {
        std::fs::write(dir.join(format!("{n}.json")), r#"{"kind":"uncertain"}"#).unwrap();
    }
    let gate = std::sync::Barrier::new(2);
    let save = |id: &str| {
        gate.wait();
        keep(&home, id, &SdkValue::Null, Err(&refused("Unknown", "lost")))
    };
    std::thread::scope(|scope| {
        let first = scope.spawn(|| save("left"));
        let second = save("right");
        assert_ne!(first.join().unwrap().is_ok(), second.is_ok());
    });
    assert_eq!(retained(&home, 0).unwrap().0, RETAINED_CAP);
    assert!(!dir.join(".left.part").exists());
    assert!(!dir.join(".right.part").exists());
    std::fs::remove_dir_all(home).unwrap();
}

#[cfg(unix)]
#[test]
fn one_request_id_never_claims_a_different_write_outcome() {
    use layerfs_home::reply::outcome::refused;
    use layerfs_store::admin::host_worker::retained::{keep, retained, retained_dir};
    let home = new_home("retained");
    let request = SdkValue::Null;
    let unknown = refused("Unknown", "lost reply");
    let commit = SdkValue::map([("kind", SdkValue::text("Committed"))]);
    let mixed = SdkValue::map([
        ("kind", SdkValue::text("Committed")),
        ("code", SdkValue::text("Unknown")),
    ]);
    assert_eq!(
        keep(&home, "mixed", &request, Ok(&mixed)).unwrap_err().code,
        "InvalidInput"
    );
    keep(&home, "first", &request, Err(&unknown)).unwrap();
    assert_eq!(
        keep(&home, "first", &request, Ok(&commit))
            .unwrap_err()
            .code,
        "Conflict"
    );
    let part = retained_dir(&home).join(".second.part");
    std::fs::write(&part, b"in flight").unwrap();
    assert!(keep(&home, "second", &request, Err(&unknown)).is_err());
    assert_eq!(std::fs::read(part).unwrap(), b"in flight");
    keep(&home, "third", &request, Ok(&commit)).unwrap();
    let (count, records) = retained(&home, 3).unwrap();
    assert_eq!(count, 2);
    assert_eq!(records[0].get_text("kind"), Some("uncertain"));
    assert_eq!(records[1].get_text("kind"), Some("undelivered"));
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn store_record_preserves_unknown_top_level_fields_and_decodes_all_leftover_kinds() {
    let home = new_home("preserve");
    let raw = SdkValue::map([
        ("name", SdkValue::text("shop")),
        ("kind", SdkValue::text("sqlite")),
        ("machine", SdkValue::text(layerfs_home::names::HOST_MACHINE)),
        (
            "future_flag",
            SdkValue::map([("nested", SdkValue::Bool(true))]),
        ),
        (
            LEFTOVERS,
            SdkValue::List(vec![
                SdkValue::map([
                    ("kind", SdkValue::text("store_copy")),
                    ("on", SdkValue::text("box")),
                    ("by", SdkValue::text("op-1")),
                    ("at", SdkValue::Int(100)),
                    ("extra_entry_field", SdkValue::text("kept")),
                ]),
                SdkValue::map([
                    ("kind", SdkValue::text("backup_staged")),
                    ("on", SdkValue::text("bucket")),
                    ("by", SdkValue::text("op-2")),
                    ("at", SdkValue::Int(200)),
                ]),
                SdkValue::map([
                    ("kind", SdkValue::text("future_residue")),
                    ("on", SdkValue::text("gpu-box")),
                    ("by", SdkValue::text("op-3")),
                    ("at", SdkValue::Int(300)),
                ]),
            ]),
        ),
    ]);
    write_entity(&paths::store_record(&home, "shop"), &raw).unwrap();

    let updated = StoreRecord::read(&home, "shop")
        .unwrap()
        .unwrap()
        .with("note", SdkValue::text("edited"))
        .without("nonexistent");
    updated.write(&home).unwrap();

    let reloaded = StoreRecord::read(&home, "shop").unwrap().unwrap();
    assert_eq!(
        reloaded.field("future_flag").and_then(|v| v.get("nested")),
        Some(&SdkValue::Bool(true))
    );
    assert_eq!(reloaded.text("note"), Some("edited"));

    let entries = reloaded.leftovers();
    assert_eq!(entries.len(), 3);
    assert_eq!(entries[0].kind, "store_copy");
    assert_eq!(entries[1].kind, "backup_staged");
    assert_eq!(entries[2].kind, "future_residue");
    assert_eq!(
        reloaded.field(LEFTOVERS).and_then(|v| match v {
            SdkValue::List(items) => items.first().and_then(|i| i.get_text("extra_entry_field")),
            _ => None,
        }),
        Some("kept")
    );
    let _ = std::fs::remove_dir_all(&home);
}

#[cfg(unix)]
#[test]
fn visible_leftovers_surfaces_recorded_stale_pull_and_legacy_entries_without_duplication() {
    let host = layerfs_home::names::HOST_MACHINE;
    let dead_pull = SdkValue::map([
        ("id", SdkValue::text("op-pull-send")),
        ("name", SdkValue::text("store.move")),
        ("phase", SdkValue::text("send")),
        (
            "args",
            SdkValue::map([
                ("from", SdkValue::text("box")),
                ("to", SdkValue::text(host)),
            ]),
        ),
        ("owner", SdkValue::map([("pid", SdkValue::Int(99_999_999))])),
        ("started", SdkValue::Int(1)),
        ("updated", SdkValue::Int(1)),
        ("uncertain", SdkValue::Bool(false)),
    ]);
    let record = StoreRecord::from_record(
        "shop",
        SdkValue::map([
            ("name", SdkValue::text("shop")),
            ("kind", SdkValue::text("sqlite")),
            ("machine", SdkValue::text("box")),
            ("op", dead_pull),
            ("incoming_on", SdkValue::text(host)),
            (
                LEFTOVERS,
                SdkValue::List(vec![
                    SdkValue::map([
                        ("kind", SdkValue::text("restore_staging")),
                        ("on", SdkValue::text("box")),
                        ("by", SdkValue::text("op-restore")),
                        ("at", SdkValue::Int(400)),
                    ]),
                    SdkValue::map([
                        ("kind", SdkValue::text("compaction")),
                        ("on", SdkValue::text("box")),
                        ("by", SdkValue::text("op-compact")),
                        ("at", SdkValue::Int(500)),
                    ]),
                ]),
            ),
        ]),
    );

    let visible = settle::visible(&record);
    assert_eq!(visible.len(), 3, "{visible:?}");
    assert!(visible
        .iter()
        .any(|v| v.kind == "partial" && v.on == host && v.by.as_deref() == Some("op-pull-send")));
    assert!(visible
        .iter()
        .any(|v| v.kind == "restore_staging" && v.on == "box"));
    assert!(visible
        .iter()
        .any(|v| v.kind == "compaction" && v.on == "box"));

    // While an active operation holds its id, its own leftover entry stays hidden.
    let live_owner = SdkValue::map([
        ("id", SdkValue::text("op-compact")),
        ("name", SdkValue::text("store.compact")),
        ("phase", SdkValue::text("build")),
        (
            "owner",
            SdkValue::map([("pid", SdkValue::Int(i64::from(std::process::id())))]),
        ),
        ("started", SdkValue::Int(1)),
        ("updated", SdkValue::Int(1)),
        ("uncertain", SdkValue::Bool(false)),
    ]);
    let running = record.without("op").with("op", live_owner);
    let visible_running = settle::visible(&running);
    assert!(
        visible_running
            .iter()
            .all(|v| v.by.as_deref() != Some("op-compact")),
        "{visible_running:?}"
    );
}

#[cfg(unix)]
mod q78_settle_attempt_and_last_op {
    use layerfs_home::disk::{self, paths, write_entity};
    use layerfs_protocol::sdk::SdkValue;
    use layerfs_store::admin::record::intent;
    use layerfs_store::admin::record::settle::settle_dead;
    use layerfs_store::admin::record::store::{StoreRecord, LAST_OP};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    fn new_home(tag: &str) -> PathBuf {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("layerfs-q78-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        disk::open(&root).unwrap();
        root
    }

    fn backup_op(name: &str, phase: &str, uncertain: bool, staged: Option<(u64, u64)>) -> SdkValue {
        let mut args = vec![
            ("bucket", SdkValue::text("b1")),
            ("file", SdkValue::text("shop")),
        ];
        if let Some((dev, ino)) = staged {
            args.push((
                "staged",
                SdkValue::map([
                    ("dev", SdkValue::text(dev.to_string())),
                    ("ino", SdkValue::text(ino.to_string())),
                ]),
            ));
        }
        SdkValue::map([
            ("id", SdkValue::text("op-dead-1")),
            ("name", SdkValue::text(name)),
            ("phase", SdkValue::text(phase)),
            ("args", layerfs_home::reply::values::map_of(args)),
            ("owner", SdkValue::map([("pid", SdkValue::Int(99_999_999))])),
            ("started", SdkValue::Int(1)),
            ("updated", SdkValue::Int(1)),
            ("uncertain", SdkValue::Bool(uncertain)),
        ])
    }

    fn write_store_with_op(home: &Path, op: SdkValue) {
        disk::private_dir(&paths::store_dir(home, "shop")).unwrap();
        std::fs::write(paths::store_file(home, "shop"), b"store").unwrap();
        let raw = SdkValue::map([
            ("name", SdkValue::text("shop")),
            ("kind", SdkValue::text("sqlite")),
            ("machine", SdkValue::text(layerfs_home::names::HOST_MACHINE)),
            (
                "backups",
                SdkValue::map([(
                    "b1",
                    SdkValue::map([
                        ("file", SdkValue::text("shop")),
                        (
                            "sending",
                            SdkValue::map([
                                ("file", SdkValue::text("shop")),
                                ("at", SdkValue::Int(10)),
                                ("bytes", SdkValue::Int(5)),
                                ("sha256", SdkValue::text("00".repeat(32))),
                            ]),
                        ),
                    ]),
                )]),
            ),
            ("op", op),
        ]);
        write_entity(&paths::store_record(home, "shop"), &raw).unwrap();
    }

    #[test]
    fn malformed_operation_cannot_be_replaced_by_maintenance() {
        let op = backup_op(intent::BACKUP, "snapshot", true, None);
        for malformed in [
            SdkValue::text("invalid"),
            disk::with_field(op.clone(), "id", SdkValue::Null),
            disk::with_field(op.clone(), "owner", SdkValue::text("invalid")),
            disk::with_field(
                op.clone(),
                "owner",
                SdkValue::map([("pid", SdkValue::Null)]),
            ),
            disk::with_field(
                op.clone(),
                "owner",
                SdkValue::map([("pid", SdkValue::Int(0))]),
            ),
            disk::with_field(
                op.clone(),
                "owner",
                SdkValue::map([("pid", SdkValue::Int(i64::from(i32::MAX) + 1))]),
            ),
            disk::with_field(op, "uncertain", SdkValue::Int(1)),
        ] {
            let home = new_home("malformed-op");
            write_store_with_op(&home, malformed);
            let before = StoreRecord::of(&home, "shop").unwrap();
            let read = settle_dead(&home, "shop").unwrap().unwrap();
            assert_eq!(read.to_record(), before.to_record());
            let args = SdkValue::Null;
            let mark = intent::mark(&home, "shop", intent::COMPACT, "mark", args.clone());
            assert!(mark.unwrap().is_none());
            let begin = intent::begin(&home, "shop", intent::REMOVE, "check", args);
            assert_eq!(begin.unwrap_err().code, "InvalidInput");
            let after = StoreRecord::of(&home, "shop").unwrap();
            assert_eq!(after.to_record(), before.to_record());
            std::fs::remove_dir_all(home).unwrap();
        }
    }

    #[test]
    fn future_operation_keeps_its_evidence_until_a_reader_understands_it() {
        let home = new_home("future-op");
        write_store_with_op(&home, backup_op("store.future", "publish", true, None));
        let before = StoreRecord::of(&home, "shop").unwrap();
        let read = settle_dead(&home, "shop").unwrap().unwrap();
        let after = StoreRecord::of(&home, "shop").unwrap();
        assert_eq!(read.to_record(), before.to_record());
        assert_eq!(after.to_record(), before.to_record());
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn fixed_backup_slots_do_not_need_a_cleanup_record() {
        for machine in [layerfs_home::names::HOST_MACHINE, "docker"] {
            let home = new_home("snapshot-slots");
            let op = backup_op(intent::BACKUP, "snapshot", false, None);
            write_store_with_op(&home, op);
            StoreRecord::of(&home, "shop")
                .unwrap()
                .with("machine", SdkValue::text(machine))
                .write(&home)
                .unwrap();
            let settled = settle_dead(&home, "shop").unwrap().unwrap();
            assert!(settled.leftovers().is_empty());
            assert_eq!(attempt_error(&settled), "stopped in phase snapshot");
            std::fs::remove_dir_all(home).unwrap();
        }
    }

    #[test]
    fn snapshot_cleanup_follows_the_original_worker_after_a_move() {
        let home = new_home("snapshot-worker");
        let op = backup_op(intent::BACKUP, "snapshot", false, None);
        let args = disk::with_field(
            op.get("args").unwrap().clone(),
            "staged_on",
            SdkValue::text("docker"),
        );
        write_store_with_op(&home, disk::with_field(op, "args", args));
        let settled = settle_dead(&home, "shop").unwrap().unwrap();
        let left = layerfs_store::admin::record::settle::leftovers(&settled);
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].on, "docker");
        assert_eq!(attempt_error(&settled), "stopped in phase snapshot");
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn legacy_install_without_staged_identity_never_infers_a_rename_from_heads() {
        let home = new_home("unproven-rename");
        write_store_with_op(&home, backup_op(intent::RESTORE, "install", true, None));
        let settled = settle_dead(&home, "shop").unwrap().unwrap();
        assert_eq!(
            attempt_error(&settled),
            "its outcome is not known: its process ended in phase install"
        );
        assert_eq!(
            std::fs::read(paths::store_file(&home, "shop")).unwrap(),
            b"store"
        );
        std::fs::remove_dir_all(home).unwrap();
    }

    fn attempt_error(record: &StoreRecord) -> String {
        record
            .link("b1")
            .unwrap()
            .to_record()
            .get("attempt")
            .and_then(|a| a.get_text("error"))
            .unwrap()
            .to_owned()
    }

    #[test]
    fn stopped_backup_and_restore_settle_stopped_attempt_error_while_uncertain_keeps_unknown() {
        let home_stopped = new_home("create-stopped");
        write_store_with_op(
            &home_stopped,
            backup_op(intent::BACKUP, "upload", false, None),
        );
        let settled = settle_dead(&home_stopped, "shop").unwrap().unwrap();
        assert_eq!(attempt_error(&settled), "stopped in phase upload");
        assert_eq!(
            settled.field(LAST_OP).and_then(|v| v.get_text("outcome")),
            Some("stopped")
        );
        let _ = std::fs::remove_dir_all(&home_stopped);

        let home_unknown = new_home("create-unknown");
        write_store_with_op(
            &home_unknown,
            backup_op(intent::BACKUP, "upload", true, None),
        );
        let settled = settle_dead(&home_unknown, "shop").unwrap().unwrap();
        assert_eq!(
            attempt_error(&settled),
            "its outcome is not known: its process ended in phase upload"
        );
        let _ = std::fs::remove_dir_all(&home_unknown);

        // Restore killed in install with a non-matching staged (dev, ino): proved not installed.
        let home_restore_install = new_home("restore-install");
        write_store_with_op(
            &home_restore_install,
            backup_op(intent::RESTORE, "install", true, Some((u64::MAX, u64::MAX))),
        );
        let settled = settle_dead(&home_restore_install, "shop").unwrap().unwrap();
        assert_eq!(attempt_error(&settled), "stopped in phase install");
        let _ = std::fs::remove_dir_all(&home_restore_install);

        // Restore that ended Unknown in download stays "its outcome is not known".
        let home_restore_unknown = new_home("restore-unknown");
        if let Err(refusal) =
            layerfs_store::backend::sqlite::create::create(&home_restore_unknown, "shop", None)
        {
            if refusal.code == "Unsupported" {
                let _ = std::fs::remove_dir_all(&home_restore_unknown);
                return;
            }
            panic!("create: {refusal:?}");
        }
        let heads =
            layerfs_store::backup::copy::heads(&paths::store_file(&home_restore_unknown, "shop"))
                .unwrap();
        let heads_hex = layerfs_protocol::sdk::hex(&heads);
        let mut rec = StoreRecord::of(&home_restore_unknown, "shop").unwrap();
        rec = rec
            .with(
                "backups",
                SdkValue::map([(
                    "b1",
                    SdkValue::map([
                        ("file", SdkValue::text("shop")),
                        ("heads", SdkValue::text(&heads_hex)),
                    ]),
                )]),
            )
            .with("op", backup_op(intent::RESTORE, "download", true, None));
        rec.write(&home_restore_unknown).unwrap();
        let settled = settle_dead(&home_restore_unknown, "shop").unwrap().unwrap();
        assert_eq!(
            attempt_error(&settled),
            "its outcome is not known: its process ended in phase download"
        );
        let _ = std::fs::remove_dir_all(&home_restore_unknown);

        let home_legacy_install = new_home("restore-legacy-install");
        if let Err(refusal) =
            layerfs_store::backend::sqlite::create::create(&home_legacy_install, "shop", None)
        {
            if refusal.code == "Unsupported" {
                let _ = std::fs::remove_dir_all(&home_legacy_install);
                return;
            }
            panic!("create: {refusal:?}");
        }
        let legacy_heads =
            layerfs_store::backup::copy::heads(&paths::store_file(&home_legacy_install, "shop"))
                .unwrap();
        let legacy_hex = layerfs_protocol::sdk::hex(&legacy_heads);
        StoreRecord::of(&home_legacy_install, "shop")
            .unwrap()
            .with(
                "backups",
                SdkValue::map([(
                    "b1",
                    SdkValue::map([
                        ("file", SdkValue::text("shop")),
                        ("heads", SdkValue::text(&legacy_hex)),
                    ]),
                )]),
            )
            .with("op", backup_op(intent::RESTORE, "install", true, None))
            .write(&home_legacy_install)
            .unwrap();
        let settled = settle_dead(&home_legacy_install, "shop").unwrap().unwrap();
        assert_eq!(
            attempt_error(&settled),
            "its outcome is not known: its process ended in phase install"
        );
        let _ = std::fs::remove_dir_all(&home_legacy_install);

        // Non-uncertain restore stopped at `install` before rename must settle
        // BeforeKnown (`stopped in phase install`) even when no matching bucket
        // heads exist on the existing Store.
        let home_install_stopped = new_home("restore-install-non-uncertain");
        if let Err(refusal) =
            layerfs_store::backend::sqlite::create::create(&home_install_stopped, "shop", None)
        {
            if refusal.code == "Unsupported" {
                let _ = std::fs::remove_dir_all(&home_install_stopped);
                return;
            }
            panic!("create: {refusal:?}");
        }
        StoreRecord::of(&home_install_stopped, "shop")
            .unwrap()
            .with("op", backup_op(intent::RESTORE, "install", false, None))
            .write(&home_install_stopped)
            .unwrap();
        let settled = settle_dead(&home_install_stopped, "shop").unwrap().unwrap();
        assert_eq!(attempt_error(&settled), "stopped in phase install");
        assert_eq!(
            settled.field(LAST_OP).and_then(|v| v.get_text("phase")),
            Some("install")
        );
        let _ = std::fs::remove_dir_all(&home_install_stopped);
    }

    #[test]
    fn finish_clears_same_call_last_op_and_preserves_other_calls() {
        let home = new_home("finish-last-op");
        let dead_backup = intent::begin(&home, "shop", intent::BACKUP, "upload", SdkValue::Null);
        assert!(dead_backup.is_err());

        write_store_with_op(&home, backup_op(intent::BACKUP, "upload", false, None));
        let settled = settle_dead(&home, "shop").unwrap().unwrap();
        assert_eq!(
            settled.field(LAST_OP).and_then(|v| v.get_text("name")),
            Some(intent::BACKUP)
        );

        let compact =
            intent::begin(&home, "shop", intent::COMPACT, "build", SdkValue::Null).unwrap();
        intent::finish(&home, "shop", &compact).unwrap();
        let after_other = StoreRecord::of(&home, "shop").unwrap();
        assert_eq!(
            after_other.field(LAST_OP).and_then(|v| v.get_text("name")),
            Some(intent::BACKUP),
            "completing a different call must keep backup.create's last_op"
        );

        let backup =
            intent::begin(&home, "shop", intent::BACKUP, "upload", SdkValue::Null).unwrap();
        intent::finish(&home, "shop", &backup).unwrap();
        let after_same = StoreRecord::of(&home, "shop").unwrap();
        assert!(
            after_same.field(LAST_OP).is_none(),
            "completing the same call must clear its last_op: {:?}",
            after_same.to_record()
        );
        let _ = std::fs::remove_dir_all(&home);
    }
}

/// The settle core on Store records (stopfix J1): A3, B3, D2, and the
/// `project.init` A4 path.
#[cfg(unix)]
mod settle_core {
    use layerfs_home::disk::{self, paths, write_entity};
    use layerfs_home::names::HOST_MACHINE;
    use layerfs_home::record::intent::Op;
    use layerfs_home::reply::outcome::refused;
    use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
    use layerfs_store::admin::record::intent;
    use layerfs_store::admin::record::settle::{leftovers, settle_dead, Kind};
    use layerfs_store::admin::record::store::{StoreRecord, LAST_OP};
    use layerfs_store::data::project::record::intent as project_intent;
    use layerfs_store::data::project::record::project::ProjectRecord;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    fn new_home(tag: &str) -> PathBuf {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("layerfs-core-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        disk::open(&root).unwrap();
        root
    }

    /// An `op` of `name` at `phase` whose owner is gone.
    fn dead(name: &str, phase: &str, args: SdkValue) -> SdkValue {
        SdkValue::map([
            ("id", SdkValue::text("op-dead")),
            ("name", SdkValue::text(name)),
            ("phase", SdkValue::text(phase)),
            ("args", args),
            ("owner", SdkValue::map([("pid", SdkValue::Int(99_999_999))])),
            ("started", SdkValue::Int(1)),
            ("updated", SdkValue::Int(1)),
            ("uncertain", SdkValue::Bool(false)),
        ])
    }

    fn store(home: &Path, machine: &str, op: Option<SdkValue>) {
        let mut fields = vec![
            ("name", SdkValue::text("shop")),
            ("kind", SdkValue::text("sqlite")),
            ("machine", SdkValue::text(machine)),
        ];
        if let Some(op) = op {
            fields.push(("op", op));
        }
        let fields = fields.into_iter().map(|(k, v)| (k.to_owned(), v)).collect();
        write_entity(&paths::store_record(home, "shop"), &SdkValue::Map(fields)).unwrap();
    }

    #[test]
    fn a_missing_move_endpoint_proves_neither_outcome() {
        for args in [
            SdkValue::Null,
            SdkValue::map([("from", SdkValue::text(HOST_MACHINE))]),
            SdkValue::map([("to", SdkValue::text("box"))]),
        ] {
            let home = new_home("incomplete-move");
            store(
                &home,
                HOST_MACHINE,
                Some(dead(intent::MOVE, "install", args)),
            );
            let before = StoreRecord::of(&home, "shop").unwrap();
            let after = settle_dead(&home, "shop").unwrap().unwrap();
            assert_eq!(after.to_record(), before.to_record());
            assert_eq!(
                StoreRecord::of(&home, "shop").unwrap().to_record(),
                before.to_record()
            );
            std::fs::remove_dir_all(home).unwrap();
        }
    }

    #[test]
    fn only_a_matching_move_migrates_the_legacy_partial_hint() {
        for (hint, remaining) in [("box", None), ("tower", Some("tower"))] {
            let home = new_home("legacy-partial");
            let route = SdkValue::map([
                ("from", SdkValue::text(HOST_MACHINE)),
                ("to", SdkValue::text("box")),
            ]);
            store(&home, HOST_MACHINE, Some(dead(intent::MOVE, "send", route)));
            let original = StoreRecord::of(&home, "shop")
                .unwrap()
                .with("incoming_on", SdkValue::text(hint))
                .with("future", SdkValue::Int(7));
            original.write(&home).unwrap();
            let _ = layerfs_store::admin::record::settle::visible(&original);
            let current = StoreRecord::of(&home, "shop").unwrap();
            assert_eq!(current.to_record(), original.to_record());
            settle_dead(&home, "shop").unwrap();
            let saved = StoreRecord::of(&home, "shop").unwrap();
            assert_eq!(saved.to_record().get_text("incoming_on"), remaining);
            assert_eq!(saved.to_record().get_int("future"), Some(7));
            let left = leftovers(&saved);
            assert_eq!(left.len(), 1);
            assert_eq!(left[0].kind, Kind::Partial);
            assert_eq!(left[0].on, "box");
            assert_eq!(left[0].by, "op-dead");
            let _ = std::fs::remove_dir_all(home);
        }
    }

    #[test]
    fn migrating_a_move_keeps_each_existing_transfer_id_and_its_fields() {
        let home = new_home("mixed-partials");
        let route = SdkValue::map([
            ("from", SdkValue::text(HOST_MACHINE)),
            ("to", SdkValue::text("box")),
        ]);
        store(&home, HOST_MACHINE, Some(dead(intent::MOVE, "send", route)));
        let row = |id| {
            SdkValue::map([
                ("kind", SdkValue::text("partial")),
                ("on", SdkValue::text("box")),
                ("by", SdkValue::text(id)),
                ("at", SdkValue::Int(37)),
                ("future", SdkValue::Bool(true)),
            ])
        };
        let rows = SdkValue::List(vec![row("prior"), row("op-dead")]);
        let record = StoreRecord::of(&home, "shop")
            .unwrap()
            .with("incoming_on", SdkValue::text("box"))
            .with("leftovers", rows.clone());
        record.write(&home).unwrap();

        let saved = settle_dead(&home, "shop").unwrap().unwrap();
        assert!(saved.op().is_none());
        assert!(saved.field("incoming_on").is_none());
        assert_eq!(saved.field("leftovers"), Some(&rows));
        let again = settle_dead(&home, "shop").unwrap().unwrap();
        assert_eq!(again.to_record(), saved.to_record());
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn an_old_retirement_flag_cannot_recreate_a_completed_copy() {
        let home = new_home("mixed-retire");
        let route = SdkValue::map([
            ("from", SdkValue::text("box")),
            ("to", SdkValue::text(HOST_MACHINE)),
            ("by", SdkValue::text("original")),
            ("retired", SdkValue::Bool(false)),
        ]);
        store(
            &home,
            HOST_MACHINE,
            Some(dead(intent::MOVE, "retire", route.clone())),
        );
        let record = StoreRecord::of(&home, "shop")
            .unwrap()
            .with("last_transfer", route);
        record.write(&home).unwrap();
        assert!(layerfs_store::admin::record::settle::visible(&record).is_empty());
        let saved = settle_dead(&home, "shop").unwrap().unwrap();
        assert!(saved.op().is_none());
        assert!(leftovers(&saved).is_empty());
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn a_legacy_retirement_hint_cannot_become_a_cleanup_operation_id() {
        let home = new_home("legacy-retire");
        let route = SdkValue::map([
            ("from", SdkValue::text("box")),
            ("to", SdkValue::text(HOST_MACHINE)),
            ("retired", SdkValue::Bool(false)),
        ]);
        store(
            &home,
            HOST_MACHINE,
            Some(dead(intent::MOVE, "retire", route.clone())),
        );
        let record = StoreRecord::of(&home, "shop")
            .unwrap()
            .with("last_transfer", route.clone());
        record.write(&home).unwrap();
        let saved = settle_dead(&home, "shop").unwrap().unwrap();
        assert!(saved.op().is_none());
        assert_eq!(saved.field("last_transfer"), Some(&route));
        assert!(leftovers(&saved).is_empty());
        for view in [record, saved] {
            let visible = layerfs_store::admin::record::settle::visible(&view);
            assert_eq!(visible.len(), 1);
            assert_eq!(visible[0].on, "box");
            assert!(visible[0].by.is_none());
        }
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn killed_retire_preserves_the_original_copy_id_once() {
        let home = new_home("retire-twice");
        let route = SdkValue::map([
            ("from", SdkValue::text("box")),
            ("to", SdkValue::text(HOST_MACHINE)),
            ("retired", SdkValue::Bool(false)),
        ]);
        store(
            &home,
            HOST_MACHINE,
            Some(dead(intent::MOVE, "retire", route.clone())),
        );
        let copy = SdkValue::map([
            ("kind", SdkValue::text("store_copy")),
            ("on", SdkValue::text("box")),
            ("by", SdkValue::text("original")),
            ("at", SdkValue::Int(42)),
        ]);
        let record = StoreRecord::of(&home, "shop")
            .unwrap()
            .with("last_transfer", route)
            .with("leftovers", SdkValue::List(vec![copy]));
        record.write(&home).unwrap();
        let visible = layerfs_store::admin::record::settle::visible(&record);
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].by.as_deref(), Some("original"));
        let saved = settle_dead(&home, "shop").unwrap().unwrap();
        assert!(saved.op().is_none());
        let copies = leftovers(&saved);
        assert_eq!(copies.len(), 1);
        assert_eq!(copies[0].by, "original");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn a_dead_remove_cannot_promote_a_partial_or_mint_a_copy_identity() {
        let home = new_home("legacy-remove");
        let args = SdkValue::map([("leftover", SdkValue::text("box"))]);
        store(
            &home,
            HOST_MACHINE,
            Some(dead(intent::REMOVE, "remove", args)),
        );
        let partial = SdkValue::map([
            ("on", SdkValue::text("box")),
            ("kind", SdkValue::text("partial")),
            ("by", SdkValue::text("original")),
        ]);
        StoreRecord::of(&home, "shop")
            .unwrap()
            .with("leftovers", SdkValue::List(vec![partial]))
            .write(&home)
            .unwrap();
        let saved = settle_dead(&home, "shop").unwrap().unwrap();
        let copies = leftovers(&saved);
        assert_eq!(copies.len(), 1);
        assert_eq!(copies[0].kind, Kind::Partial);
        assert_eq!(copies[0].by, "original");
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A3: a remove that died after deleting some copies keeps the others
    /// as `store_copy` leftovers when any lease settles it.
    #[test]
    fn a_dead_remove_keeps_its_undeleted_copies_as_leftovers() {
        let home = new_home("a3");
        let args = SdkValue::map([
            ("leftover", SdkValue::text("box")),
            (
                "leftovers",
                SdkValue::List(vec![SdkValue::text("box"), SdkValue::text("tower")]),
            ),
        ]);
        store(
            &home,
            HOST_MACHINE,
            Some(dead(intent::REMOVE, "remove", args)),
        );
        let settled = settle_dead(&home, "shop").unwrap().unwrap();
        assert!(settled.op().is_none(), "{:?}", settled.to_record());
        let mut copies: Vec<String> = leftovers(&settled)
            .into_iter()
            .filter(|left| left.kind == Kind::StoreCopy)
            .map(|left| left.on)
            .collect();
        copies.sort();
        assert_eq!(copies, ["box", "tower"], "{:?}", settled.to_record());
        let on_disk = StoreRecord::of(&home, "shop").unwrap();
        assert_eq!(leftovers(&on_disk).len(), 2, "{:?}", on_disk.to_record());
        assert!(leftovers(&on_disk).iter().all(|item| item.by.is_empty()));
        assert_eq!(
            on_disk
                .field(LAST_OP)
                .and_then(|last| last.get_text("name")),
            Some(intent::REMOVE)
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    /// B3: `begin` and `mark` never turn a dead `op` into `last_op`
    /// themselves: `begin` refuses `Busy`, `mark` records nothing, and the
    /// `op` stays for the settle core.
    #[test]
    fn begin_and_mark_keep_an_op_they_did_not_settle() {
        let home = new_home("b3");
        store(
            &home,
            "box",
            Some(dead(intent::COMPACT, "build", SdkValue::Null)),
        );
        let refusal = intent::begin(&home, "shop", intent::COMPACT, "mark", SdkValue::Null)
            .map(|op| op.id().to_owned())
            .unwrap_err();
        assert_eq!(refusal.code, "Busy", "{refusal:?}");
        let marked = intent::mark(&home, "shop", intent::BACKUP, "check", SdkValue::Null).unwrap();
        assert!(marked.is_none());
        let record = StoreRecord::of(&home, "shop").unwrap();
        assert_eq!(
            record.op().map(|op| op.id().to_owned()).as_deref(),
            Some("op-dead")
        );
        assert!(record.field(LAST_OP).is_none(), "{:?}", record.to_record());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn a_displaced_move_cannot_advance_to_install() {
        let home = new_home("lost-move");
        store(&home, HOST_MACHINE, None);
        let mut op = intent::begin(&home, "shop", intent::MOVE, "send", SdkValue::Null).unwrap();
        intent::clear(&home, "shop", &op).unwrap();
        let next = intent::begin(&home, "shop", intent::BACKUP, "check", SdkValue::Null).unwrap();
        let refusal = intent::advance(&home, "shop", &mut op, "install").unwrap_err();
        assert_eq!(refusal.code, "Conflict");
        assert_eq!(op.phase(), "send");
        intent::clear(&home, "shop", &op).unwrap();
        let record = StoreRecord::of(&home, "shop").unwrap();
        assert_eq!(record.op().unwrap().id(), next.id());
        let _ = std::fs::remove_dir_all(&home);
    }

    /// D3: a worker relays a progress event per byte batch; the record is
    /// written once per phase, however many events report it.
    #[test]
    fn a_phase_is_written_once_however_many_events_report_it() {
        let home = new_home("d3");
        store(&home, HOST_MACHINE, None);
        let mut op = intent::begin(&home, "shop", intent::COMPACT, "mark", SdkValue::Null).unwrap();
        let record = paths::store_record(&home, "shop");
        let inode = || std::fs::metadata(&record).unwrap().ino();
        intent::advance(&home, "shop", &mut op, "build").unwrap();
        let written = inode();
        for _ in 0..5 {
            intent::advance(&home, "shop", &mut op, "build").unwrap();
        }
        assert_eq!(inode(), written, "a repeated phase rewrote the record");
        intent::advance(&home, "shop", &mut op, "verify").unwrap();
        assert_ne!(inode(), written, "a new phase is written");
        let now = StoreRecord::of(&home, "shop").unwrap();
        assert_eq!(
            now.op().map(|op| op.phase().to_owned()).as_deref(),
            Some("verify")
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn a_stale_init_cannot_stage_or_abandon_a_same_process_replacement() {
        let home = new_home("stale-send");
        store(&home, HOST_MACHINE, None);
        let claim =
            || project_intent::claim_with(&home, "shop", "p", "check", SdkValue::Null).unwrap();
        let old = claim();
        let other = project_intent::claim(&home, "shop", "p", "check").unwrap_err();
        assert_eq!(other.code, "NameTaken");
        let expected = project_intent::install(&home, "shop", "p", &old, None).unwrap();
        project_intent::abandon(&home, "shop", "p", &old).unwrap();
        let replacement = claim();
        project_intent::abandon(&home, "shop", "p", &old).unwrap();
        let publish = project_intent::publish(&home, "shop", "p", &expected, expected.clone());
        assert_eq!(publish.unwrap_err().code, "Unknown");
        assert!(project_intent::install(&home, "shop", "p", &old, None).is_err());
        let send = project_intent::stage(&home, "shop", "p", &old, SdkValue::Null);
        let failure =
            project_intent::settle_init(&home, "shop", "p", &old, send, false).unwrap_err();
        assert_eq!(failure.code, "Conflict");
        let entry = ProjectRecord::read(&home, "shop", "p").unwrap().unwrap();
        assert_eq!(entry.op(), Some(replacement));
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A4: a worker Init that lost its answer at `send` must record its
    /// copy `init_staged` before its entry goes. When that record cannot be
    /// written, the entry stays (its `op` uncertain, for the next call) and
    /// the failure is answered beside the Init's own `Unknown`, which it
    /// never replaces (stopfix v1 item 1).
    #[test]
    fn a_staged_copy_that_cannot_be_recorded_keeps_the_init_entry() {
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            println!("NOT_RUN: a read-only folder does not stop uid 0");
            return;
        }
        let home = new_home("a4");
        store(&home, HOST_MACHINE, None);
        let args = SdkValue::map([("folder", SdkValue::text("/src"))]);
        let claim = project_intent::claim_with(&home, "shop", "p", "check", args).unwrap();
        let args = SdkValue::map([
            ("folder", SdkValue::text("/src")),
            ("machine", SdkValue::text("box")),
            ("copy", SdkValue::text("c1")),
        ]);
        project_intent::stage(&home, "shop", "p", &claim, args).unwrap();
        let dir = paths::store_dir(&home, "shop");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
        let lost: Result<(), SdkRefusal> = Err(refused("Unknown", "the answer was lost"));
        let settled = project_intent::settle_init(&home, "shop", "p", &claim, lost, false);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let refusal = settled.expect_err("the Init's refusal");
        assert_eq!(refusal.code, "Unknown", "{refusal:?}");
        let settle = refusal
            .detail
            .get("settle")
            .unwrap_or_else(|| panic!("the failed record was dropped: {refusal:?}"));
        assert!(settle.get_text("message").is_some(), "{refusal:?}");
        let entry = ProjectRecord::read(&home, "shop", "p")
            .unwrap()
            .expect("the entry stays");
        let op: Op = entry.op().expect("the Init's op stays");
        assert!(op.uncertain() && !op.mine(), "{:?}", entry.to_record());
        let record = StoreRecord::of(&home, "shop").unwrap();
        assert!(leftovers(&record).is_empty(), "{:?}", record.to_record());
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A worker Init stopped before its request whose entry could not be
    /// removed (`init/run.rs` `stopped_with`) answers its `Stopped` with
    /// `detail.settle` as it is, and marks the entry's `op` uncertain and
    /// no longer this process's, so another process's call settles it while
    /// this one goes on (#373 review 1; before, the `op` stayed this
    /// process's until it ended).
    #[test]
    fn a_stopped_init_whose_end_failed_leaves_its_op_to_other_processes() {
        let home = new_home("stopped-init");
        store(&home, HOST_MACHINE, None);
        let args = SdkValue::map([("folder", SdkValue::text("/src"))]);
        let claim = project_intent::claim_with(&home, "shop", "p", "check", args).unwrap();
        project_intent::install(&home, "shop", "p", &claim, None).unwrap();
        let stop = intent::beside(
            refused("Stopped", "stopped in install"),
            intent::Beside::Settle,
            &refused("Failed", "the entry could not be removed"),
        );
        let settled =
            project_intent::settle_init::<()>(&home, "shop", "p", &claim, Err(stop), false);
        let refusal = settled.expect_err("the Init's refusal");
        assert_eq!(refusal.code, "Stopped", "{refusal:?}");
        assert!(refusal.detail.get("settle").is_some(), "{refusal:?}");
        let entry = ProjectRecord::read(&home, "shop", "p")
            .unwrap()
            .expect("the entry stays");
        let op: Op = entry.op().expect("the Init's op stays");
        assert!(op.uncertain() && !op.mine(), "{:?}", entry.to_record());
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A call that answers its own `Stopped` (its phase, its machine) in
    /// place of a step's, as an upgrade, a compaction, a backup and a
    /// restore do, keeps the failures the step's `Stopped` carried beside
    /// it: a worker-close fence whose restore failed stays reported (#373
    /// review 2; before, a bare `stopped in check` replaced it).
    #[test]
    fn a_calls_own_stopped_keeps_what_the_step_could_not_end() {
        use layerfs_home::reply::outcome::stopped;
        let step = intent::beside(
            stopped(Some("worker-close"), false, None),
            intent::Beside::Settle,
            &refused(
                "Failed",
                "the record could not be restored; nothing was changed",
            ),
        );
        let step = intent::beside(
            step,
            intent::Beside::Cleanup,
            &refused("Failed", "a staged copy stayed"),
        );
        let own = intent::restopped(stopped(Some("check"), false, Some("box")), &step);
        assert_eq!(own.code, "Stopped", "{own:?}");
        assert_eq!(own.detail.get_text("phase"), Some("check"), "{own:?}");
        assert_eq!(own.detail.get_text("where"), Some("box"), "{own:?}");
        let settle = own.detail.get("settle").expect("the settle failure stays");
        assert_eq!(settle.get_text("code"), Some("Failed"), "{own:?}");
        assert_eq!(
            settle.get_text("message"),
            Some("the record could not be restored"),
            "{own:?}"
        );
        assert!(own.detail.get("cleanup").is_some(), "{own:?}");
        assert!(
            own.message.contains("settling its entry failed too")
                && own.message.contains("cleaning up failed too"),
            "{own:?}"
        );
        let plain = intent::restopped(
            stopped(Some("check"), false, None),
            &refused("Stopped", "x"),
        );
        assert_eq!(plain.detail.get("settle"), None, "{plain:?}");
    }

    /// A restore that replaced the Store's files and could not write its
    /// end says the Store was replaced (`detail.committed`), leaves the
    /// restore uncertain for the next call, and says that, never that
    /// other processes read it running (#373 review 3; before, the answer
    /// was the record's failure alone, saying the restore read running).
    #[test]
    fn a_replaced_stores_unwritten_end_says_it_was_replaced() {
        use layerfs_store::backup::jobs::ended::replaced;
        let home = new_home("replaced");
        let op = Op::begin(intent::RESTORE, "install", SdkValue::Null).unwrap();
        store(&home, HOST_MACHINE, Some(op.to_record().clone()));
        let cause = refused("Busy", "the Store's lock was held; nothing was changed");
        let answer = replaced(&home, "shop", true, Some(op), cause);
        assert_eq!(answer.code, "Busy", "{answer:?}");
        let message = &answer.message;
        assert!(message.contains("Store shop was replaced"), "{answer:?}");
        assert!(message.contains("uncertain"), "{answer:?}");
        assert!(!message.contains("read it running"), "{answer:?}");
        assert!(!message.contains("nothing was changed"), "{answer:?}");
        let committed = answer.detail.get("committed");
        assert_eq!(committed, Some(&SdkValue::Bool(true)), "{answer:?}");
        assert_eq!(answer.detail.get("settle"), None, "{answer:?}");
        let record = StoreRecord::of(&home, "shop").unwrap();
        let held = record.op().expect("the restore stays named");
        assert!(held.uncertain() && !held.mine(), "{:?}", record.to_record());
        // a new Store is created, not replaced
        let cause = refused("Failed", "a project record could not be written");
        let answer = replaced(&home, "fresh", false, None, cause);
        assert!(
            answer
                .message
                .starts_with("Store fresh was created by the restore"),
            "{answer:?}"
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    /// When the stopped Init's entry cannot even be marked uncertain, the
    /// mark's failure goes beside the answer too (`; marking it uncertain
    /// failed too: …`), its `detail.settle` keeping the first failure, and
    /// the `op` stays this process's (#373 review 1, second review).
    #[test]
    fn a_stopped_init_whose_mark_failed_says_so() {
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            println!("NOT_RUN: an unreadable record does not stop uid 0");
            return;
        }
        let home = new_home("unmarked-init");
        store(&home, HOST_MACHINE, None);
        let args = SdkValue::map([("folder", SdkValue::text("/src"))]);
        let claim = project_intent::claim_with(&home, "shop", "p", "check", args).unwrap();
        project_intent::install(&home, "shop", "p", &claim, None).unwrap();
        let stop = intent::beside(
            refused("Stopped", "stopped in install"),
            intent::Beside::Settle,
            &refused("Failed", "the entry could not be removed"),
        );
        let record = paths::project_record(&home, "shop", "p");
        std::fs::set_permissions(&record, std::fs::Permissions::from_mode(0o000)).unwrap();
        let settled =
            project_intent::settle_init::<()>(&home, "shop", "p", &claim, Err(stop), false);
        std::fs::set_permissions(&record, std::fs::Permissions::from_mode(0o600)).unwrap();
        let refusal = settled.expect_err("the Init's refusal");
        assert_eq!(refusal.code, "Stopped", "{refusal:?}");
        let settle = refusal.detail.get("settle").expect("detail.settle");
        assert_eq!(
            settle.get_text("message"),
            Some("the entry could not be removed"),
            "{refusal:?}"
        );
        assert!(
            refusal.message.contains("marking it uncertain failed too"),
            "{refusal:?}"
        );
        let entry = ProjectRecord::read(&home, "shop", "p")
            .unwrap()
            .expect("the entry stays");
        let op: Op = entry.op().expect("the Init's op stays");
        assert!(op.mine() && !op.uncertain(), "{:?}", entry.to_record());
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A backup whose upload committed and whose end could not be written
    /// says the backup is in the bucket (#373 review 4; before, the answer
    /// was the record's failure alone).
    #[test]
    fn an_uploaded_backups_unwritten_end_says_it_is_in_the_bucket() {
        use layerfs_store::backup::jobs::ended::uploaded;
        let cause = refused("Busy", "Store shop's record still names backup.create");
        let answer = uploaded(cause, "archive", "shop", "p/shop.lfsb");
        assert_eq!(answer.code, "Busy", "{answer:?}");
        assert!(
            answer
                .message
                .starts_with("backup shop is in bucket archive as p/shop.lfsb"),
            "{answer:?}"
        );
        assert!(
            answer.message.ends_with("still names backup.create"),
            "{answer:?}"
        );
        let committed = answer.detail.get("committed");
        assert_eq!(committed, Some(&SdkValue::Bool(true)), "{answer:?}");
        assert_eq!(answer.detail.get_text("object"), Some("p/shop.lfsb"));
    }
}

/// The one cleanup entry point (stopfix J2) with its idle check (C2) and
/// its rule that an entry leaves the record only once its bytes are gone (F6).
#[cfg(unix)]
mod clean_entry {
    use layerfs_home::disk::{self, paths, write_entity};
    use layerfs_home::names::HOST_MACHINE;
    use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
    use layerfs_store::admin::record::intent;
    use layerfs_store::admin::record::leftovers::{self, Caller};
    use layerfs_store::admin::record::settle::{leftovers as entries, Kind};
    use layerfs_store::admin::record::store::StoreRecord;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    fn new_home(tag: &str) -> PathBuf {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("layerfs-clean-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        disk::open(&root).unwrap();
        root
    }

    /// Store `shop` on machine `machine`, its `leftovers` one `kind` entry on `on`.
    fn store(home: &Path, machine: &str, kind: &str, on: &str) {
        let left = SdkValue::map([
            ("kind", SdkValue::text(kind)),
            ("on", SdkValue::text(on)),
            ("by", SdkValue::text("op-gone")),
            ("at", SdkValue::Int(1)),
        ]);
        let fields = [
            ("name", SdkValue::text("shop")),
            ("kind", SdkValue::text("sqlite")),
            ("machine", SdkValue::text(machine)),
            ("leftovers", SdkValue::List(vec![left])),
        ];
        let fields = fields.into_iter().map(|(k, v)| (k.to_owned(), v)).collect();
        write_entity(&paths::store_record(home, "shop"), &SdkValue::Map(fields)).unwrap();
    }

    /// The cleanup a maintenance call runs before its own work, its users
    /// the Store's leases.
    fn clean(home: &Path) {
        cleaned(home, None).expect("a failed delete is not the call's answer");
    }

    fn cleaned(home: &Path, stop: Option<&AtomicBool>) -> Result<(), SdkRefusal> {
        let caller = Caller::before(layerfs_store::LEASES);
        leftovers::clean(home, "shop", caller, stop)
    }

    /// The `failed` lines of the home's `log/sweep.jsonl`.
    fn failed_lines(home: &Path) -> Vec<String> {
        let text =
            std::fs::read_to_string(paths::log_dir(home).join("sweep.jsonl")).unwrap_or_default();
        text.lines()
            .filter(|line| line.contains("\"failed\""))
            .map(str::to_owned)
            .collect()
    }

    /// C2: a delete writes a `store.move` `op`, which refuses every new
    /// lease until it ends; while another live process holds the Store the
    /// delete never starts, the entry stays for a later call, and the
    /// holder's next lease is admitted.
    #[test]
    fn a_second_live_lease_keeps_the_delete_from_starting() {
        let home = new_home("c2");
        let incoming = partial(&home);
        let mut holder = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let leases = paths::lease_dir(&home, "shop");
        disk::private_dir(&leases).unwrap();
        let lease = leases.join(holder.id().to_string());
        std::fs::write(&lease, format!("{}\n", disk::now_ms())).unwrap();
        clean(&home);
        let admitted = layerfs_store::admin::open::lease::hold(&home, "shop").map(drop);
        holder.kill().unwrap();
        holder.wait().unwrap();
        assert!(
            incoming.exists(),
            "the delete ran while process {} held the Store",
            holder.id()
        );
        let record = StoreRecord::of(&home, "shop").unwrap();
        assert!(record.op().is_none(), "{:?}", record.to_record());
        let left: Vec<Kind> = entries(&record).into_iter().map(|l| l.kind).collect();
        assert_eq!(left, [Kind::Partial], "{:?}", record.to_record());
        admitted.expect("a lease is admitted after the cleanup");
        assert!(
            failed_lines(&home)
                .iter()
                .any(|line| line.contains("partial")),
            "no sweep.jsonl line says the delete did not run: {:?}",
            failed_lines(&home)
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    /// F6: a restore folder the sweep could not remove keeps the Store's
    /// `restore_staging` entry, and `sweep.jsonl` says why.
    #[test]
    fn a_restore_folder_left_on_disk_keeps_its_entry() {
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            println!("NOT_RUN: a read-only folder does not stop uid 0");
            return;
        }
        let home = new_home("f6");
        store(&home, HOST_MACHINE, "restore_staging", HOST_MACHINE);
        let staging = home.join("store").join(".restore-left");
        disk::private_dir(&staging).unwrap();
        std::fs::write(staging.join("store-name"), b"shop").unwrap();
        std::fs::write(staging.join("lock"), b"").unwrap();
        let stuck = staging.join("stuck");
        std::fs::create_dir(&stuck).unwrap();
        std::fs::write(stuck.join("store.sqlite"), b"staged").unwrap();
        std::fs::set_permissions(&stuck, std::fs::Permissions::from_mode(0o500)).unwrap();
        clean(&home);
        std::fs::set_permissions(&stuck, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(
            stuck.join("store.sqlite").exists(),
            "the folder's bytes went"
        );
        let record = StoreRecord::of(&home, "shop").unwrap();
        let left: Vec<Kind> = entries(&record).into_iter().map(|l| l.kind).collect();
        assert_eq!(left, [Kind::RestoreStaging], "{:?}", record.to_record());
        assert!(
            failed_lines(&home)
                .iter()
                .any(|line| line.contains(".restore-left")),
            "no sweep.jsonl line names the folder left: {:?}",
            failed_lines(&home)
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    /// #373 review F6 (N3 for the cleanup): another Store's ended restore
    /// folder (its `store-name` names that Store) that the sweep cannot
    /// remove does not keep this Store's `restore_staging` entry; the
    /// folder keeps its bytes for its own Store.
    #[test]
    fn another_stores_restore_folder_left_on_disk_does_not_keep_the_entry() {
        if layerfs_home::lock::flock::euid() == 0 {
            crate::not_run::not_run("a read-only folder does not stop uid 0");
            return;
        }
        let home = new_home("f6-other");
        store(&home, HOST_MACHINE, "restore_staging", HOST_MACHINE);
        let staging = home.join("store").join(".restore-theirs");
        disk::private_dir(&staging).unwrap();
        std::fs::write(staging.join("store-name"), b"other").unwrap();
        std::fs::write(staging.join("lock"), b"").unwrap();
        let stuck = staging.join("stuck");
        std::fs::create_dir(&stuck).unwrap();
        std::fs::write(stuck.join("store.sqlite"), b"staged").unwrap();
        std::fs::set_permissions(&stuck, std::fs::Permissions::from_mode(0o500)).unwrap();
        clean(&home);
        std::fs::set_permissions(&stuck, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(
            stuck.join("store.sqlite").exists(),
            "the other Store's folder lost its bytes"
        );
        let record = StoreRecord::of(&home, "shop").unwrap();
        let left: Vec<Kind> = entries(&record).into_iter().map(|l| l.kind).collect();
        assert!(
            left.is_empty(),
            "another Store's folder kept shop's entry: {:?}",
            record.to_record()
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn a_missing_partial_does_not_retire_an_installed_source() {
        let home = new_home("partial-with-source");
        store(&home, "box", "partial", HOST_MACHINE);
        let last = SdkValue::map([
            ("from", SdkValue::text(HOST_MACHINE)),
            ("to", SdkValue::text("box")),
            ("retired", SdkValue::Bool(false)),
        ]);
        let record = StoreRecord::of(&home, "shop").unwrap();
        let record = record.with("last_transfer", last.clone());
        record.write(&home).unwrap();
        let file = paths::store_file(&home, "shop");
        std::fs::write(&file, b"installed").unwrap();
        clean(&home);
        let saved = StoreRecord::of(&home, "shop").unwrap();
        assert!(entries(&saved).is_empty(), "{:?}", saved.to_record());
        assert_eq!(saved.to_record().get("last_transfer"), Some(&last));
        assert_eq!(std::fs::read(file).unwrap(), b"installed");
        let _ = std::fs::remove_dir_all(&home);
    }

    /// The partial copy a move to `HOST_MACHINE` left, for a Store on `box`.
    fn partial(home: &Path) -> PathBuf {
        store(home, "box", "partial", HOST_MACHINE);
        let mut incoming = paths::store_file(home, "shop").into_os_string();
        incoming.push(".incoming");
        let incoming = PathBuf::from(incoming);
        std::fs::write(&incoming, b"partial copy").unwrap();
        incoming
    }

    #[test]
    fn an_unrouted_move_cannot_supply_the_identity_of_an_old_partial() {
        use layerfs_store::admin::record::settle::{settle_dead, visible};

        for with_row in [false, true] {
            let home = new_home("legacy-id");
            let incoming = partial(&home);
            // Older moves could omit args. The address may describe an
            // earlier transfer, even if a leftover row also names the host.
            let op = SdkValue::map([
                ("id", SdkValue::text("old-move")),
                ("name", SdkValue::text(intent::MOVE)),
                ("phase", SdkValue::text("send")),
                ("owner", SdkValue::map([("pid", SdkValue::Int(99_999_999))])),
            ]);
            let mut record = StoreRecord::of(&home, "shop")
                .unwrap()
                .without("leftovers")
                .with("incoming_on", SdkValue::text(HOST_MACHINE))
                .with("op", op);
            if with_row {
                let row = SdkValue::map([
                    ("kind", SdkValue::text("partial")),
                    ("on", SdkValue::text(HOST_MACHINE)),
                    ("size", SdkValue::Int(12)),
                ]);
                record = record.with("leftovers", SdkValue::List(vec![row]));
            }
            record.write(&home).unwrap();
            let before = visible(&record);
            assert_eq!(before.len(), 1);
            assert_eq!(before[0].kind, "partial");
            assert_eq!(before[0].on, HOST_MACHINE);
            assert_eq!(before[0].bytes, with_row.then_some(12));
            assert!(before[0].by.is_none());

            let saved = settle_dead(&home, "shop").unwrap().unwrap();
            assert!(saved.op().is_none());
            assert_eq!(saved.text("incoming_on"), Some(HOST_MACHINE));
            assert_eq!(saved.field("leftovers"), record.field("leftovers"));
            assert_eq!(visible(&saved), before);

            let caller = Caller {
                when: leftovers::When::Strict,
                ..Caller::before(layerfs_store::LEASES)
            };
            let error = leftovers::clean(&home, "shop", caller, None).unwrap_err();
            assert_eq!(error.code, "Conflict");
            assert_eq!(std::fs::read(incoming).unwrap(), b"partial copy");
            let after = StoreRecord::of(&home, "shop").unwrap();
            assert_eq!(after.to_record(), saved.to_record());
            std::fs::remove_dir_all(home).unwrap();
        }
    }

    /// S2: a stop raised before a delete is the answer, and nothing is
    /// deleted or written.
    #[test]
    fn a_raised_stop_deletes_nothing() {
        let home = new_home("s2");
        let incoming = partial(&home);
        let stop = AtomicBool::new(true);
        let refusal = cleaned(&home, Some(&stop)).unwrap_err();
        assert_eq!(refusal.code, "Stopped", "{refusal:?}");
        assert!(incoming.exists(), "a stopped cleanup deleted the copy");
        let record = StoreRecord::of(&home, "shop").unwrap();
        assert!(record.op().is_none(), "{:?}", record.to_record());
        assert_eq!(entries(&record).len(), 1, "{:?}", record.to_record());
        let _ = std::fs::remove_dir_all(&home);
    }

    /// An operation that holds the Store (here this process's own) is the
    /// cleanup's answer, `Busy`, and no restore folder is swept.
    #[test]
    fn a_held_store_is_refused_and_nothing_is_swept() {
        let home = new_home("held");
        store(&home, HOST_MACHINE, "restore_staging", HOST_MACHINE);
        let staging = home.join("store").join(".restore-ended");
        disk::private_dir(&staging).unwrap();
        std::fs::write(staging.join("lock"), b"").unwrap();
        intent::begin(&home, "shop", intent::COMPACT, "mark", SdkValue::Null).unwrap();
        let refusal = cleaned(&home, None).unwrap_err();
        assert_eq!(refusal.code, "Busy", "{refusal:?}");
        assert!(staging.is_dir(), "a held Store's cleanup swept a folder");
        let record = StoreRecord::of(&home, "shop").unwrap();
        assert_eq!(entries(&record).len(), 1, "{:?}", record.to_record());
        let _ = std::fs::remove_dir_all(&home);
    }
}

/// #373 B5: a dead `backup.restore` settled `After` writes the Store's
/// project entries from the restored Store, under the home lock. An entry a
/// live operation holds is never removed or rewritten: when that write would
/// touch one, the settle refuses `Busy`, writes nothing and keeps the
/// restore's `op` until the operation ends (S3).
#[cfg(unix)]
mod b5_restore_settle_live_project {
    use layerfs_home::disk::{self, paths};
    use layerfs_protocol::sdk::SdkValue;
    use layerfs_store::admin::record::intent;
    use layerfs_store::admin::record::leftovers::{clean, Caller};
    use layerfs_store::admin::record::settle::settle_dead;
    use layerfs_store::admin::record::store::{StoreRecord, LAST_OP};
    use layerfs_store::data::project::record::intent::claim;
    use layerfs_store::data::project::record::project::ProjectRecord;
    use std::os::unix::fs::MetadataExt;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    fn new_home(tag: &str) -> PathBuf {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("layerfs-b5-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        disk::open(&root).unwrap();
        root
    }

    /// Store `shop` holding the `op` of a dead `backup.restore` whose staged
    /// `(dev, ino)` is the installed `store.sqlite`'s: it settles `After`.
    /// `false` (the test does not run) where this filesystem cannot hold a
    /// Store.
    fn restored_shop(home: &Path) -> bool {
        match layerfs_store::backend::sqlite::create::create(home, "shop", None) {
            Ok(_) => {}
            Err(refusal) if refusal.code == "Unsupported" => {
                crate::not_run::not_run(&format!(
                    "this filesystem cannot hold a Store: {refusal:?}"
                ));
                return false;
            }
            Err(refusal) => panic!("store.create: {refusal:?}"),
        }
        let installed = std::fs::metadata(paths::store_file(home, "shop")).unwrap();
        let staged = SdkValue::map([
            ("dev", SdkValue::text(installed.dev().to_string())),
            ("ino", SdkValue::text(installed.ino().to_string())),
        ]);
        let args = SdkValue::map([
            ("bucket", SdkValue::text("b1")),
            ("file", SdkValue::text("shop")),
            ("staged", staged),
        ]);
        let op = SdkValue::map([
            ("id", SdkValue::text("op-restore-dead")),
            ("name", SdkValue::text(intent::RESTORE)),
            ("phase", SdkValue::text("install")),
            ("args", args),
            ("owner", SdkValue::map([("pid", SdkValue::Int(99_999_999))])),
            ("started", SdkValue::Int(1)),
            ("updated", SdkValue::Int(1)),
            ("uncertain", SdkValue::Bool(true)),
        ]);
        let record = StoreRecord::of(home, "shop").unwrap().with("op", op);
        record.write(home).unwrap();
        true
    }

    /// An Init's claim of a project the restored Store does not hold, by a
    /// live owner (this process): a write call's settle (here a maintenance
    /// call's cleanup) refuses `Busy` naming it, removes nothing and keeps
    /// the restore's `op`. Once the Init's owner is gone the restore
    /// settles, and the entry goes with it.
    #[test]
    fn a_live_init_claim_is_not_removed_and_the_restore_waits_for_it() {
        let home = new_home("live-claim");
        if !restored_shop(&home) {
            let _ = std::fs::remove_dir_all(&home);
            return;
        }
        claim(&home, "shop", "late", "check").unwrap();
        let refusal = clean(&home, "shop", Caller::before(layerfs_store::LEASES), None)
            .expect_err("the settle went on over a live claim");
        assert_eq!(refusal.code, "Busy", "{refusal:?}");
        assert!(refusal.message.contains("shop/late"), "{refusal:?}");
        let entry = ProjectRecord::read(&home, "shop", "late").unwrap();
        let held = entry.as_ref().and_then(ProjectRecord::op);
        assert!(
            held.as_ref().is_some_and(|op| op.mine()),
            "the live Init's entry changed: {:?}",
            entry.as_ref().map(ProjectRecord::to_record)
        );
        let record = StoreRecord::of(&home, "shop").unwrap();
        assert_eq!(
            record.op().map(|op| op.id().to_owned()).as_deref(),
            Some("op-restore-dead"),
            "{:?}",
            record.to_record()
        );
        assert!(record.field(LAST_OP).is_none(), "{:?}", record.to_record());

        // the Init's owner is gone: the restore settles, and the entry of a
        // project the restored Store does not hold goes
        held.unwrap().end_in_process();
        let settled = settle_dead(&home, "shop").unwrap().unwrap();
        assert!(settled.op().is_none(), "{:?}", settled.to_record());
        assert_eq!(
            settled.field(LAST_OP).and_then(|v| v.get_text("outcome")),
            Some("stopped")
        );
        assert!(
            ProjectRecord::read(&home, "shop", "late")
                .unwrap()
                .is_none(),
            "an entry the restored Store does not hold stayed"
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    /// #373 review F7: a lease or mount (`settle_dead`, which reads
    /// records only) is never refused by a dead restore waiting for a live
    /// project operation (a dead `op` blocks nothing, D2): it goes on,
    /// nothing is written, and the restore's `op` stays for a later call.
    #[test]
    fn a_lease_goes_on_while_the_restore_waits_for_a_live_claim() {
        let home = new_home("lease-wait");
        if !restored_shop(&home) {
            let _ = std::fs::remove_dir_all(&home);
            return;
        }
        claim(&home, "shop", "late", "check").unwrap();
        let kept = settle_dead(&home, "shop")
            .expect("a dead restore refused a lease")
            .expect("the Store's record");
        assert_eq!(
            kept.op().map(|op| op.id().to_owned()).as_deref(),
            Some("op-restore-dead"),
            "{:?}",
            kept.to_record()
        );
        assert!(kept.field(LAST_OP).is_none(), "{:?}", kept.to_record());
        let entry = ProjectRecord::read(&home, "shop", "late").unwrap();
        assert!(
            entry
                .as_ref()
                .and_then(ProjectRecord::op)
                .is_some_and(|op| op.mine()),
            "the live Init's entry changed: {:?}",
            entry.as_ref().map(ProjectRecord::to_record)
        );
        let _ = std::fs::remove_dir_all(&home);
    }
}
