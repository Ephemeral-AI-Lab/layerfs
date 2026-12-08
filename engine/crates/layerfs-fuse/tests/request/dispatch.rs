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
            mounts.push(MountRequests::new(db.create_kernel_mount(1).unwrap()));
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
            .serve_with(
                Box::pin(Wait {
                    event,
                    entered: Some(entered),
                    fence: None,
                }),
                || {},
                || {},
            )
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
            .serve_with(
                Box::pin(Wait {
                    event,
                    entered: Some(entered),
                    fence: Some(fence),
                }),
                || {},
                || {},
            )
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
fn panic_keeps_its_original_future_and_leaves_the_peer_usable() {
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
        .serve_with(Box::pin(Panics(drops.clone())), || {}, || {})
        .unwrap();
    assert_eq!(drops.load(Ordering::SeqCst), 0);
    f.mounts[0]
        .inspect_failure(0, |failure| match failure {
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
    assert_eq!(f.mounts[0].finish(), Err(DispatchError::Busy));
    f.mounts[1]
        .receive()
        .unwrap()
        .request(0)
        .unwrap()
        .serve_with(
            Box::pin(async { RequestDisposition::Complete }),
            || {},
            || {},
        )
        .unwrap();
    assert_eq!(f.mounts[1].work().unwrap().completed, 1);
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
            RequestDisposition::Retained(Box::new(std::io::Error::other("original request error")))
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
                .serve_with(
                    Box::pin(DropProbe {
                        disposition: Some(disposition),
                        dropping,
                        release: released,
                        panic_on_drop,
                    }),
                    || {},
                    || {},
                )
                .unwrap();
        });
        entered.recv_timeout(Duration::from_secs(3)).unwrap();
        let during = mount.wait_quiescent(Instant::now()).unwrap();
        let admission = retained.then(|| mount.receive().err());
        let failure_during_drop = retained.then(|| mount.inspect_failure(0, original_error));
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
        assert_eq!(during.terminal, retained);
        let after = mount.work().unwrap();
        assert_eq!(
            (after.active, after.completed, after.retained),
            (0, u64::from(!retained), usize::from(retained)),
        );
        if retained {
            assert_eq!(admission.unwrap(), Some(DispatchError::Stopped));
            assert!(failure_during_drop.unwrap().unwrap());
            assert!(mount.inspect_failure(0, original_error).unwrap());
        }
    }
}

#[test]
fn panic_in_serve_with_runs_retained_and_panic_hooks_once_without_dropping_future() {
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
    #[derive(Debug, PartialEq)]
    struct Drain {
        hook: &'static str,
        active: usize,
        retained: usize,
    }
    #[derive(Clone)]
    struct Hooks {
        mount: MountRequests,
        drains: Arc<Mutex<Vec<Drain>>>,
    }
    impl Hooks {
        /// What a drain finds when a hook runs: never an idle mount.
        fn drained(&self, hook: &'static str) {
            let work = self.mount.wait_quiescent(Instant::now()).unwrap();
            self.drains.lock().unwrap().push(Drain {
                hook,
                active: work.active,
                retained: work.retained,
            });
        }
    }

    let f = Fixture::new("serve-with-panic");
    let drops = Arc::new(AtomicUsize::new(0));
    let hooks = Arc::new(Hooks {
        mount: f.mounts[0].clone(),
        drains: Arc::new(Mutex::new(Vec::new())),
    });
    let on_retained = {
        let hooks = Arc::clone(&hooks);
        move || hooks.drained("retained")
    };
    let on_panic = {
        let hooks = Arc::clone(&hooks);
        move || hooks.drained("panic")
    };
    f.mounts[0]
        .receive()
        .unwrap()
        .request(0)
        .unwrap()
        .serve_with(Box::pin(Panics(drops.clone())), on_panic, on_retained)
        .unwrap();
    assert_eq!(
        *hooks.drains.lock().unwrap(),
        [
            Drain {
                hook: "retained",
                active: 1,
                retained: 1,
            },
            Drain {
                hook: "panic",
                active: 1,
                retained: 1,
            },
        ]
    );
    assert_eq!(drops.load(Ordering::SeqCst), 0);
    let work = f.mounts[0].work().unwrap();
    assert_eq!((work.active, work.completed, work.retained), (0, 0, 1));
    assert!(work.terminal);
    f.mounts[0]
        .inspect_failure(0, |failure| match failure {
            FailureView::Panic(payload) => assert_eq!(
                payload.downcast_ref::<&str>(),
                Some(&"original request panic")
            ),
            _ => panic!("wrong original"),
        })
        .unwrap();
}

