use layerfs_home::disk::layout;
use layerfs_home::lock::flock::{try_lock, unlock};
use layerfs_home::lock::{entity, home};
use std::fs::OpenOptions;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

#[test]
fn entity_take_stoppable_wakes_while_held() {
    let dir = std::env::temp_dir().join(format!("lfs-stop-entity-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let lock_path = dir.join("entity.lock");

    let (ready_tx, ready_rx) = mpsc::channel();
    let (drop_tx, drop_rx) = mpsc::channel();
    let held_path = lock_path.clone();
    let holder = std::thread::spawn(move || {
        let _guard = entity::take(&held_path, Duration::from_secs(10), "holder").unwrap();
        ready_tx.send(()).unwrap();
        let _ = drop_rx.recv_timeout(Duration::from_secs(5));
    });
    ready_rx.recv_timeout(Duration::from_secs(2)).unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop);
    let stopper = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(60));
        stop_flag.store(true, Ordering::Release);
    });

    let started = Instant::now();
    let Err(err) =
        entity::take_stoppable(&lock_path, Duration::from_secs(10), "waiter", Some(&stop))
    else {
        panic!("expected stop wakeup while entity lock is held");
    };
    let elapsed = started.elapsed();
    assert_eq!(err.code, "Stopped", "{err:?}");
    assert!(elapsed < Duration::from_secs(2), "elapsed={elapsed:?}");

    stopper.join().unwrap();
    let _ = drop_tx.send(());
    holder.join().unwrap();

    let _guard = entity::take(&lock_path, Duration::from_secs(2), "after").unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn home_take_stoppable_wakes_on_held_and_flock_without_leaking() {
    let dir = std::env::temp_dir().join(format!("lfs-stop-home-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    layout::create(&dir).unwrap();

    // 1. In-process HELD contention from another thread.
    let (ready_tx, ready_rx) = mpsc::channel();
    let (drop_tx, drop_rx) = mpsc::channel();
    let held_dir = dir.clone();
    let holder = std::thread::spawn(move || {
        let _held = home::take(&held_dir).unwrap();
        ready_tx.send(()).unwrap();
        let _ = drop_rx.recv_timeout(Duration::from_secs(5));
    });
    ready_rx.recv_timeout(Duration::from_secs(2)).unwrap();

    let stop1 = Arc::new(AtomicBool::new(false));
    let flag1 = Arc::clone(&stop1);
    let stopper1 = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(60));
        flag1.store(true, Ordering::Release);
    });
    let started = Instant::now();
    let Err(err) = home::take_stoppable(&dir, Some(&stop1)) else {
        panic!("expected Stopped on HELD");
    };
    assert_eq!(err.code, "Stopped", "{err:?}");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "elapsed={:?}",
        started.elapsed()
    );
    stopper1.join().unwrap();
    let _ = drop_tx.send(());
    holder.join().unwrap();

    // 2. Cross-process / OS flock contention (HELD free, flock held directly).
    let lock_file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join("layerfs.lock"))
        .unwrap();
    assert!(try_lock(&lock_file, true).unwrap());

    let stop2 = Arc::new(AtomicBool::new(false));
    let flag2 = Arc::clone(&stop2);
    let stopper2 = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(60));
        flag2.store(true, Ordering::Release);
    });
    let started = Instant::now();
    let Err(err) = home::take_stoppable(&dir, Some(&stop2)) else {
        panic!("expected Stopped on flock");
    };
    assert_eq!(err.code, "Stopped", "{err:?}");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "elapsed={:?}",
        started.elapsed()
    );
    stopper2.join().unwrap();
    unlock(&lock_file);
    drop(lock_file);

    // Stopping inside flock loop must have released HELD.
    let after = home::take(&dir).expect("home::take after flock stop must not deadlock");
    drop(after);
    let _ = std::fs::remove_dir_all(&dir);
}
