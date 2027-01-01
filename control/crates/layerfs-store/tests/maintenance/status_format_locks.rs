//! `store status --with format` evidence M1 non-regression with OS flock custody.
#![cfg(target_os = "linux")]

use layerfs_home::disk::{layout, paths};
use layerfs_home::names::StoreName;
use layerfs_persistence::{Lifetime, PersistenceConfig, SqliteHandles, SqlitePersistenceProfile};
use layerfs_protocol::sdk::SdkValue;
use layerfs_store::admin::record::identity::identity_in;
use layerfs_store::admin::record::store::StoreRecord;
use layerfs_store::admin::status::formats::sqlite_evidence;
use layerfs_store::backend::sqlite::create::create;
use std::fs;

#[test]
fn store_status_format_json_parity_across_holders_alias_hardlink_and_x() {
    let home = std::env::temp_dir().join(format!("layerfs-pr4a-fmt-{}", std::process::id()));
    let _ = fs::remove_dir_all(&home);
    layout::create(&home).unwrap();
    create(&home, &StoreName::parse("shop").unwrap(), None).unwrap();
    let file = paths::store_file(&home, "shop");
    let record = StoreRecord::of(&home, "shop").unwrap();
    let identity = identity_in(&record).unwrap();

    let base = sqlite_evidence(&file);
    assert!(
        base.get("error").is_none(),
        "baseline has no error: {base:?}"
    );
    assert_eq!(
        base.get("variant"),
        Some(&SdkValue::Null),
        "schema 5 variant null"
    );
    for key in ["version", "latest", "status", "raw", "variant"] {
        assert!(base.get(key).is_some(), "baseline key {key} present");
    }

    // 1. Idle cached Session.
    let idle = SqliteHandles::open_read_only(
        PersistenceConfig::sqlite(&file).with_sqlite_profile(SqlitePersistenceProfile::Normal),
        &identity.binding,
        identity.cursor_key,
    )
    .unwrap();
    assert_eq!(
        sqlite_evidence(&file),
        base,
        "idle cached Session keeps exact format JSON"
    );

    // 2. Active writer Session + directory Writer lane held: still no `error` and exact JSON.
    let writer = SqliteHandles::open_writable(
        PersistenceConfig::sqlite(&file).with_sqlite_profile(SqlitePersistenceProfile::Normal),
        &identity.binding,
        identity.cursor_key,
    )
    .unwrap();
    let dir_fd = fs::File::open(file.parent().unwrap()).unwrap();
    let lane =
        nix::fcntl::Flock::lock(dir_fd, nix::fcntl::FlockArg::LockExclusiveNonblock).unwrap();
    assert_eq!(
        sqlite_evidence(&file),
        base,
        "active writer and lane keep exact format JSON"
    );
    drop(lane);
    drop(writer);
    drop(idle);

    // 3. Directory alias open + evidence through alias path.
    let alias = home.join("alias-store-dir");
    std::os::unix::fs::symlink(file.parent().unwrap(), &alias).unwrap();
    let alias_file = alias.join("store.sqlite");
    let via_alias_session = SqliteHandles::open_read_only(
        PersistenceConfig::sqlite(&alias_file)
            .with_sqlite_profile(SqlitePersistenceProfile::Normal),
        &identity.binding,
        identity.cursor_key,
    )
    .unwrap();
    assert_eq!(
        sqlite_evidence(&file),
        base,
        "via alias Session: exact JSON"
    );
    assert_eq!(
        sqlite_evidence(&alias_file),
        base,
        "evidence via alias path: exact JSON"
    );
    drop(via_alias_session);
    fs::remove_file(&alias).unwrap();

    // 4. Hard-link raw evidence: header fields readable, variant null, NO `error` map.
    let hard = home.join("hard-store.sqlite");
    fs::hard_link(&file, &hard).unwrap();
    let on_hard = sqlite_evidence(&file);
    assert!(
        on_hard.get("error").is_none(),
        "multi-link emits NO error map: {on_hard:?}"
    );
    assert_eq!(
        on_hard.get("variant"),
        Some(&SdkValue::Null),
        "multi-link variant null"
    );
    for key in ["version", "latest", "status", "raw"] {
        assert_eq!(
            on_hard.get(key),
            base.get(key),
            "raw header field {key} unchanged"
        );
    }
    let via_hard = sqlite_evidence(&hard);
    assert!(via_hard.get("error").is_none());
    for key in ["version", "latest", "status", "raw"] {
        assert_eq!(via_hard.get(key), base.get(key));
    }
    fs::remove_file(&hard).unwrap();
    assert_eq!(
        sqlite_evidence(&file),
        base,
        "back to exact baseline after unlink hard link"
    );

    // 5. Exclusive Store X held (`variant: null`, exact JSON — not `Busy`).
    let x = Lifetime::store_exclusive(&file).unwrap();
    assert_eq!(
        sqlite_evidence(&file),
        base,
        "Store X yields variant: null exact JSON"
    );
    drop(x);

    fs::remove_dir_all(&home).unwrap();
}
