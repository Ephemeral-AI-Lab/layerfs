//! Keeps the owner's one reclaim thread waiting for the lock of another
//! Workspace until released: a job holds that lock and the Workspace is
//! handed to the thread, so no step of any Workspace of the owner runs on it
//! meanwhile. Foreground jobs still run their own steps.
//!
//! Before blocking, any turns already in the thread's FIFO are drained on an
//! independent Workspace: the thread serves queued Workspaces in turn, and
//! the drain Workspace has more steps than the stale turns can need. Nested
//! pins briefly yield their lock so the same drain can pass the turn they
//! currently hold, then take it back before this pin returns.
use layerfs_store_service::{OwnerClient, ServiceClass};
use layerfs_vfs::Route;
use std::cell::RefCell;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, Weak};
use std::time::{Duration, Instant};

/// Maintenance steps the independent drain Workspace has queued. A stale
/// queued turn either does no step (deferred work) or has a bounded backlog
/// far below this; the drain alternates with it one step at a time.
const DRAIN_STEPS: u64 = 64;
static INCARNATIONS: AtomicU64 = AtomicU64::new(1);
thread_local! {
    /// Pins nested on this test thread (each test owns its own roster).
    static ACTIVE: RefCell<Vec<Weak<PinCore>>> = const { RefCell::new(Vec::new()) };
}

enum Command {
    Yield,
    Resume,
    Exit,
}

enum Event {
    Held,
    Yielded,
}

enum Step {
    Yield,
    Exit,
}

struct PinCore {
    /// Serializes commands to one controller thread.
    control: Mutex<()>,
    commands: mpsc::Sender<Command>,
    events: Mutex<mpsc::Receiver<Event>>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl PinCore {
    fn start(client: OwnerClient, route: Route) -> Arc<Self> {
        let (commands, receiver) = mpsc::channel();
        let (events, seen) = mpsc::channel();
        let worker_receiver = Arc::new(Mutex::new(receiver));
        let worker_events = events.clone();
        let thread = std::thread::spawn(move || loop {
            let receiver = worker_receiver.clone();
            let events = worker_events.clone();
            let step = client.call(route, ServiceClass::General, None, move |_| {
                events.send(Event::Held).ok();
                let command = receiver
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .recv_timeout(Duration::from_secs(90));
                Ok(match command {
                    Ok(Command::Yield) => Step::Yield,
                    _ => Step::Exit,
                })
            });
            match step {
                Ok(Step::Yield) => {
                    worker_events.send(Event::Yielded).ok();
                    let resumed = worker_receiver
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .recv_timeout(Duration::from_secs(90));
                    if !matches!(resumed, Ok(Command::Resume)) {
                        break;
                    }
                }
                _ => break,
            }
        });
        let core = Arc::new(Self {
            control: Mutex::new(()),
            commands,
            events: Mutex::new(seen),
            thread: Mutex::new(Some(thread)),
        });
        core.expect(Event::Held);
        core
    }

    fn expect(&self, expected: Event) {
        let event = self
            .events
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .recv_timeout(Duration::from_secs(30))
            .expect("the pin controller answers");
        let matched = matches!(
            (&event, &expected),
            (Event::Held, Event::Held) | (Event::Yielded, Event::Yielded)
        );
        assert!(matched, "unexpected pin controller event");
    }

    fn yield_lock(&self) {
        let _control = self
            .control
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.commands.send(Command::Yield).expect("pin controller");
        self.expect(Event::Yielded);
    }

    fn resume_lock(&self) {
        let _control = self
            .control
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.commands.send(Command::Resume).expect("pin controller");
        self.expect(Event::Held);
    }

    fn shutdown(&self) {
        let _control = self
            .control
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _ = self.commands.send(Command::Exit);
        let thread = self
            .thread
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(thread) = thread {
            let _ = thread.join();
        }
    }
}

fn active_pins() -> Vec<Arc<PinCore>> {
    ACTIVE.with(|active| {
        let mut active = active.borrow_mut();
        let pins: Vec<_> = active.iter().filter_map(Weak::upgrade).collect();
        active.retain(|core| core.strong_count() != 0);
        pins
    })
}

/// Drains the reclaim thread's FIFO of turns already queued: the helper is
/// queued behind them with `DRAIN_STEPS` maintenance steps, and the wait ends
/// once its targets are gone. The helper is then closed and retired, so it
/// leaves no live Workspace; its maintenance totals are returned for the one
/// owner-wide count that must include them.
fn drain_turns(client: &OwnerClient) -> (u64, u64) {
    let mut incarnation = [0x5a; 32];
    let next = INCARNATIONS.fetch_add(1, Ordering::Relaxed);
    incarnation[24..].copy_from_slice(&next.to_be_bytes());
    let helper = client
        .open(None, incarnation, [9; 32])
        .expect("open the drain Workspace");
    let workspace = client
        .workspace_client(helper)
        .expect("the drain Workspace client");
    let initial = workspace
        .diagnostics()
        .expect("drain Workspace initial totals")
        .maintenance_jobs;
    client
        .call(helper, ServiceClass::General, None, move |db| {
            // Each empty installed generation queues exactly one retirement.
            for _ in 0..DRAIN_STEPS {
                db.install(db.capture()?, [9; 32])?;
            }
            Ok(())
        })
        .expect("queue the drain turns");
    // One cleanup step per task, plus the turn that observes the ready set
    // empty and clears it; wait for both so no helper step can land after the
    // totals are recorded.
    let settled = initial + DRAIN_STEPS + 1;
    let limit = Instant::now() + Duration::from_secs(30);
    loop {
        let resources = workspace.resources().expect("drain Workspace resources");
        let jobs = workspace
            .diagnostics()
            .expect("drain Workspace running totals")
            .maintenance_jobs;
        if resources.counts.maintenance_targets == 0 && jobs >= settled {
            break;
        }
        assert!(Instant::now() < limit, "the drain turns finish");
        std::thread::yield_now();
    }
    let worked = workspace.diagnostics().expect("drain Workspace totals");
    let totals = (worked.maintenance_jobs, worked.maintenance_rows);
    client.close(helper).expect("close the drain Workspace");
    client
        .retire_namespace(helper.namespace())
        .expect("retire the drain Workspace");
    totals
}

pub struct ReclaimPin {
    core: Arc<PinCore>,
    #[allow(dead_code)]
    maintenance: (u64, u64),
}

impl ReclaimPin {
    /// Pins the thread on the Workspace at `route`, after confirming that the
    /// turns already queued before this pin have gone through.
    pub fn hold(client: &OwnerClient, route: Route) -> Self {
        let active = active_pins();
        for core in &active {
            core.yield_lock();
        }
        let maintenance = drain_turns(client);
        for core in &active {
            core.resume_lock();
        }
        let core = PinCore::start(client.clone(), route);
        client.reclaim(route).unwrap();
        ACTIVE.with(|active| active.borrow_mut().push(Arc::downgrade(&core)));
        Self { core, maintenance }
    }

    /// The maintenance jobs and rows the independent drain Workspace
    /// performed before this pin blocked the thread.
    #[allow(dead_code)]
    pub fn maintenance(&self) -> (u64, u64) {
        self.maintenance
    }

    pub fn release(self) {
        self.core.shutdown();
    }
}

impl Drop for ReclaimPin {
    fn drop(&mut self) {
        self.core.shutdown();
    }
}
