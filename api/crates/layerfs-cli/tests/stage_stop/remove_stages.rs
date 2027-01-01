//! `store.remove` sweeping the ended restore folders its Store's record
//! names (stopfix v1 item 2): the sweep runs under the home lock, as every
//! other sweeper's does, so it never meets a restore folder between its
//! making and its lock (a restore's `Staging::make` makes both under the
//! home lock and takes the folder's lock only after).
use crate::fixture::call;
use crate::gate::park;
use layerfs_api::home::{lease, paths, read_record, with_field, write_record};
use layerfs_home::names::HOST_MACHINE;
use layerfs_protocol::sdk::SdkValue;
use std::time::Duration;

#[test]
fn a_removes_restore_sweep_waits_for_the_home_lock() {
    let home = crate::common::tempdir("stage-remove-sweep-home");
    call(&home, &["home", "init"]);
    call(&home, &["store", "create", "s"]);
    // the record names a restore folder an ended restore left
    let path = paths::store_record(&home, "s");
    let record = read_record(&path).unwrap().expect("Store s's record");
    let entry = SdkValue::map([
        ("kind", SdkValue::text("restore_staging")),
        ("on", SdkValue::text(HOST_MACHINE)),
        ("by", SdkValue::text("op-gone")),
        ("at", SdkValue::Int(1)),
    ]);
    let leftovers = SdkValue::List(vec![entry]);
    write_record(&path, &with_field(record, "leftovers", leftovers)).unwrap();
    let mut parked = park(
        &home,
        &["store", "remove", "s"],
        "store.remove",
        "BeforeSweep",
    );
    // a restore starting meanwhile: under the home lock its folder and the
    // folder's lock file are made, and that lock is not taken yet
    let held = layerfs_home::lock::home::take(&home).unwrap();
    let starting = home.join("store").join(".restore-starting");
    std::fs::create_dir(&starting).unwrap();
    std::fs::write(starting.join("lock"), b"").unwrap();
    parked.go();
    std::thread::sleep(Duration::from_secs(1));
    let kept = starting.exists();
    drop(held);
    let ended = parked.ended();
    assert!(
        kept,
        "the remove swept a restore folder while another process held the home lock"
    );
    assert_eq!(ended.status.code(), Some(0), "{ended:?}");
    assert!(!paths::store_dir(&home, "s").exists(), "{ended:?}");
    crate::common::remove_home(&home);
}

#[test]
fn a_kill_after_remove_admission_preserves_the_store_for_retry() {
    let home = crate::common::tempdir("stage-remove-admitted");
    call(&home, &["home", "init"]);
    call(&home, &["store", "create", "s"]);
    let file = paths::store_file(&home, "s");
    let before = std::fs::read(&file).unwrap();
    let parked = park(
        &home,
        &["store", "remove", "s"],
        "store.remove",
        "BeforeDelete",
    );
    let path = paths::store_record(&home, "s");
    let record = read_record(&path).unwrap().unwrap();
    let op = record.get("op").unwrap();
    assert_eq!(op.get_text("phase"), Some("remove"));
    assert_eq!(op.get("uncertain"), Some(&SdkValue::Bool(true)));
    // After handoff, the admitted remover excludes new readers independently
    // of the worker. Probe before unlinking the record and its lock.
    for _ in 0..16 {
        assert_eq!(lease::hold(&home, "s").err().unwrap().code, "Busy");
    }
    parked.sigkill();
    assert_eq!(std::fs::read(&file).unwrap(), before);
    call(&home, &["store", "remove", "s"]);
    assert!(!paths::store_dir(&home, "s").exists());
    crate::common::remove_home(&home);
}

#[test]
fn upgrade_refuses_a_store_recreated_before_admission() {
    let home = crate::common::tempdir("stage-upgrade-replaced");
    call(&home, &["home", "init"]);
    call(&home, &["store", "create", "s"]);
    let mut parked = park(
        &home,
        &["store", "upgrade", "s"],
        "store.upgrade",
        "BeforeAdmission",
    );
    call(&home, &["store", "remove", "s"]);
    call(&home, &["store", "create", "s"]);
    let path = paths::store_record(&home, "s");
    let replacement = std::fs::read(&path).unwrap();
    parked.go();
    let ended = parked.ended();
    assert_eq!(
        ended.refusal().as_ref().and_then(|v| v.get_text("error")),
        Some("Conflict"),
        "{ended:?}"
    );
    assert_eq!(std::fs::read(path).unwrap(), replacement);
    crate::common::remove_home(&home);
}

#[test]
fn removal_preserves_a_different_database_at_the_original_path() {
    let home = crate::common::tempdir("stage-remove-swapped");
    call(&home, &["home", "init"]);
    call(&home, &["store", "create", "s"]);
    call(&home, &["store", "create", "other"]);
    let mut parked = park(
        &home,
        &["store", "remove", "s"],
        "store.remove",
        "BeforeSweep",
    );
    let file = paths::store_file(&home, "s");
    let other = paths::store_file(&home, "other");
    let replacement = std::fs::read(&other).unwrap();
    std::fs::rename(&file, home.join("original")).unwrap();
    std::fs::rename(&other, &file).unwrap();
    parked.go();
    let ended = parked.ended();
    assert_eq!(
        ended.refusal().as_ref().and_then(|v| v.get_text("error")),
        Some("Conflict"),
        "{ended:?}"
    );
    assert_eq!(std::fs::read(file).unwrap(), replacement);
    assert!(paths::store_record(&home, "s").is_file());
    crate::common::remove_home(&home);
}

#[test]
fn removal_rechecks_the_binding_after_admission() {
    changed_remove(false);
}

#[test]
fn removal_preserves_changed_intent_with_the_same_id() {
    changed_remove(true);
}

fn changed_remove(change_op: bool) {
    let home = crate::common::tempdir("stage-remove-replaced");
    call(&home, &["home", "init"]);
    call(&home, &["store", "create", "s"]);
    let mut parked = park(
        &home,
        &["store", "remove", "s"],
        "store.remove",
        "BeforeDelete",
    );
    let file = paths::store_file(&home, "s");
    let before = std::fs::read(&file).unwrap();
    let path = paths::store_record(&home, "s");
    let record = read_record(&path).unwrap().unwrap();
    let Some(SdkValue::Bytes(mut binding)) = record.get("binding").cloned() else {
        panic!("expected binding");
    };
    binding[0] ^= 1;
    let next = if change_op {
        let op = record.get("op").unwrap().clone();
        with_field(
            record,
            "op",
            with_field(op, "phase", SdkValue::text("changed")),
        )
    } else {
        with_field(record, "binding", SdkValue::Bytes(binding))
    };
    write_record(&path, &next).unwrap();
    parked.go();
    let ended = parked.ended();
    assert_eq!(
        ended.refusal().as_ref().and_then(|v| v.get_text("error")),
        Some("Conflict"),
        "{ended:?}"
    );
    let after = read_record(&path).unwrap().unwrap();
    assert_eq!(after, next);
    assert_eq!(std::fs::read(file).unwrap(), before);
    crate::common::remove_home(&home);
}
