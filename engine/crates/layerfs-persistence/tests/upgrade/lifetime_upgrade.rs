//! Upgrade Store X consuming custody, borrowed-X confirmations and
//! `recorded_variant` Store S / `variant: null` behavior.
#![cfg(any(target_os = "macos", target_os = "linux"))]

use crate::support;
use layerfs_persistence::upgrade::{
    sqlite_format_evidence, upgrade_sqlite, UpgradeError, UpgradeOutcome, UpgradeRequest,
};
use layerfs_persistence::{Lifetime, PersistenceConfig, SqliteHandles, SqlitePersistenceProfile};
use rusqlite::Connection;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use support::small_step;
use support::upgrade::{store_state, SQLITE_FIXTURES};
use support::Temp;

fn request(cancel: &AtomicBool) -> UpgradeRequest<'_> {
    UpgradeRequest {
        cancel,
        failpoint: None,
    }
}

fn current_config(path: &Path) -> PersistenceConfig {
    PersistenceConfig::sqlite(path).with_sqlite_profile(SqlitePersistenceProfile::Normal)
}

#[test]
fn upgrade_refuses_store_s_before_effects_and_succeeds_after_release() {
    let temp = Temp::new("upg-lifetime");
    let path = small_step::old_copy(temp.path(), SQLITE_FIXTURES[0]);
    let before = store_state(&path);

    let store_s = Lifetime::store_shared(&path).unwrap();
    let ev = small_step::evidence(&path).unwrap();
    assert_eq!(
        ev.variant.as_deref(),
        Some(small_step::VARIANT),
        "S shared keeps variant"
    );

    let cancel = AtomicBool::new(false);
    let refused = small_step::upgrade(&path, &request(&cancel), &mut |_| {});
    assert!(
        matches!(refused, Err(UpgradeError::InUse(_))),
        "{refused:?}"
    );
    assert_eq!(
        store_state(&path),
        before,
        "refused upgrade before effects changed nothing"
    );
    drop(store_s);

    let report = small_step::upgrade(&path, &request(&cancel), &mut |_| {}).unwrap();
    assert_eq!(report.outcome, UpgradeOutcome::Upgraded);
    assert!(
        report.warnings.is_empty(),
        "borrowed-X confirmations had no warnings: {:?}",
        report.warnings
    );

    // `Current` performs no cleanup of legacy unmarked rows.
    {
        let c = Connection::open(&path).unwrap();
        c.execute(
            "INSERT INTO gc_intent(op_id,kind,scope_kind,scope_id,state,uncertain,updated_ms) \
             SELECT randomblob(16),'mount','store',catalog_id,'live',0,42 FROM history_meta",
            [],
        )
        .unwrap();
        c.close().unwrap();
    }
    let second = small_step::upgrade(&path, &request(&cancel), &mut |_| {}).unwrap();
    assert_eq!(second.outcome, UpgradeOutcome::Current);
    assert!(second.warnings.is_empty());
    {
        let c = Connection::open(&path).unwrap();
        let count: i64 = c
            .query_row(
                "SELECT count(*) FROM gc_intent WHERE updated_ms=42",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 1, "Current left the legacy row untouched");
        c.close().unwrap();
    }
}

#[test]
fn cached_session_refuses_upgrade_and_evidence_variant_null_under_x() {
    let temp = Temp::new("upg-session-ev");
    let p = temp.join("store.sqlite");
    drop(
        SqliteHandles::create(
            current_config(&p),
            layerfs_storage::StoragePolicy::frozen_default(),
            &layerfs_history::HistoryCatalogConfig {
                binding_key: b"upg-current-binding".to_vec(),
                cursor_key: [79; 32],
                incarnation: 1,
            },
        )
        .unwrap()
        .seal()
        .unwrap(),
    );
    let binding = b"upg-current-binding";
    let cursor = [79; 32];

    let cached = SqliteHandles::open_writable(current_config(&p), binding, cursor).unwrap();
    let cancel = AtomicBool::new(false);
    let err = upgrade_sqlite(&p, &request(&cancel), &mut |_| {}).unwrap_err();
    assert!(
        matches!(err, UpgradeError::InUse(_)),
        "open Session Store S refuses upgrade: {err:?}"
    );
    drop(cached);

    let ok = upgrade_sqlite(&p, &request(&cancel), &mut |_| {}).unwrap();
    assert_eq!(ok.outcome, UpgradeOutcome::Current);
    assert!(
        ok.warnings.is_empty(),
        "after close both confirmations borrow X: {:?}",
        ok.warnings
    );

    // Evidence parity on a format-4 small-step Store (`recorded_variant` non-trivial).
    std::fs::create_dir_all(temp.path().join("old")).unwrap();
    let old = small_step::old_copy(temp.path().join("old").as_path(), SQLITE_FIXTURES[0]);
    let base = small_step::evidence(&old).unwrap();
    assert_eq!(base.variant.as_deref(), Some(small_step::VARIANT));

    // Beside Store S and directory Writer lane holder: exact baseline JSON fields.
    let s_guard = Lifetime::store_shared(&old).unwrap();
    let dir_fd = std::fs::File::open(old.parent().unwrap()).unwrap();
    let lane_guard =
        nix::fcntl::Flock::lock(dir_fd, nix::fcntl::FlockArg::LockExclusiveNonblock).unwrap();
    let beside = small_step::evidence(&old).unwrap();
    assert_eq!(
        beside, base,
        "identical format evidence beside S and lane holder"
    );
    assert!(sqlite_format_evidence(&old).is_ok());
    drop(lane_guard);
    drop(s_guard);

    // Under Store X (`variant: null`, not `Busy` error, header fields unchanged).
    let x_guard = Lifetime::store_exclusive(&old).unwrap();
    let under_x = small_step::evidence(&old).unwrap();
    assert_eq!(
        under_x.variant, None,
        "Store X contention yields variant null"
    );
    assert_eq!(under_x.raw, base.raw);
    assert_eq!(under_x.format.version, base.format.version);
    assert_eq!(under_x.format.status, base.format.status);
    drop(x_guard);

    // Hard-linked (`nlink > 1`) Store: raw header fields remain, `variant: null`.
    let hard = temp.path().join("old-hard.sqlite");
    std::fs::hard_link(&old, &hard).unwrap();
    let on_hard = small_step::evidence(&hard).unwrap();
    assert_eq!(on_hard.variant, None);
    assert_eq!(on_hard.raw, base.raw);
    std::fs::remove_file(&hard).unwrap();
}
