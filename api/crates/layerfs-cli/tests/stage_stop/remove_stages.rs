//! `store.remove` sweeping the ended restore folders its Store's record
//! names (stopfix v1 item 2): the sweep runs under the home lock, as every
//! other sweeper's does, so it never meets a restore folder between its
//! making and its lock (a restore's `Staging::make` makes both under the
//! home lock and takes the folder's lock only after).
use crate::fixture::call;
use crate::gate::park;
use layerfs_api::home::{paths, read_record, with_field, write_record};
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
    let _ = std::fs::remove_dir_all(&home);
}
