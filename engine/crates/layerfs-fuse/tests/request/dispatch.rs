//! Calling-thread service, exact retained failure and bounded per-mount drain.
use layerfs_fuse::{DispatchError, FailureView, MountRequests, RequestDisposition};
use layerfs_overlay::{Overlay, ProfileConfig};
use std::{
    future::Future,
    pin::Pin,
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc, Arc, Mutex,
    },
    task::{Context, Poll, Waker},
    time::{Duration, Instant},
};
/// Prints the request, as a retained error does; its source is the cause.
#[derive(Debug)]
struct Outer(std::io::Error);
impl std::fmt::Display for Outer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("original request error")
    }
}
impl std::error::Error for Outer {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}
struct Fixture {
    directory: std::path::PathBuf,
    _db: Vec<Overlay>,
    mounts: Vec<MountRequests>,
}
impl Fixture {
    fn new(label: &str) -> Self {
        let directory =
            std::env::temp_dir().join(format!("layerfs-request-{}-{label}", std::process::id()));
        std::fs::create_dir(&directory).unwrap();
        let mut dbs = Vec::new();
        let mut mounts = Vec::new();
        for tag in [1, 2] {
            let db = Overlay::create(
                &directory.join(format!("{tag}.sqlite")),
                ProfileConfig::default(),
            )
            .unwrap();
            db.open_workspace([8; 32]).unwrap();
            mounts.push(MountRequests::new(
                db.create_kernel_mount_named(1, false).unwrap(),
            ));
            dbs.push(db);
        }
        Self {
            directory,
            _db: dbs,
            mounts,
        }
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}
#[derive(Default)]
struct Event(Mutex<(bool, Option<Waker>)>);
impl Event {
    fn fire(&self) {
        let waker = {
            let mut state = self.0.lock().unwrap();
            state.0 = true;
            state.1.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}
struct Release(Arc<Event>);
impl Drop for Release {
    fn drop(&mut self) {
        self.0.fire();
    }
}
struct Wait {
    event: Arc<Event>,
    entered: Option<mpsc::SyncSender<std::thread::ThreadId>>,
    fence: Option<layerfs_vfs::ports::mount::Fence>,
}
impl Future for Wait {
    type Output = RequestDisposition;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut state = self.event.0.lock().unwrap();
        if state.0 || self.fence.as_ref().is_some_and(|fence| fence.stopped()) {
            return Poll::Ready(RequestDisposition::Complete);
        }
        state.1 = Some(cx.waker().clone());
        drop(state);
        if let Some(entered) = self.entered.take() {
            entered.send(std::thread::current().id()).unwrap();
        }
        Poll::Pending
    }
}
#[test]
fn original_wakeup_resumes_the_receiving_thread_and_drain_waits_for_it() {
    let f = Fixture::new("wake");
    let mount = f.mounts[0].clone();
    let event = Arc::new(Event::default());
    let release = Release(event.clone());
    let (entered, receive) = mpsc::sync_channel(1);
    let (done, joined) = mpsc::sync_channel(1);
    let worker = std::thread::spawn(move || {
        let id = std::thread::current().id();
        mount
            .receive()
            .unwrap()
            .request(0)
            .unwrap()
            .serve(Box::pin(Wait {
                event,
                entered: Some(entered),
                fence: None,
            }))
            .unwrap();
        done.send(id).unwrap();
    });
    let id = receive.recv_timeout(Duration::from_secs(3)).unwrap();
    assert_eq!(f.mounts[0].work().unwrap().active, 1);
    f.mounts[0].stop_receive().unwrap();
    assert_eq!(f.mounts[0].finish(), Err(DispatchError::Busy));
    drop(release);
    assert_eq!(joined.recv_timeout(Duration::from_secs(3)).unwrap(), id);
    worker.join().unwrap();
    let work = f.mounts[0]
        .wait_quiescent(Instant::now() + Duration::from_secs(3))
        .unwrap();
    assert_eq!((work.active, work.completed, work.retained), (0, 1, 0));
    f.mounts[0].finish().unwrap();
}
#[test]
fn forced_stop_wakes_an_unattempted_wait_without_a_dispatcher() {
    let f = Fixture::new("fence");
    let mount = f.mounts[0].clone();
    let fence = mount.fence();
    let event = Arc::new(Event::default());
    let _release = Release(event.clone());
    let (entered, receive) = mpsc::sync_channel(1);
    let (done, joined) = mpsc::sync_channel(1);
    let worker = std::thread::spawn(move || {
        mount
            .receive()
            .unwrap()
            .request(0)
            .unwrap()
            .serve(Box::pin(Wait {
                event,
                entered: Some(entered),
                fence: Some(fence),
            }))
            .unwrap();
        done.send(()).unwrap();
    });
    receive.recv_timeout(Duration::from_secs(3)).unwrap();
    f.mounts[0].stop_service().unwrap();
    joined.recv_timeout(Duration::from_secs(3)).unwrap();
    worker.join().unwrap();
    assert_eq!(f.mounts[0].work().unwrap().active, 0);
    f.mounts[0].finish().unwrap();
}
#[test]
fn panic_drops_its_future_unlocked_keeps_the_first_cause_and_leaves_the_peer_usable() {
    struct Panics(Arc<AtomicUsize>);
    impl Future for Panics {
        type Output = RequestDisposition;
        fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Self::Output> {
            std::panic::panic_any("original request panic")
        }
    }
    impl Drop for Panics {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
    let f = Fixture::new("panic");
    let drops = Arc::new(AtomicUsize::new(0));
    f.mounts[0]
        .receive()
        .unwrap()
        .request(0)
        .unwrap()
        .serve(Box::pin(Panics(drops.clone())))
        .unwrap();
    // The panicked future dropped exactly once, after the lock was released.
    assert_eq!(drops.load(Ordering::SeqCst), 1);
    f.mounts[0]
        .inspect_failure(|failure| match failure {
            FailureView::Panic(payload) => assert_eq!(
                payload.downcast_ref::<&str>(),
                Some(&"original request panic")
            ),
            _ => panic!("wrong original"),
        })
        .unwrap();
    assert_eq!(
        (
            f.mounts[0].work().unwrap().active,
            f.mounts[0].work().unwrap().retained
        ),
        (0, 1)
    );
    assert_eq!(
        f.mounts[0].stopped_by().as_deref(),
        Some("a request panicked")
    );
    assert_eq!(f.mounts[0].receive().err(), Some(DispatchError::Stopped));
    f.mounts[0].finish().unwrap();
    assert_eq!(drops.load(Ordering::SeqCst), 1);
    assert_eq!(f.mounts[0].stopped_by(), None);
    assert_eq!(f.mounts[0].work().unwrap().retained, 0);
    assert_eq!(f.mounts[0].receive().err(), Some(DispatchError::Stale));
    assert_eq!(f.mounts[1].stopped_by(), None);
    f.mounts[1]
        .receive()
        .unwrap()
        .request(0)
        .unwrap()
        .serve(Box::pin(async { RequestDisposition::Complete }))
        .unwrap();
    assert_eq!(f.mounts[1].work().unwrap().completed, 1);
}
#[test]
fn later_failures_are_counted_and_a_panicking_destructor_does_not_poison_the_lock() {
    struct PanicsTwice(Arc<AtomicUsize>);
    impl Future for PanicsTwice {
        type Output = RequestDisposition;
        fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Self::Output> {
            std::panic::panic_any("second request panic")
        }
    }
    impl Drop for PanicsTwice {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
            std::panic::panic_any("panicked future destructor panic");
        }
    }
    let f = Fixture::new("first-cause");
    let mount = &f.mounts[0];
    let first = mount.receive().unwrap().request(0).unwrap();
    let second = mount.receive().unwrap().request(0).unwrap();
    first
        .serve(Box::pin(async {
            RequestDisposition::Retained(Box::new(Outer(std::io::Error::other("the cause"))))
        }))
        .unwrap();
    let drops = Arc::new(AtomicUsize::new(0));
    let future = PanicsTwice(drops.clone());
    let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        second.serve(Box::pin(future))
    }));
    assert_eq!(
        unwound.unwrap_err().downcast_ref::<&str>(),
        Some(&"panicked future destructor panic")
    );
    assert_eq!(drops.load(Ordering::SeqCst), 1);
    // The lock is not poisoned, both failures count, and the first cause is
    // the one kept, whole.
    let work = mount.work().unwrap();
    assert_eq!(
        (work.active, work.completed, work.retained, work.terminal),
        (0, 0, 2, true)
    );
    assert!(mount
        .inspect_failure(|failure| match failure {
            FailureView::Request(error) => error.to_string() == "original request error",
            FailureView::Panic(_) => false,
        })
        .unwrap());
    assert_eq!(mount.stopped_by().as_deref(), Some("the cause"));
    assert_eq!(mount.receive().err(), Some(DispatchError::Stopped));
    mount.mark_stopped("an external stop").unwrap();
    assert_eq!(mount.work().unwrap().retained, 2);
    assert_eq!(mount.stopped_by().as_deref(), Some("the cause"));
    mount.finish().unwrap();
    assert_eq!(mount.work().unwrap().retained, 0);
    assert_eq!(mount.stopped_by(), None);
}
#[test]
fn last_request_completion_after_stop_receive_wakes_wait_quiescent_promptly() {
    wait_for_last_request(true);
}

