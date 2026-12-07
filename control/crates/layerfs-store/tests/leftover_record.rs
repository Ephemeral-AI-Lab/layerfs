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
