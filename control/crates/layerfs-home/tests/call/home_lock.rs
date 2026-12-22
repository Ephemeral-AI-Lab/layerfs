//! The home lock's `flock` stays held until the last take of its thread
//! ends, whichever guard drops first and on whichever thread.
use layerfs_home::lock::flock::{try_lock, unlock};
use layerfs_home::lock::home::{self, HomeLock};
use std::fs::OpenOptions;
use std::path::{Path, PathBuf};

/// A fresh home folder for one test.
fn fresh(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("layerfs-home-lock-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

/// Whether another open file description, as another process holds, can
/// take `layerfs.lock` now; a lock it takes is released at once.
fn free_to_others(home: &Path) -> bool {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(home.join("layerfs.lock"))
        .unwrap();
    let taken = try_lock(&file, true).unwrap();
    if taken {
        unlock(&file);
    }
    taken
}

/// Takes `home` twice on this thread, ends the first take with `end_first`,
/// and answers whether others could take the lock before and after the
/// second take ended.
fn outer_ends_first(home: &Path, end_first: impl FnOnce(HomeLock)) -> (bool, bool) {
    let outer = home::take(home).unwrap();
    let inner = home::take(home).unwrap();
    end_first(outer);
    let early = free_to_others(home);
    drop(inner);
    let after = free_to_others(home);
    (early, after)
}

#[test]
fn home_lock_survives_dropping_the_first_guard() {
    let dir = fresh("first-guard");
    let (early, after) = outer_ends_first(&dir, drop);
    let _ = std::fs::remove_dir_all(&dir);
    assert!(!early, "the second guard still holds the home lock");
    assert!(after, "the last guard releases the home lock");
}

#[test]
fn home_lock_survives_the_first_guard_dropped_on_another_thread() {
    let dir = fresh("other-thread");
    let (early, after) = outer_ends_first(&dir, |outer| {
        std::thread::spawn(move || drop(outer)).join().unwrap();
    });
    let _ = std::fs::remove_dir_all(&dir);
    assert!(!early, "the second guard still holds the home lock");
    assert!(after, "the last guard releases the home lock");
}
