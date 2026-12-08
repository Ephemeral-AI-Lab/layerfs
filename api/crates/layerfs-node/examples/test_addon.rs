//! Test addon for the Node panic isolation test. It builds the same native
//! bridge as the package and links it to private SDK families.
#[path = "../src/call.rs"]
mod call;
#[path = "../src/control.rs"]
mod control;

use layerfs_api::dispatch::table::{a, call as entry, PROGRESS};
use layerfs_api::{dispatch, Call, Calls, Client, Family, Kind};
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::{mpsc, Arc};
use std::thread::{self, ThreadId};
use std::time::{Duration, Instant};

const CALLS: &[Call] = &[
    entry(
        "probe",
        "wait",
        &[a("release", Kind::Text)],
        &[PROGRESS],
        "wait for a test-owned release file",
        |ctx, args| {
            let path = Path::new(args.get_text("release").unwrap());
            ctx.parts().1.phase("waiting", None, None, Vec::new());
            let deadline = Instant::now() + Duration::from_secs(8);
            while !path.is_file() {
                assert!(Instant::now() < deadline, "fixture was never released");
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(layerfs_api::json::parse("true").unwrap())
        },
    )
    .unopened()
    .quiet(),
    entry(
        "probe",
        "panic",
        &[],
        &[PROGRESS],
        "emit an event and panic",
        |ctx, _| {
            ctx.parts().1.phase("before_panic", None, None, Vec::new());
            panic!("test addon panic");
        },
    )
    .unopened()
    .quiet(),
    entry(
        "probe",
        "burst",
        &[],
        &[PROGRESS],
        "emit a sequence of progress events",
        |ctx, _| {
            for index in 0..129 {
                ctx.parts().1.phase("burst", Some(index), None, Vec::new());
            }
            Ok(layerfs_api::json::parse("true").unwrap())
        },
    )
    .unopened()
    .quiet(),
    entry(
        "probe",
        "outer_panic",
        &[],
        &[PROGRESS],
        "emit an event and panic before the library's own guard",
        // never reached: call_json_cancellable answers this call itself
        |_, _| Ok(layerfs_api::json::parse("true").unwrap()),
    )
    .unopened()
    .quiet(),
    entry(
        "probe",
        "control_panic",
        &[],
        &[],
        "panicking jobs leave the reserved cancellation worker serving",
        |_, _| {
            reserved_worker_survives();
            Ok(layerfs_api::json::parse("true").unwrap())
        },
    )
    .unopened()
    .quiet(),
];

fn probe_calls() -> Calls {
    CALLS
}

static WORKSPACE: [Call; 1] = [entry(
    "workspace",
    "cancel",
    &[a("id", Kind::Text)],
    &[],
    "cancel probe",
    |_, _| Ok(layerfs_api::json::parse("true").unwrap()),
)
.unopened()
.quiet()];

const FAMILIES: &[Family] = &[
    Family {
        name: "probe",
        list: probe_calls,
    },
    Family {
        name: "workspace",
        list: workspace_calls,
    },
];

fn workspace_calls() -> Calls {
    &WORKSPACE
}

fn table_json() -> String {
    dispatch::table_json(FAMILIES)
}

/// The event `probe.outer_panic` emits before it panics.
const BEFORE_OUTER_PANIC: &str =
    r#"{"progress":{"phase":"before_outer_panic","done":null,"total":null}}"#;
/// The id whose cancellation panics before the library's own guard.
const PANIC_OUTER: &str = "panic_outer";

/// The package's bridge, with two calls answered before the library sees
/// them: `probe.outer_panic` emits its event, then panics, and so does the
/// cancellation of `PANIC_OUTER`. The library's own guard is never reached,
/// so the one in `Calls::start` is what answers them.
fn call_json_cancellable(
    root: Option<&Path>,
    scope: Option<&str>,
    name: &str,
    args: &str,
    events: &mut dyn FnMut(String),
    client: Client,
    _: Option<Arc<AtomicBool>>,
) -> String {
    if name == "probe.outer_panic" {
        events(BEFORE_OUTER_PANIC.to_owned());
        panic!("test addon panic before the library's guard");
    }
    if name == "workspace.cancel" && args.contains(PANIC_OUTER) {
        panic!("test addon panic before the library's guard");
    }
    dispatch::call_json(FAMILIES, root, scope, name, args, events, client)
}

/// No wait outlives this, so a worker that died fails the probe instead of
/// hanging it.
const WAIT: Duration = Duration::from_secs(8);
/// Jobs submitted while the reserved worker holds one; the even ones panic.
const BURST: usize = 8;

/// Reports, when the job holding it returns or panics, the thread that ran it.
struct Finished(mpsc::Sender<ThreadId>);

impl Drop for Finished {
    fn drop(&mut self) {
        let _ = self.0.send(thread::current().id());
    }
}

/// Submits `job` until the reserved worker `reserved` has run it. A helper
/// that takes it first only means the worker was still ending the job
/// before, so the job is submitted again.
fn until_reserved(
    control: &Arc<control::Control>,
    reserved: ThreadId,
    deadline: Instant,
    job: impl Fn() + Send + Clone + 'static,
) {
    loop {
        let (done, finished) = mpsc::channel();
        let job = job.clone();
        control.submit({
            let done = done.clone();
            move || {
                let _finished = Finished(done);
                job();
            }
        });
        if finished.recv_timeout(WAIT) == Ok(reserved) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "the reserved worker did not survive"
        );
    }
}

