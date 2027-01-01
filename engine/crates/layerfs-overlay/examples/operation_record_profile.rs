//! One count-driven diagnostic with exact plans and actual scoped SQLite work.
//! Usage: indexed_operation_record_profile NEW_DATABASE_PATH [UNRELATED_ROWS].
//! The caller retains the fresh database artifact; this is no timing/cold proof.
use layerfs_overlay::{
    IndexedOperationRecordApply, IndexedOperationRecordChange, IndexedOperationRecordKey,
    IndexedOperationRecordScope, MaintenanceCursor, OperationRecordExpectedValue, Overlay,
    ProfileConfig, OPERATION_RECORD_BYTES,
};
use std::{error::Error, path::Path};
#[path = "../tests/support/explain.rs"]
mod explain;

fn key(kind: u32, number: u64) -> IndexedOperationRecordKey {
    let mut key = [0; 32];
    key[24..].copy_from_slice(&number.to_be_bytes());
    IndexedOperationRecordKey { kind, key }
}
fn put(key: IndexedOperationRecordKey, value: Vec<u8>) -> IndexedOperationRecordChange {
    IndexedOperationRecordChange {
        key,
        expected: OperationRecordExpectedValue::Missing,
        value: Some(value),
    }
}
fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args().skip(1);
    let path = args.next().ok_or("a fresh database path is required")?;
    let population = args
        .next()
        .map(|s| s.parse::<u64>())
        .transpose()?
        .unwrap_or(1024);
    if args.next().is_some() {
        return Err(
            "usage: indexed_operation_record_profile NEW_DATABASE_PATH [UNRELATED_ROWS]".into(),
        );
    }
    let db = Overlay::create(Path::new(&path), ProfileConfig::default())?;
    println!(
        "artifact={path:?} population={population} profile={:?}",
        db.profile()
    );
    db.open_workspace([12; 32])?;
    let owner = db.acquire_operation(1)?;
    let scope = IndexedOperationRecordScope {
        owner,
        file_scope: 1,
    };
    let other = IndexedOperationRecordScope {
        file_scope: u64::MAX,
        ..scope
    };
    for start in (0..population).step_by(128) {
        let end = start.saturating_add(128).min(population);
        let changes: Vec<_> = (start..end).map(|n| put(key(1, n), vec![])).collect();
        assert_eq!(
            db.indexed_operation_record_apply(other, &changes)?,
            IndexedOperationRecordApply::Applied
        );
    }
    assert_eq!(
        db.indexed_operation_record_apply(scope, &[put(key(1, 7), vec![7; 8192])])?,
        IndexedOperationRecordApply::Applied
    );
    let changes: Vec<_> = (0..65).map(|n| put(key(2, n), vec![])).collect();
    assert_eq!(
        db.indexed_operation_record_apply(scope, &changes)?,
        IndexedOperationRecordApply::Applied
    );
    let before = db.diagnostics();
    let value = db
        .indexed_operation_record_get(scope, key(1, 7))?
        .ok_or("missing original value")?;
    assert_eq!(value.as_slice(), [7; 8192]);
    println!(
        "GET result_len={} result_capacity={} work={:?}",
        value.len(),
        value.capacity(),
        db.diagnostics().since(&before)
    );
    drop(value);
    let before = db.diagnostics();
    let keys = db.indexed_operation_record_keys_after(scope, 2, Some(key(2, 0).key))?;
    assert_eq!(keys.len(), 64);
    println!(
        "KEYS rows={} capacity={} work={:?}",
        keys.len(),
        keys.capacity(),
        db.diagnostics().since(&before)
    );
    drop(keys);
    let before = db.diagnostics();
    assert_eq!(
        db.indexed_operation_record_apply(
            scope,
            &[IndexedOperationRecordChange {
                key: key(1, 7),
                expected: OperationRecordExpectedValue::ExactBytes(vec![7; 8192]),
                value: Some(vec![8; 4096]),
            }]
        )?,
        IndexedOperationRecordApply::Applied
    );
    println!("UPDATE {:?}", db.diagnostics().since(&before));
    println!("RESOURCES_BEFORE_RELEASE {:?}", db.resources()?);
    let before = db.diagnostics();
    db.release_operation(owner)?;
    println!("RELEASE {:?}", db.diagnostics().since(&before));
    // The plans come from a closed independent overlay of the same schema:
    // the open one is held exclusively. They precede the cleanup loop so the
    // default population shows them even before the loop's own assertions.
    let plans_path = std::env::temp_dir().join(format!(
        "layerfs-operation-record-profile-plans-{}-{population}.sqlite",
        std::process::id()
    ));
    let plans_db = Overlay::create(&plans_path, ProfileConfig::default())?;
    drop(plans_db);
    let plans = explain::plans(&plans_path, scope, key(1, 7), key(2, 0).key);
    std::fs::remove_file(&plans_path)?;
    for plan in plans {
        println!("PLAN {plan}");
    }
    let mut cursor = MaintenanceCursor::default();
    let mut done = false;
    for turn in 0..population.div_ceil(64).saturating_add(32) {
        let before = db.diagnostics();
        let Some(step) = db.maintain(cursor)? else {
            done = true;
            break;
        };
        assert!(step.work.rows <= 64 && step.work.data_bytes <= OPERATION_RECORD_BYTES as u64);
        println!(
            "CLEANUP turn={turn} step={step:?} work={:?}",
            db.diagnostics().since(&before)
        );
        cursor = step.cursor;
    }
    assert!(done, "declared cleanup turn count exhausted");
    println!("RESOURCES_AFTER_RELEASE {:?}", db.resources()?);
    drop(db);
    println!("LIMITS indexed visited-row counter unavailable; returned rows/bytes and executed VM are observed; logical operation_record bytes exclude pager/journal/OS cache residency; no exclusive CPU or timing claim");
    Ok(())
}
