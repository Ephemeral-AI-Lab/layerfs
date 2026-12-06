//! Recorded `leftovers`, `settle::visible`, and `StoreRecord` unknown-field
//! preservation across reads and rewrites (#225 step 2e).
use layerfs_home::disk::{self, paths, write_entity};
use layerfs_protocol::sdk::SdkValue;
use layerfs_store::admin::record::settle;
use layerfs_store::admin::record::store::{StoreRecord, LEFTOVERS};
use std::path::PathBuf;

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
        ("owner", SdkValue::map([("pid", SdkValue::Int(0))])),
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

mod lp224_fix1_stale_settle {
    use layerfs_home::disk::{self, paths, write_entity};
    use layerfs_home::record::intent as op;
    use layerfs_protocol::sdk::SdkValue;
    use layerfs_store::admin::record::intent;
    use layerfs_store::admin::record::settle::{apply_settled, leftovers, Kind, Leftover, Settled};
    use layerfs_store::admin::record::store::StoreRecord;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    fn new_home(tag: &str) -> std::path::PathBuf {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("layerfs-settle-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        disk::open(&root).unwrap();
        root
    }

    fn dead_compact_op(id: &str) -> SdkValue {
        SdkValue::map([
            ("id", SdkValue::text(id)),
            ("name", SdkValue::text(intent::COMPACT)),
            ("phase", SdkValue::text("build")),
            ("args", SdkValue::map([])),
            ("owner", SdkValue::map([("pid", SdkValue::Int(0))])),
            ("started", SdkValue::Int(1)),
            ("updated", SdkValue::Int(1)),
            ("uncertain", SdkValue::Bool(false)),
        ])
    }

    fn compaction_leftovers(record: &StoreRecord) -> usize {
        leftovers(record)
            .into_iter()
            .filter(|item| item.kind == Kind::Compaction)
            .count()
    }

    #[test]
    fn stale_settled_leftover_is_not_applied_to_a_changed_record() {
        let home = new_home("changed-record");
        let store = "shop";
        let raw = SdkValue::map([
            ("name", SdkValue::text(store)),
            ("kind", SdkValue::text("sqlite")),
            ("machine", SdkValue::text(layerfs_home::names::HOST_MACHINE)),
            ("op", dead_compact_op("op-compact")),
        ]);
        write_entity(&paths::store_record(&home, store), &raw).unwrap();

        let decided_on = StoreRecord::of(&home, store).unwrap();
        let changed = decided_on
            .clone()
            .with("note", SdkValue::text("other writer"));
        changed.write(&home).unwrap();

        let settled = Settled {
            record: decided_on.clone().without(op::FIELD),
            left: vec![Leftover {
                kind: Kind::Compaction,
                on: "box".to_owned(),
                by: "op-compact".to_owned(),
                at: 7,
            }],
            projects: None,
        };
        let applied = apply_settled(&home, store, "op-compact", &decided_on, settled).unwrap();

        assert_eq!(
            compaction_leftovers(&applied),
            0,
            "the out-of-lock decision's compaction leftover was written to the changed record: {:?}",
            applied.to_record()
        );
        let on_disk = StoreRecord::of(&home, store).unwrap();
        assert_eq!(
            compaction_leftovers(&on_disk),
            0,
            "the out-of-lock decision's compaction leftover reached the Store's record file: {:?}",
            on_disk.to_record()
        );
        assert_eq!(
            on_disk.op().map(|held| held.id().to_owned()),
            Some("op-compact".to_owned()),
            "the undecided operation was dropped without an in-lock decision: {:?}",
            on_disk.to_record()
        );
        assert_eq!(
            on_disk.text("note"),
            Some("other writer"),
            "the other writer's change was overwritten: {:?}",
            on_disk.to_record()
        );
        let _ = std::fs::remove_dir_all(&home);
    }
}

#[cfg(unix)]
mod lp224_fix1_restore_refusal {
    use layerfs_home::disk::{self, paths, write_entity};
    use layerfs_home::record::intent::Op;
    use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
    use layerfs_store::admin::record::settle::{clean_items, Kind, Pending};
    use layerfs_store::Related;
    use std::fs::{File, OpenOptions};
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    fn new_home(tag: &str) -> PathBuf {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("layerfs-settle-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        disk::open(&root).unwrap();
        root
    }

    fn unused(_home: &Path, _name: &str) -> std::result::Result<(), SdkRefusal> {
        Ok(())
    }

    fn related() -> Related {
        Related {
            store_idle: unused,
            store_idle_except: None,
            can_remove_project: unused,
        }
    }

    fn dead_move_op() -> SdkValue {
        SdkValue::map([
            ("id", SdkValue::text("op-move-1")),
            ("name", SdkValue::text("store.move")),
            ("phase", SdkValue::text("retire")),
            (
                "args",
                SdkValue::map([
                    ("from", SdkValue::text("box")),
                    ("to", SdkValue::text(layerfs_home::names::HOST_MACHINE)),
                ]),
            ),
            ("owner", SdkValue::map([("pid", SdkValue::Int(0))])),
            ("started", SdkValue::Int(1)),
            ("updated", SdkValue::Int(1)),
            ("uncertain", SdkValue::Bool(false)),
        ])
    }

    fn record_bytes(home: &Path, value: &SdkValue) -> String {
        let scratch = home.join("scratch-record.json");
        write_entity(&scratch, value).unwrap();
        std::fs::read_to_string(&scratch).unwrap()
    }

    /// Writes `text` to the FIFO at `path` and keeps the write descriptor open
    /// so the caller can replace `path` before releasing EOF to the reader.
    fn serve(path: &Path, text: &str) -> File {
        let until = Instant::now() + Duration::from_secs(10);
        let mut writer = loop {
            match OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(path)
            {
                Ok(file) => break file,
                Err(error) if error.raw_os_error() == Some(libc::ENXIO) => {
                    assert!(
                        Instant::now() < until,
                        "no read of {} arrived",
                        path.display()
                    );
                    std::thread::yield_now();
                }
                Err(error) => panic!("open {} for writing: {error}", path.display()),
            }
        };
        writer.write_all(text.as_bytes()).unwrap();
        writer
    }

    #[test]
    fn restore_staging_refusal_deletes_nothing() {
        let home = new_home("restore-refusal");
        let store = "shop";
        disk::private_dir(&paths::store_dir(&home, store)).unwrap();
        let record = paths::store_record(&home, store);
        nix::unistd::mkfifo(
            &record,
            nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
        )
        .unwrap();

        let staging = home.join("store").join(".restore-fixture");
        disk::private_dir(&staging).unwrap();
        std::fs::write(staging.join("lock"), b"").unwrap();
        std::fs::write(staging.join("store.sqlite"), b"staged").unwrap();

        let held = dead_move_op();
        let record_with_op = SdkValue::map([
            ("v", SdkValue::Int(1)),
            ("name", SdkValue::text(store)),
            ("kind", SdkValue::text("sqlite")),
            ("machine", SdkValue::text(layerfs_home::names::HOST_MACHINE)),
            ("op", held.clone()),
        ]);
        let record_without_op = SdkValue::map([
            ("v", SdkValue::Int(1)),
            ("name", SdkValue::text(store)),
            ("kind", SdkValue::text("sqlite")),
            ("machine", SdkValue::text(layerfs_home::names::HOST_MACHINE)),
        ]);
        let first = record_bytes(&home, &record_with_op);
        let replacement = paths::store_dir(&home, store).join("record.next.json");
        write_entity(&replacement, &record_without_op).unwrap();

        let caller_home = home.clone();
        let caller_op = Op::decode(&held).unwrap();
        let items = [Pending {
            kind: Kind::RestoreStaging,
            on: "box".to_owned(),
            by: Some("op-move-1".to_owned()),
            project: None,
            copy: None,
        }];
        let worker = std::thread::spawn(move || {
            clean_items(&caller_home, "shop", related(), Some(&caller_op), &items)
        });

        let writer = serve(&record, &first);
        std::fs::rename(&replacement, &record).unwrap();
        drop(writer);
        let out = worker.join().unwrap();

        let refusal = out.expect_err("a record changed meanwhile must be refused");
        assert_eq!(refusal.code, "Conflict", "{}", refusal.message);
        assert!(
            refusal.message.contains("nothing was deleted"),
            "{}",
            refusal.message
        );
        assert!(
            staging.is_dir(),
            "the refusal said nothing was deleted, but the staging folder was swept"
        );
        let _ = std::fs::remove_file(&record);
        let _ = std::fs::remove_dir_all(&home);
    }
}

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
            ("owner", SdkValue::map([("pid", SdkValue::Int(0))])),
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
