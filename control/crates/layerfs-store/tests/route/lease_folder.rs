//! A lease whose folder cannot be made is not held. The fault is a dangling
//! link where the folder must be: reading it is an absent folder and making
//! it fails for every user, so the refusal comes from making the folder and
//! not from an earlier read.
use layerfs_home::disk;
use layerfs_home::disk::paths;
use layerfs_home::names::StoreName;
use layerfs_protocol::sdk::SdkValue;
use layerfs_store::admin::record::intent;
use layerfs_store::{
    admin::open::lease, backend::sqlite::create, backend::sqlite::family, Related,
};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

struct Home(PathBuf);

impl Home {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let path = std::env::temp_dir().join(format!(
            "layerfs-lease-folder-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        disk::open(&path).unwrap();
        create::create(&path, &StoreName::parse("shop").unwrap(), None).unwrap();
        Self(path)
    }

    fn lease_file(&self) -> PathBuf {
        paths::lease_dir(&self.0, "shop").join(std::process::id().to_string())
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn related() -> Related {
    Related {
        store_idle: |_, _| Ok(()),
        store_idle_except: None,
        can_remove_project: |_, _| Ok(()),
    }
}

/// Puts a dangling link where the lease folder must be, tries to take the
/// lease and answers its refusal.
fn hold_with_a_blocked_folder(home: &Home) -> (PathBuf, layerfs_protocol::sdk::SdkRefusal) {
    let folder = paths::lease_dir(&home.0, "shop");
    if folder.is_dir() {
        std::fs::remove_dir(&folder).unwrap();
    }
    std::os::unix::fs::symlink(home.0.join("nowhere"), &folder).unwrap();
    let refusal = match lease::hold(&home.0, "shop") {
        Ok(_) => panic!("the lease was taken with its folder blocked"),
        Err(refusal) => refusal,
    };
    (folder, refusal)
}

#[test]
fn a_lease_folder_that_cannot_be_made_leaves_no_holder() {
    let home = Home::new();
    let (folder, refusal) = hold_with_a_blocked_folder(&home);
    assert_eq!(refusal.code, "Failed");
    assert!(
        refusal.message.contains(&folder.display().to_string()),
        "{}",
        refusal.message
    );
    assert!(!lease::held_here(&home.0, "shop"));

    std::fs::remove_file(&folder).unwrap();
    let lease = lease::hold(&home.0, "shop").unwrap();
    assert!(home.lease_file().is_file());
    assert!(lease::held_here(&home.0, "shop"));
    drop(lease);
    assert!(!lease::held_here(&home.0, "shop"));
    assert!(!home.lease_file().exists());
}

#[test]
fn admission_keeps_an_operation_that_ended_after_recovery() {
    use layerfs_home::record::intent::Op;
    use layerfs_store::admin::record::store::StoreRecord;

    for uncertain in [false, true] {
        let home = Home::new();
        let old = Op::begin(intent::RESTORE, "install", SdkValue::Null)
            .unwrap()
            .unowned();
        let old = if uncertain { old.as_uncertain() } else { old };
        let record = StoreRecord::of(&home.0, "shop")
            .unwrap()
            .with("op", old.to_record().clone());
        record.write(&home.0).unwrap();
        // Reads can still lease this Store. A remove cannot publish over
        // the interrupted restore until explicit recovery resolves it.
        drop(lease::hold(&home.0, "shop").unwrap());
        let op = Op::begin(intent::REMOVE, "check", SdkValue::Null).unwrap();
        let error = family::begin(&home.0, "shop", &op, related(), |_| Ok(())).unwrap_err();
        assert_eq!(error.code, "Busy");
        assert_eq!(error.detail.get_text("op"), Some(old.id()));
        let after = StoreRecord::of(&home.0, "shop").unwrap();
        assert_eq!(after.to_record(), record.to_record());
    }
}

#[test]
fn an_exclusive_operation_runs_in_this_process_once_the_fault_is_repaired() {
    let home = Home::new();
    let (folder, _) = hold_with_a_blocked_folder(&home);
    std::fs::remove_file(&folder).unwrap();
    let op = intent::begin(&home.0, "shop", intent::REMOVE, "check", SdkValue::Null).unwrap();
    family::begin(&home.0, "shop", &op, related(), |_| Ok(())).unwrap();
    let reader = lease::probe(&home.0, "shop").unwrap();
    let blocked = family::settle(&home.0, "shop", related(), &op).unwrap_err();
    assert_eq!(blocked.code, "InUse");
    drop(reader);
    let guard = family::settle(&home.0, "shop", related(), &op).unwrap();
    assert!(!home.lease_file().exists());
    assert_eq!(lease::probe(&home.0, "shop").unwrap_err().code, "InUse");
    drop(guard);
    lease::probe(&home.0, "shop").unwrap();
}
