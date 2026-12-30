//! Store failures in words (LF2 review FAIL 2): a `PersistenceError`'s own
//! `Display` prints Rust `Debug` text ("pack persistence: Refused { status:
//! .. }"); `words::persistence` says each outcome in words, and the Init,
//! import and acquisition words use it.
use layerfs_history::HistoryError;
use layerfs_project::store::InitError;
use layerfs_project::ProjectError;
use layerfs_storage::port::acquisition::AcquisitionError;
use layerfs_storage::port::PersistenceError;
use layerfs_store::words;

fn no_debug(text: &str) {
    for debug in [
        "{",
        "}",
        "Some(",
        "Refused",
        "Busy",
        "Uncertain",
        "pack persistence",
    ] {
        assert!(!text.contains(debug), "Debug text {debug:?} in {text:?}");
    }
}

#[test]
fn every_persistence_outcome_reads_as_words() {
    let all = [
        PersistenceError::Busy,
        PersistenceError::BackendUnavailable,
        PersistenceError::Missing,
        PersistenceError::Refused {
            status: "schema exists".to_owned(),
        },
        PersistenceError::Malformed,
        PersistenceError::Uncertain,
    ];
    for error in &all {
        no_debug(&words::persistence(error));
    }
    let refused = PersistenceError::Refused {
        status: "schema exists".to_owned(),
    };
    assert_eq!(
        words::persistence(&refused),
        "the Store refused it: schema exists"
    );
    assert!(words::persistence(&PersistenceError::Uncertain).contains("not known"));
}

#[test]
fn init_import_and_acquisition_failures_use_the_same_words() {
    let busy = words::init_error(&InitError::Persistence(PersistenceError::Busy));
    assert_eq!(busy, words::persistence(&PersistenceError::Busy));
    let acquisition = AcquisitionError::Persistence(PersistenceError::Malformed);
    assert_eq!(
        words::project_error(&ProjectError::Acquisition(acquisition)),
        "the Store answered something malformed"
    );
}

#[test]
fn a_history_failure_keeps_the_history_crates_words() {
    // a moved head is said in words (its engine Display prints the moved
    // state as Debug); every other history failure as the history crate says
    assert_eq!(
        words::init_error(&InitError::History(HistoryError::Busy)),
        "busy"
    );
}

#[cfg(unix)]
/// An older-format Store's refusal (#776): `OldStore` carries the version
/// refusal as its message; a daemon's `Store open: ...` text wrapping it
/// is read back to it, as `sandbox remove` reads a refusal; any other
/// refusal carries none. A Store written before LayerFS 2.0.0 is told which
/// release upgrades it and has no fix, so nothing advises removing it; its
/// file is byte for byte as it was.
///
/// The version refusal is the engine's own, from an open of a Store whose
/// header says schema version 2, 3 or 4, so the test follows its wording.
#[test]
fn a_store_written_before_2_0_is_named_by_its_version_and_never_to_be_removed() {
    use layerfs_home::reply::outcome::refused;
    use layerfs_store::admin::status::state::{outdated_fix, outdated_status, OLD_STORE};
    for (schema, user_version) in [(2, 36), (3, 56), (4, 76)] {
        let Some(raised) = old_open_refusal(user_version) else {
            return;
        };
        assert_eq!(raised.code, OLD_STORE, "{raised:?}");
        assert_eq!(raised.detail.get_text("fix"), None, "{raised:?}");
        let version = raised.message.as_str();
        assert!(
            version.starts_with(&format!("SQLite Store schema version {schema} (")),
            "{version}"
        );
        let way = format!(
            "; keep it, unmount its Workspaces and run `layerfs store upgrade <store>` on it \
             once with {}; if you have only a backup of it, restore that with the same \
             release under a new name and back it up again",
            layerfs_persistence::OLD_STORE_UPGRADER
        );
        // only an early Store of schema version 2 needs an older build first
        let early = format!(
            "; if that release answers `no such table: gc_intent`, first restore or open it \
             with a build of commit {} in an empty home of its own, back it up there, and \
             restore that backup with the pre-release",
            layerfs_persistence::GC_INTENT_COMMIT
        );
        let end = match schema {
            2 => format!("{way}{early}"),
            _ => way,
        };
        assert!(version.ends_with(&end), "{version}");
        assert_eq!(version.matches("keep it").count(), 1, "{version}");
        for deletes in ["remove", "delete"] {
            assert!(!version.contains(deletes), "{version}");
        }
        assert_eq!(
            layerfs_persistence::outdated_store(version),
            Some(version),
            "the message is the engine's version refusal itself"
        );
        assert_eq!(outdated_status(&raised).as_deref(), Some(version));
        let wrapped = format!(
            "Store open: physical Store I/O: pack persistence: Refused {{ status: {version:?} }}"
        );
        let daemon = refused("Failed", wrapped);
        assert_eq!(outdated_status(&daemon).as_deref(), Some(version));
        for postgresql in [false, true] {
            assert_eq!(outdated_fix("shop", postgresql, version), None);
            assert_eq!(outdated_fix("shop", postgresql, &daemon.message), None);
        }
    }
    let other = refused(
        "Failed",
        "Store open: pack persistence: Refused { status: \"Closed\" }",
    );
    assert_eq!(outdated_status(&other), None);
    // a refusal no step takes: no fix deletes a sqlite Store (#1706), and a
    // PostgreSQL one is disconnected, which keeps its data
    let none = "SQLite Store schema version 1: not supported by this release";
    assert_eq!(outdated_fix("shop", false, none), None);
    assert_eq!(
        outdated_fix("my pg", true, none).as_deref(),
        Some("layerfs store disconnect 'my pg'")
    );
}