#[test]
fn last_request_completion_wakes_wait_quiescent_while_receiving() {
    wait_for_last_request(false);
}

#[test]
fn ready_request_keeps_its_permit_until_the_future_is_dropped() {
    struct DropProbe {
        disposition: Option<RequestDisposition>,
        dropping: mpsc::SyncSender<()>,
        release: mpsc::Receiver<()>,
        panic_on_drop: bool,
    }
    impl Future for DropProbe {
        type Output = RequestDisposition;
        fn poll(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Self::Output> {
            Poll::Ready(self.disposition.take().unwrap())
        }
    }
    impl Drop for DropProbe {
        fn drop(&mut self) {
            self.dropping.send(()).unwrap();
            self.release.recv_timeout(Duration::from_secs(3)).unwrap();
            if self.panic_on_drop {
                panic!("ready future destructor panic");
            }
        }
    }
    fn original_error(failure: FailureView<'_>) -> bool {
        match failure {
            FailureView::Request(error) => error.to_string() == "original request error",
            FailureView::Panic(_) => false,
        }
    }

    let cases = [
        ("drop-complete", false, false),
        ("drop-retained", true, false),
        ("drop-retained-panic", true, true),
    ];
    for (label, retained, panic_on_drop) in cases {
        let fixture = Fixture::new(label);
        let mount = &fixture.mounts[0];
        let disposition = if retained {
            RequestDisposition::Retained(Box::new(Outer(std::io::Error::other("the\ncause"))))
        } else {
            RequestDisposition::Complete
        };
        let (dropping, entered) = mpsc::sync_channel(1);
        let (release, released) = mpsc::sync_channel(1);
        let worker_mount = mount.clone();
        let worker = std::thread::spawn(move || {
            worker_mount
                .receive()
                .unwrap()
                .request(0)
                .unwrap()
                .serve(Box::pin(DropProbe {
                    disposition: Some(disposition),
                    dropping,
                    release: released,
                    panic_on_drop,
                }))
                .unwrap();
        });
        entered.recv_timeout(Duration::from_secs(3)).unwrap();
        let during = mount.wait_quiescent(Instant::now()).unwrap();
        let finish = mount.finish();
        let admission = retained.then(|| mount.receive().err());
        let failure_during_drop = retained.then(|| mount.inspect_failure(original_error));
        release.send(()).unwrap();
        let result = worker.join();
        if panic_on_drop {
            assert_eq!(
                result.unwrap_err().downcast_ref::<&str>(),
                Some(&"ready future destructor panic"),
            );
        } else {
            result.unwrap();
        }
        assert_eq!(
            (during.active, during.completed, during.retained),
            (1, 0, usize::from(retained)),
        );
        assert_eq!(finish, Err(DispatchError::Busy));
        assert_eq!(during.terminal, retained);
        // The cause alone, on one line.
        let cause = retained.then(|| "the cause".to_owned());
        assert_eq!(mount.stopped_by(), cause);
        let after = mount.work().unwrap();
        assert_eq!(
            (after.active, after.completed, after.retained),
            (0, u64::from(!retained), usize::from(retained)),
        );
        if retained {
            assert_eq!(admission.unwrap(), Some(DispatchError::Stopped));
            assert!(failure_during_drop.unwrap().unwrap());
            assert!(mount.inspect_failure(original_error).unwrap());
            mount.finish().unwrap();
            assert_eq!(mount.work().unwrap().retained, 0);
            assert_eq!(mount.work().unwrap().completed, 0);
        }
    }
}

fn wait_for_last_request(stop_first: bool) {
    let f = Fixture::new(if stop_first {
        "quiescent-wake-stopped"
    } else {
        "quiescent-wake-receiving"
    });
    let mount = f.mounts[0].clone();
    let event = Arc::new(Event::default());
    let release = Release(event.clone());
    let (entered, receive) = mpsc::sync_channel(1);
    let worker = std::thread::spawn(move || {
        mount
            .receive()
            .unwrap()
            .request(0)
            .unwrap()
            .serve(Box::pin(Wait {
                event,
                entered: Some(entered),
                fence: None,
            }))
            .unwrap();
    });
    receive.recv_timeout(Duration::from_secs(3)).unwrap();
    assert_eq!(f.mounts[0].work().unwrap().active, 1);
    if stop_first {
        f.mounts[0].stop_receive().unwrap();
    }

    let releaser = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(30));
        drop(release);
    });
    let started = Instant::now();
    let work = f.mounts[0]
        .wait_quiescent(started + Duration::from_secs(10))
        .unwrap();
    let elapsed = started.elapsed();

    releaser.join().unwrap();
    worker.join().unwrap();
    assert_eq!((work.active, work.completed, work.retained), (0, 1, 0));
    assert!(
        elapsed < Duration::from_secs(2),
        "wait_quiescent must wake promptly once the last request finishes, elapsed={elapsed:?}"
    );
    assert_eq!(work.terminal, stop_first);
    if !stop_first {
        f.mounts[0].stop_receive().unwrap();
    }
    f.mounts[0].finish().unwrap();
}
