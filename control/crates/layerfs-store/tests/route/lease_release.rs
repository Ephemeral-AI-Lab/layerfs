use layerfs_home::disk;
use layerfs_home::disk::paths;
use layerfs_home::names::StoreName;
use layerfs_store::{admin::open::lease, backend::sqlite::create};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

struct Home(PathBuf);

impl Home {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let path = std::env::temp_dir().join(format!(
            "layerfs-lease-release-{}-{}",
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

#[test]
fn explicit_release_removes_only_the_final_use() {
    let home = Home::new();
    let one = lease::hold(&home.0, "shop").unwrap();
    let two = lease::hold(&home.0, "shop").unwrap();
    one.release().unwrap();
    assert!(home.lease_file().is_file());
    two.release().unwrap();
    assert!(!home.lease_file().exists());

    let absent = lease::hold(&home.0, "shop").unwrap();
    std::fs::remove_file(home.lease_file()).unwrap();
    absent.release().unwrap();
}

#[test]
fn a_shared_use_keeps_the_lease_until_it_ends_too() {
    let home = Home::new();
    let one = lease::hold(&home.0, "shop").unwrap();
    let two = one.share();
    drop(one);
    assert!(home.lease_file().is_file() && lease::held_here(&home.0, "shop"));
    drop(two);
    assert!(!home.lease_file().exists() && !lease::held_here(&home.0, "shop"));
}

#[test]
fn a_worker_joining_a_local_holder_keeps_the_guard_until_final_release() {
    use layerfs_home::lock::entity;

    let home = Home::new();
    let path = home.0.join("store/.shop.users.lock");
    let exclusive = || entity::try_current(&path, true).unwrap();
    let busy = exclusive().unwrap();
    assert!(matches!(lease::hold_worker(&home.0, "shop"), Err(e) if e.code == "InUse"));
    assert!(matches!(lease::hold(&home.0, "shop"), Err(e) if e.code == "InUse"));
    assert!(!home.lease_file().exists());
    drop(busy);

    let local = lease::hold(&home.0, "shop").unwrap();
    assert!(exclusive().is_none());
    let worker = lease::hold_worker(&home.0, "shop").unwrap();
    let joined = lease::hold_worker(&home.0, "shop").unwrap();
    let shared = worker.share();
    worker.release().unwrap();
    joined.release().unwrap();
    shared.release().unwrap();
    assert!(exclusive().is_none());
    assert!(home.lease_file().is_file());
    local.release().unwrap();
    assert!(exclusive().is_some());
    assert!(!home.lease_file().exists());
}

#[test]
fn a_lost_pid_file_cannot_hide_a_local_reader_or_its_last_share() {
    use layerfs_home::lock::entity;

    let home = Home::new();
    let lease = lease::hold(&home.0, "shop").unwrap();
    let another = lease.share();
    let path = home.0.join("store/.shop.users.lock");
    std::fs::remove_file(home.lease_file()).unwrap();
    let exclusive = || entity::try_current(&path, true).unwrap();
    assert!(exclusive().is_none());
    drop(lease);
    assert!(exclusive().is_none());
    another.release().unwrap();
    assert!(exclusive().is_some());
}

#[test]
fn concurrent_releases_leave_no_process_holder() {
    use std::sync::mpsc;
    use std::time::Duration;

    let home = Home::new();
    let original = lease::hold_worker(&home.0, "shop").unwrap();
    let (done, completed) = mpsc::channel();
    let mut starts = Vec::new();
    for _ in 0..8 {
        let (start, ready) = mpsc::channel();
        starts.push(start);
        let lease = original.share();
        let done = done.clone();
        std::thread::spawn(move || {
            ready.recv_timeout(Duration::from_secs(10)).unwrap();
            done.send(lease.release()).unwrap();
        });
    }
    drop(done);
    drop(original);
    assert!(home.lease_file().is_file());
    for start in starts {
        start.send(()).unwrap();
    }
    for _ in 0..8 {
        completed
            .recv_timeout(Duration::from_secs(10))
            .unwrap()
            .unwrap();
    }
    assert!(!lease::held_here(&home.0, "shop"));
    assert!(!home.lease_file().exists());
}

#[test]
fn explicit_release_reports_a_failed_unlink() {
    let home = Home::new();
    let lease = lease::hold(&home.0, "shop").unwrap();
    let file = home.lease_file();
    std::fs::remove_file(&file).unwrap();
    std::fs::create_dir(&file).unwrap();
    assert_eq!(lease.release().unwrap_err().code, "Failed");
    assert!(file.is_dir());
    assert!(!lease::held_here(&home.0, "shop"));
}