#[test]
fn panicking_hook_keeps_the_reply_hook_and_the_release_running() {
    struct Panics;
    impl Future for Panics {
        type Output = RequestDisposition;
        fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Self::Output> {
            panic!("original request panic")
        }
    }
    let f = Fixture::new("serve-with-hook-panic");
    let replies = Arc::new(AtomicUsize::new(0));
    let on_panic = {
        let replies = Arc::clone(&replies);
        move || {
            replies.fetch_add(1, Ordering::SeqCst);
        }
    };
    f.mounts[0]
        .receive()
        .unwrap()
        .request(0)
        .unwrap()
        .serve_with(Box::pin(Panics), on_panic, || {
            panic!("request_retained hook panic")
        })
        .unwrap();
    // The mount is told first; that its telling panicked keeps the reply,
    // the hook after it, from being skipped.
    assert_eq!(replies.load(Ordering::SeqCst), 1);
    let work = f.mounts[0].work().unwrap();
    assert_eq!((work.active, work.retained), (0, 1));

    // A retained request: a hook that panics keeps its receive unit from
    // staying held.
    f.mounts[1]
        .receive()
        .unwrap()
        .request(0)
        .unwrap()
        .serve_with(
            Box::pin(async {
                RequestDisposition::Retained(Box::new(std::io::Error::other(
                    "original request error",
                )))
            }),
            || {},
            || panic!("request_retained hook panic"),
        )
        .unwrap();
    let work = f.mounts[1].work().unwrap();
    assert_eq!((work.active, work.retained), (0, 1));
}

#[test]
fn retained_in_serve_with_runs_retained_hook_before_dropping_future() {
    struct Retained {
        mount: MountRequests,
        events: Arc<Mutex<Vec<(&'static str, usize)>>>,
        panic_on_drop: bool,
    }
    impl Future for Retained {
        type Output = RequestDisposition;
        fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Self::Output> {
            Poll::Ready(RequestDisposition::Retained(Box::new(
                std::io::Error::other("original request error"),
            )))
        }
    }
    impl Drop for Retained {
        fn drop(&mut self) {
            let active = self.mount.work().unwrap().active;
            self.events.lock().unwrap().push(("dropped", active));
            if self.panic_on_drop {
                panic!("ready future destructor panic");
            }
        }
    }

    for panic_on_drop in [false, true] {
        let f = Fixture::new(if panic_on_drop {
            "serve-with-retained-panic"
        } else {
            "serve-with-retained"
        });
        let events = Arc::new(Mutex::new(Vec::new()));
        let (mount, observed) = (f.mounts[0].clone(), Arc::clone(&events));
        let on_retained = move || {
            let active = mount.work().unwrap().active;
            observed.lock().unwrap().push(("retained", active));
        };
        let panics = Arc::new(AtomicUsize::new(0));
        let on_panic = {
            let panics = Arc::clone(&panics);
            move || {
                panics.fetch_add(1, Ordering::SeqCst);
            }
        };
        let serve = || {
            f.mounts[0]
                .receive()
                .unwrap()
                .request(0)
                .unwrap()
                .serve_with(
                    Box::pin(Retained {
                        mount: f.mounts[0].clone(),
                        events: Arc::clone(&events),
                        panic_on_drop,
                    }),
                    on_panic,
                    on_retained,
                )
                .unwrap()
        };
        let served = std::panic::catch_unwind(std::panic::AssertUnwindSafe(serve));
        assert_eq!(served.is_err(), panic_on_drop);
        assert_eq!(*events.lock().unwrap(), [("retained", 1), ("dropped", 1)]);
        assert_eq!(panics.load(Ordering::SeqCst), 0);
        let work = f.mounts[0].work().unwrap();
        assert_eq!((work.active, work.completed, work.retained), (0, 0, 1));
        assert!(work.terminal);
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
            .serve_with(
                Box::pin(Wait {
                    event,
                    entered: Some(entered),
                    fence: None,
                }),
                || {},
                || {},
            )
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
