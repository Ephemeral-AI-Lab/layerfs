//! A sqlite Store whose file another process holds with an exclusive lock
//! (UI pass 2, LF4 item d): `store doctor` reaches the file, and the Store's
//! node is `not_checked` with reason `busy` (layerfs-project#227 §3.2),
//! never a `store.format` (or `store.identity`) error; once the lock goes it
//! is checked. Records only plus one real Store file on `native`; nothing
//! is written to the Store. Reaches the walk (S1 piece C): built `--no-run`
//! until integration.
use layerfs_api::home::{self, paths, write_entity};
use layerfs_history::HistoryCatalogConfig;
use layerfs_persistence::{PersistenceConfig, SqliteHandles, SqlitePersistenceProfile};
use layerfs_protocol::sdk::SdkValue;
use layerfs_storage::StoragePolicy;
use std::path::{Path, PathBuf};

const BINDING: &[u8] = b"doctor-busy";

fn tempdir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("layerfs-sdb-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn doctor(home: &Path, detail: bool) -> SdkValue {
    let args = SdkValue::map([
        ("store", SdkValue::text("held")),
        ("detail", SdkValue::Bool(detail)),
    ]);
    layerfs_api::call(
        Some(crate::root::root_of(home)),
        "store.doctor",
        args,
        &mut |_| {},
    )
    .unwrap_or_else(|r| panic!("{}: {}", r.code, r.message))
}

/// The Store node's own status word (`ok` when the short form left it out).
fn status(node: &SdkValue) -> &str {
    node.get_text("status").unwrap_or("ok")
}

#[test]
#[cfg_attr(not(feature = "machine"), ignore = "needs the machine feature")]
fn a_store_another_writer_holds_is_busy_not_a_schema_error() {
    let home = tempdir("home");
    layerfs_api::call(
        Some(crate::root::made(&home)),
        "home.init",
        SdkValue::Map(Vec::new()),
        &mut |_| {},
    )
    .unwrap();
    let file = paths::store_file(&home, "held");
    home::private_dir(file.parent().unwrap()).unwrap();
    drop(
        SqliteHandles::create(
            PersistenceConfig::sqlite(&file).with_sqlite_profile(SqlitePersistenceProfile::Normal),
            StoragePolicy::frozen_default(),
            &HistoryCatalogConfig {
                binding_key: BINDING.to_vec(),
                cursor_key: [9; 32],
                incarnation: 1,
            },
        )
        .unwrap(),
    );
    write_entity(
        &paths::store_record(&home, "held"),
        &SdkValue::map([
            ("name", SdkValue::text("held")),
            ("kind", SdkValue::text("sqlite")),
            ("machine", SdkValue::text(layerfs_home::names::HOST_MACHINE)),
            ("binding", SdkValue::Bytes(BINDING.to_vec())),
            ("cursor", SdkValue::Bytes(vec![9; 32])),
        ]),
    )
    .unwrap();

    // another writer holds the file exclusively
    let holder = rusqlite::Connection::open(&file).unwrap();
    holder
        .execute_batch("PRAGMA locking_mode=EXCLUSIVE; BEGIN EXCLUSIVE;")
        .unwrap();
    let long = doctor(&home, true);
    let short = doctor(&home, false);
    for (form, answer) in [("long", &long), ("short", &short)] {
        assert_eq!(answer.get_text("store"), Some("held"), "{form}: {answer:?}");
        assert_eq!(status(answer), "not_checked", "{form}: {answer:?}");
        assert_eq!(
            answer.get_text("reason"),
            Some("busy"),
            "{form}: {answer:?}"
        );
        // a busy file is no identity or format error
        for check in ["store.identity", "store.format"] {
            assert_ne!(answer.get_text("check"), Some(check), "{form}: {answer:?}");
        }
    }
    assert_eq!(long.get_text("id"), Some("store:held"), "{long:?}");

    // the lock goes: the Store is checked, and not busy
    drop(holder);
    let long = doctor(&home, true);
    assert_ne!(long.get_text("reason"), Some("busy"), "{long:?}");
    assert_ne!(status(&long), "not_checked", "{long:?}");
    for check in ["store.identity", "store.format"] {
        assert_ne!(long.get_text("check"), Some(check), "{long:?}");
    }
    let _ = std::fs::remove_dir_all(home);
}