/// Blocks the reserved worker until `released` is dropped. A helper that
/// takes the job first hands it back, until `deadline`: only the reserved
/// worker can hold it.
fn hold(
    control: &Arc<control::Control>,
    reserved: ThreadId,
    entered: &mpsc::Sender<ThreadId>,
    released: mpsc::Receiver<()>,
    deadline: Instant,
) {
    let here = thread::current().id();
    if here != reserved {
        let again = Arc::clone(control);
        let control = Arc::clone(control);
        let entered = entered.clone();
        if Instant::now() < deadline {
            control.submit(move || hold(&again, reserved, &entered, released, deadline));
        }
        return;
    }
    let _ = entered.send(here);
    let _ = released.recv_timeout(WAIT);
}

/// A raw panicking job ends the reserved worker's turn alone: the worker
/// takes the next job on the same thread, after a burst that the helpers
/// ran while it held one job.
fn reserved_worker_survives() {
    let control = Arc::new(control::Control::default());
    control.reserve().unwrap();
    let deadline = Instant::now() + WAIT;

    // a fresh queue belongs to the reserved worker alone: its first job names it
    let (done, finished) = mpsc::channel();
    let (named, name) = mpsc::channel();
    control.submit(move || {
        let _finished = Finished(done);
        let here = thread::current();
        let _ = named.send(here.name().map(str::to_owned));
    });
    assert_eq!(
        name.recv_timeout(WAIT).unwrap().as_deref(),
        Some("layerfs-cancel")
    );
    let reserved = finished.recv_timeout(WAIT).unwrap();

    until_reserved(&control, reserved, deadline, || {
        panic!("raw reserved job panic")
    });
    until_reserved(&control, reserved, deadline, || {});

    // the worker holds one job, so each later submit starts a helper
    let (release, released) = mpsc::channel::<()>();
    let (entered, held) = mpsc::channel();
    hold(&control, reserved, &entered, released, deadline);
    assert_eq!(held.recv_timeout(WAIT), Ok(reserved));

    let (ran, reports) = mpsc::channel();
    for index in 0..BURST {
        let ran = ran.clone();
        control.submit(move || {
            let _ = ran.send((index, thread::current().id()));
            if index % 2 == 0 {
                panic!("burst job {index} panicked");
            }
        });
    }
    drop(ran);
    let mut on_helpers = [0, 0];
    for _ in 0..BURST {
        let (index, here) = reports.recv_timeout(WAIT).expect("a burst job never ran");
        on_helpers[usize::from(index % 2 == 1)] += usize::from(here != reserved);
    }
    drop(release);
    assert!(
        on_helpers.iter().all(|count| *count > 0),
        "no helper ran a job: {on_helpers:?}"
    );

    until_reserved(&control, reserved, deadline, || {});
    control.close();
}
