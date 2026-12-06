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
