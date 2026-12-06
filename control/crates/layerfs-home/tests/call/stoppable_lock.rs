use layerfs_home::disk::layout;
use layerfs_home::lock::flock::{try_lock, unlock};
use layerfs_home::lock::{entity, home};
use std::fs::OpenOptions;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

fn thread_os_tid() -> u64 {
    #[cfg(target_os = "linux")]
    {
        u64::try_from(unsafe { libc::syscall(libc::SYS_gettid) }).unwrap()
    }
    #[cfg(not(target_os = "linux"))]
    {
        0
    }
}

fn wait_until_blocked(tid: &AtomicU64, expect_wchan: &[&str]) {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut os_tid = tid.load(Ordering::Acquire);
    while os_tid == 0 {
        assert!(Instant::now() < deadline, "waiter thread never started");
        std::thread::yield_now();
        os_tid = tid.load(Ordering::Acquire);
    }
    #[cfg(target_os = "linux")]
    {
        let stat_path = format!("/proc/self/task/{os_tid}/stat");
        let wchan_path = format!("/proc/self/task/{os_tid}/wchan");
        loop {
            assert!(
                Instant::now() < deadline,
                "thread {os_tid} never blocked in {expect_wchan:?}"
            );
            let stat = std::fs::read_to_string(&stat_path).unwrap_or_default();
            let state = stat
                .rsplit_once(')')
                .and_then(|(_, rest)| rest.split_whitespace().next())
                .unwrap_or("");
            let wchan = std::fs::read_to_string(&wchan_path).unwrap_or_default();
            if state == "S" && expect_wchan.iter().any(|name| wchan.contains(name)) {
                return;
            }
            std::thread::yield_now();
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (os_tid, expect_wchan);
        for _ in 0..1024 {
            std::thread::yield_now();
        }
    }
}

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
    let stop_waiter = Arc::clone(&stop);
    let waiter_tid = Arc::new(AtomicU64::new(0));
    let waiter_tid_ref = Arc::clone(&waiter_tid);
    let wait_path = lock_path.clone();
    let waiter = std::thread::spawn(move || {
        waiter_tid_ref.store(thread_os_tid(), Ordering::Release);
        let started = Instant::now();
        let res = entity::take_stoppable(
            &wait_path,
            Duration::from_secs(10),
            "waiter",
            Some(&stop_waiter),
        );
        (res, started.elapsed())
    });

    wait_until_blocked(&waiter_tid, &["nanosleep", "nsleep", "hrtimeout"]);
    stop.store(true, Ordering::Release);

    let (res, elapsed) = waiter.join().unwrap();
    let Err(err) = res else {
        panic!("expected stop wakeup while entity lock is held");
    };
    assert_eq!(err.code, "Stopped", "{err:?}");
    assert!(elapsed < Duration::from_secs(2), "elapsed={elapsed:?}");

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
    let waiter1_tid = Arc::new(AtomicU64::new(0));
    let waiter1_tid_ref = Arc::clone(&waiter1_tid);
    let wait_dir1 = dir.clone();
    let waiter1 = std::thread::spawn(move || {
        waiter1_tid_ref.store(thread_os_tid(), Ordering::Release);
        let started = Instant::now();
        let res = home::take_stoppable(&wait_dir1, Some(&flag1));
        (res, started.elapsed())
    });
    wait_until_blocked(&waiter1_tid, &["futex"]);
    stop1.store(true, Ordering::Release);
    let (res1, elapsed1) = waiter1.join().unwrap();
    let Err(err) = res1 else {
        panic!("expected Stopped on HELD");
    };
    assert_eq!(err.code, "Stopped", "{err:?}");
    assert!(elapsed1 < Duration::from_secs(2), "elapsed={elapsed1:?}");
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
    let waiter2_tid = Arc::new(AtomicU64::new(0));
    let waiter2_tid_ref = Arc::clone(&waiter2_tid);
    let wait_dir2 = dir.clone();
    let waiter2 = std::thread::spawn(move || {
        waiter2_tid_ref.store(thread_os_tid(), Ordering::Release);
        let started = Instant::now();
        let res = home::take_stoppable(&wait_dir2, Some(&flag2));
        (res, started.elapsed())
    });
    wait_until_blocked(&waiter2_tid, &["nanosleep", "nsleep", "hrtimeout"]);
    stop2.store(true, Ordering::Release);
    let (res2, elapsed2) = waiter2.join().unwrap();
    let Err(err) = res2 else {
        panic!("expected Stopped on flock");
    };
    assert_eq!(err.code, "Stopped", "{err:?}");
    assert!(elapsed2 < Duration::from_secs(2), "elapsed={elapsed2:?}");
    unlock(&lock_file);
    drop(lock_file);

    // Stopping inside flock loop must have released HELD.
    let after = home::take(&dir).expect("home::take after flock stop must not deadlock");
    drop(after);
    let _ = std::fs::remove_dir_all(&dir);
}
