//! A read's use of a lease a call's checked admission took (`share_claimed`,
//! #1666): counted atomically with the lease's other uses, so the lease
//! lasts until its last reader ends, whichever reader took it; never a use
//! of a lease an exclusive operation holds, which a read must ask for
//! through the checked admission instead.
use layerfs_home::disk;
use layerfs_home::disk::paths;
use layerfs_home::names::StoreName;
use layerfs_store::{admin::open::lease, backend::sqlite::create};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc;
use std::time::Duration;

/// How long a step waits for the other thread.
const SOON: Duration = Duration::from_secs(5);

struct Home(PathBuf);

impl Home {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let path = std::env::temp_dir().join(format!(
            "layerfs-lease-shared-{}-{}",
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

/// Reader A takes the lease, reader B shares it, A ends while B still
/// reads: the lease stays until B ends, and then none is left.
#[test]
fn a_shared_lease_lasts_until_its_last_reader_ends() {
    let home = Home::new();
    let (to_a, a_hears) = mpsc::channel::<()>();
    let (to_b, b_hears) = mpsc::channel::<()>();
    let (told, hear) = mpsc::channel::<&str>();
    let root = home.0.clone();
    let told_a = told.clone();
    let a = std::thread::spawn(move || {
        let lease = lease::hold(&root, "shop").unwrap();
        told_a.send("a holds").unwrap();
        a_hears.recv_timeout(SOON).unwrap();
        drop(lease);
        told_a.send("a ended").unwrap();
    });
    assert_eq!(hear.recv_timeout(SOON).unwrap(), "a holds");
    let root = home.0.clone();
    let b = std::thread::spawn(move || {
        let lease = lease::share_claimed(&root, "shop").expect("a's lease is shared");
        told.send("b holds").unwrap();
        b_hears.recv_timeout(SOON).unwrap();
        drop(lease);
        told.send("b ended").unwrap();
    });
    assert_eq!(hear.recv_timeout(SOON).unwrap(), "b holds");
    to_a.send(()).unwrap();
    assert_eq!(hear.recv_timeout(SOON).unwrap(), "a ended");
    assert!(home.lease_file().is_file(), "b still reads under it");
    assert!(lease::held_here(&home.0, "shop"));
    to_b.send(()).unwrap();
    assert_eq!(hear.recv_timeout(SOON).unwrap(), "b ended");
    a.join().unwrap();
    b.join().unwrap();
    assert!(!home.lease_file().exists() && !lease::held_here(&home.0, "shop"));
    let shared = lease::share_claimed(&home.0, "shop");
    assert!(shared.is_none(), "nothing to share");
    assert!(!home.lease_file().exists(), "asking wrote nothing");
}

/// A lease an exclusive operation holds without the checked admission
/// (`hold_locked`, as compaction and the Store's own steps take it) is
/// never shared: a read asks through `hold`, whose check sees the
/// operation's record.
#[test]
fn an_exclusive_lease_is_never_shared() {
    let home = Home::new();
    let exclusive = lease::hold_locked(&home.0, "shop").unwrap();
    assert!(lease::share_claimed(&home.0, "shop").is_none());
    let claimed = lease::hold(&home.0, "shop").unwrap();
    let shared = lease::share_claimed(&home.0, "shop").expect("a claimed use");
    drop((claimed, shared));
    assert!(lease::share_claimed(&home.0, "shop").is_none());
    assert!(home.lease_file().is_file(), "the exclusive use keeps it");
    drop(exclusive);
    assert!(!home.lease_file().exists());
}

/// Readers that share the lease while its first holder releases it: each
/// share is either refused (the lease went) or keeps the file while it
/// lasts, and none is left after.
#[test]
fn sharing_races_the_last_release() {
    let home = Home::new();
    for _ in 0..200 {
        let first = lease::hold(&home.0, "shop").unwrap();
        let root = home.0.clone();
        let file = home.lease_file();
        let reader = std::thread::spawn(move || match lease::share_claimed(&root, "shop") {
            Some(lease) => {
                assert!(file.is_file(), "a shared lease has its file");
                drop(lease);
            }
            None => assert!(!lease::held_here(&root, "shop") || file.is_file()),
        });
        drop(first);
        reader.join().unwrap();
        assert!(!home.lease_file().exists() && !lease::held_here(&home.0, "shop"));
    }
}