#[cfg(unix)]
/// The `format` section's fix: a format with a step names `store upgrade`,
/// one written before LayerFS 2.0.0 names nothing. One no build converts is
/// disconnected on PostgreSQL, which keeps its data, and names nothing on
/// sqlite, where `store remove` would delete it (#1706).
#[test]
fn a_format_section_never_advises_removing_a_store_written_before_2_0() {
    use layerfs_persistence::upgrade::{Format, FormatStatus};
    let fix = |version, status, postgresql| {
        let format = Format {
            version,
            latest: 9,
            status,
        };
        let section = layerfs_store::admin::status::formats::section(&format, "shop", postgresql);
        section.get_text("fix").map(str::to_owned)
    };
    let (gone, old) = (FormatStatus::Unsupported, FormatStatus::Outdated);
    for version in [None, Some(1), Some(2), Some(3), Some(4)] {
        assert_eq!(fix(version, gone, false), None, "{version:?}");
    }
    for version in 3..=5 {
        assert_eq!(fix(Some(version), gone, true), None, "{version}");
    }
    let is = |call: &str| Some(format!("layerfs store {call} shop"));
    assert_eq!(fix(Some(2), gone, true), is("disconnect"));
    assert_eq!(fix(None, gone, true), is("disconnect"));
    assert_eq!(fix(Some(6), old, true), is("upgrade"));
    assert_eq!(fix(Some(10), FormatStatus::Newer, true), None);
}

#[cfg(unix)]
/// The refusal an open of sqlite Store `shop` gets once its header says
/// `user_version` (at offset 60 of the closed file), which leaves the file
/// as it was; `None` where this filesystem cannot hold a directly opened
/// Store.
fn old_open_refusal(user_version: u32) -> Option<layerfs_protocol::sdk::SdkRefusal> {
    use std::os::unix::fs::PermissionsExt;
    let home = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "layerfs-old-format-{user_version}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
    layerfs_home::disk::open(&home).unwrap();
    let name = layerfs_home::names::StoreName::parse("shop").unwrap();
    if let Err(refusal) = layerfs_store::backend::sqlite::create::create(&home, &name, None) {
        assert!(
            refusal.message.contains("does not carry SQLite locks"),
            "{refusal:?}"
        );
        eprintln!("NOT RUN: this filesystem cannot hold a directly opened Store");
        return None;
    }
    let file = layerfs_home::disk::paths::store_file(&home, "shop");
    let mut bytes = std::fs::read(&file).unwrap();
    bytes[60..64].copy_from_slice(&user_version.to_be_bytes());
    std::fs::write(&file, &bytes).unwrap();
    let record = layerfs_store::admin::record::store::StoreRecord::of(&home, "shop").unwrap();
    let open = layerfs_store::admin::open::args::OpenArgs::in_root(
        &home,
        "shop",
        Some(record.to_record().clone()),
    );
    let refusal = layerfs_store::admin::open::service::with_service(&open, |_| Ok(())).unwrap_err();
    assert!(std::fs::read(&file).unwrap() == bytes, "the file changed");
    let _ = std::fs::remove_dir_all(&home);
    Some(refusal)
}
