//! A nested lock survives a guard dropped on either thread. Unix also
//! shares a lock across different spellings of the same home.
#[cfg(unix)]
use layerfs_home::lock::flock::{try_lock, unlock};
use layerfs_home::lock::home::{self, HomeLock};
use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(unix)]
use std::sync::{mpsc, Arc};
#[cfg(unix)]
use std::time::Duration;

/// A fresh home folder for one test.
fn fresh(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("layerfs-home-lock-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

#[cfg(unix)]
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

// An exclusive Windows handle denies a second open until the last drop.
// A missing path or any other I/O failure must not count as contention.
#[cfg(windows)]
fn free_to_others(home: &Path) -> bool {
    match OpenOptions::new()
        .read(true)
        .write(true)
        .open(home.join("layerfs.lock"))
    {
        Ok(_) => true,
        Err(error) if error.raw_os_error() == Some(32) => false, // ERROR_SHARING_VIOLATION
        Err(error) => panic!("probe home lock: {error}"),
    }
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

#[cfg(unix)]
/// `path` spelled relative to this process's current folder.
fn relative(path: &Path) -> PathBuf {
    let cwd = std::env::current_dir().unwrap();
    let mut spelled: PathBuf = cwd.components().skip(1).map(|_| "..").collect();
    spelled.push(path.strip_prefix("/").unwrap());
    spelled
}

#[cfg(unix)]
/// Takes `home`, then `other` nested on this thread. Answers the second
/// take's refusal code if it did not come at once (a stop after 5 s stands
/// in for the 120 s wait), and whether others can take the lock once both
/// takes ended.
fn nested(home: &Path, other: &Path) -> (Option<String>, bool) {
    let outer = home::take(home).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let (taken, wait) = mpsc::channel::<()>();
    let flag = Arc::clone(&stop);
    let timer = std::thread::spawn(move || {
        if wait.recv_timeout(Duration::from_secs(5)).is_err() {
            flag.store(true, Ordering::Release);
        }
    });
    let inner = home::take_stoppable(other, Some(&stop));
    let _ = taken.send(());
    timer.join().unwrap();
    let refused = inner.as_ref().err().map(|refusal| refusal.code.to_string());
    drop(inner);
    drop(outer);
    (refused, free_to_others(home))
}

#[cfg(unix)]
#[test]
fn home_lock_takes_every_spelling_of_one_home_at_once() {
    let base = fresh("spellings");
    std::fs::create_dir_all(&base).unwrap();
    let home = base.join("home");
    let link = base.join("link");
    std::os::unix::fs::symlink(&home, &link).unwrap();
    let spellings = [
        ("relative", relative(&home)),
        (
            "trailing slash",
            PathBuf::from(format!("{}/", home.display())),
        ),
        ("dot-dot", base.join("home/../home")),
        ("symlink", link.clone()),
    ];
    let mut wrong = Vec::new();
    for (name, other) in &spellings {
        for (first, second) in [(&home, other), (other, &home)] {
            // The home folder does not exist yet when it is first locked,
            // except through the symlink, which needs its target.
            let _ = std::fs::remove_dir_all(&home);
            if first == &link {
                std::fs::create_dir(&home).unwrap();
            }
            let (refused, free) = nested(first, second);
            if refused.is_some() || !free {
                wrong.push(format!(
                    "{name}: {} then {}: refused {refused:?}, free after {free}",
                    first.display(),
                    second.display()
                ));
            }
        }
    }
    let _ = std::fs::remove_dir_all(&base);
    assert!(wrong.is_empty(), "{wrong:#?}");
}
