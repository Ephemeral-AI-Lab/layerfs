//! Live progress of `backup.create` and `backup.restore`: the call's own
//! phases and the bucket library's byte counts, sent as the one public
//! event `{ phase, done, total }` (call surface 2.0). `done` and `total`
//! are bytes while a phase moves bytes (`total` null when unknown) and null
//! in a phase that moves none; how many pieces a file goes up or down as is
//! not reported. An update is sent only when it differs from the last
//! one: byte counts at most once per [`INTERVAL`] while a transfer runs,
//! and each phase's exact last count before the next phase. A phase that
//! reaches its total says only that its bytes moved; the call has
//! succeeded when it returns its result, never before.
use crate::backup::bucket::progress::{observe_stoppable, Progress, INTERVAL};
use layerfs_home::reply::events::{Events, HEARTBEAT_INTERVAL};
use layerfs_home::reply::outcome::refused;
use layerfs_protocol::sdk::SdkRefusal;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// One progress update.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct Update {
    phase: &'static str,
    done: Option<u64>,
    total: Option<u64>,
}

impl Update {
    fn send(self, events: &mut Events<'_>) {
        let count = |n: Option<u64>| n.map(|n| n.min(i64::MAX as u64) as i64);
        events.phase(self.phase, count(self.done), count(self.total), vec![]);
    }
}

/// What a transfer reported since it was last read: the updates that
/// ended a phase, in order, and the current one.
#[derive(Default)]
struct Reports {
    kept: Vec<Update>,
    current: Option<Update>,
}

/// Receives the bucket library's reports on the transfer's thread.
struct Recorder {
    reports: Mutex<Reports>,
    wake: mpsc::Sender<Option<mpsc::SyncSender<()>>>,
}

impl Recorder {
    fn new(wake: mpsc::Sender<Option<mpsc::SyncSender<()>>>) -> Self {
        Self {
            reports: Mutex::default(),
            wake,
        }
    }

    fn reports(&self) -> MutexGuard<'_, Reports> {
        self.reports
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    /// The updates since the last take, ending with the current one.
    fn take(&self) -> Vec<Update> {
        let mut reports = self.reports();
        let mut out = std::mem::take(&mut reports.kept);
        out.extend(reports.current);
        out
    }
}

impl Progress for Recorder {
    fn begin(&self, phase: &'static str, total: Option<u64>) {
        {
            let mut reports = self.reports();
            if let Some(ended) = reports.current.take() {
                reports.kept.push(ended);
            }
            reports.current = Some(Update {
                phase,
                done: total.map(|_| 0),
                total,
            });
        }
        // Deliver phase boundaries before the worker leaves the phase so
        // an `on_progress` stop hook takes effect at that boundary.
        let (ack_tx, ack_rx) = mpsc::sync_channel(0);
        if self.wake.send(Some(ack_tx)).is_ok() {
            let _ = ack_rx.recv();
        }
    }

    fn add(&self, bytes: u64) {
        if let Some(current) = &mut self.reports().current {
            current.done = Some(current.done.unwrap_or(0).saturating_add(bytes));
        }
    }

    /// Pieces are not reported (call surface 2.0).
    fn pieces(&self, _done: u64, _of: u64) {}
}

/// A panic caught from a backup transfer worker thread.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TransferPanic(pub String);

fn panic_message(panic: &(dyn std::any::Any + Send)) -> String {
    panic
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("backup transfer panicked")
        .to_owned()
}

/// The progress one call sends: each update once, in order.
#[derive(Default)]
pub struct Shown {
    last: Option<Update>,
    phase_started: Option<Instant>,
    last_alive: Option<Instant>,
}

impl Shown {
    pub fn new() -> Self {
        Self::default()
    }

    fn send(&mut self, events: &mut Events<'_>, update: Update) {
        if self.last != Some(update) {
            if self.last.map(|u| u.phase) != Some(update.phase) {
                self.phase_started = Some(Instant::now());
            }
            update.send(events);
            self.last = Some(update);
            self.last_alive = Some(Instant::now());
        }
    }

    /// Enters `phase` of the call's own, which moves no bytes.
    pub fn phase(&mut self, events: &mut Events<'_>, phase: &'static str) {
        self.send(
            events,
            Update {
                phase,
                ..Update::default()
            },
        );
    }

    /// `done` of `total` bytes of the call's own `phase` have moved.
    pub fn bytes(
        &mut self,
        events: &mut Events<'_>,
        phase: &'static str,
        done: u64,
        total: Option<u64>,
    ) {
        self.send(
            events,
            Update {
                phase,
                done: Some(done),
                total,
            },
        );
    }

    /// The phase most recently active in this transfer.
    pub fn current_phase(&self) -> Option<&'static str> {
        self.last.map(|u| u.phase)
    }

    fn flush_updates(
        &mut self,
        events: &mut Events<'_>,
        updates: Vec<Update>,
        on_phase: &mut dyn FnMut(&'static str) -> Result<(), SdkRefusal>,
    ) -> Result<(), SdkRefusal> {
        for update in updates {
            if self.last.map(|u| u.phase) != Some(update.phase) {
                on_phase(update.phase)?;
            }
            self.send(events, update);
        }
        Ok(())
    }

    /// Runs `work`, one transfer through the bucket library, on a thread
    /// of its own that reports to this call; this thread sends the
    /// reports every [`INTERVAL`] and once more when `work` ends, however
    /// it ends. The thread is admitted before the transfer: one the OS
    /// refuses is `Unavailable` (the outer error), and none of `work` runs.
    /// A panic in `work` is caught and returned as [`TransferPanic`] (the
    /// inner error) so the caller ends its `op` cleanly. Nothing is retried.
    pub fn transfer<T: Send>(
        &mut self,
        events: &mut Events<'_>,
        work: impl FnOnce() -> T + Send,
    ) -> Result<Result<T, TransferPanic>, SdkRefusal> {
        self.transfer_with(events, work, |_| Ok(()))
    }

    /// Runs `work` like [`Self::transfer`], invoking `on_phase` when a new
    /// phase enters before emitting it and waking `work`.
    pub fn transfer_with<T: Send>(
        &mut self,
        events: &mut Events<'_>,
        work: impl FnOnce() -> T + Send,
        mut on_phase: impl FnMut(&'static str) -> Result<(), SdkRefusal>,
    ) -> Result<Result<T, TransferPanic>, SdkRefusal> {
        struct Done(mpsc::Sender<Option<mpsc::SyncSender<()>>>);
        impl Drop for Done {
            fn drop(&mut self) {
                let _ = self.0.send(None);
            }
        }

        let stop = events.stop().clone();
        std::thread::scope(|scope| {
            // Drop `wake_rx` before `scope` joins `worker` if `on_progress` unwinds.
            let (wake_tx, wake_rx) = mpsc::channel();
            let recorder = Arc::new(Recorder::new(wake_tx.clone()));
            let reporting: Arc<dyn Progress> = recorder.clone();
            // dropped when `work` returns or unwinds
            let worker = std::thread::Builder::new()
                .name("layerfs-backup-xfer".into())
                .spawn_scoped(scope, move || {
                    let _done = Done(wake_tx);
                    observe_stoppable(reporting, stop, || {
                        #[cfg(feature = "store-fault")]
                        crate::admin::fault::hit(crate::admin::fault::FaultPoint::BackupTransfer);
                        work()
                    })
                })
                .map_err(|error| {
                    refused(
                        "Unavailable",
                        format!("the transfer did not start: its thread did not start ({error})"),
                    )
                })?;
            loop {
                match wake_rx.recv_timeout(INTERVAL) {
                    Ok(Some(ack)) => {
                        self.flush_updates(events, recorder.take(), &mut on_phase)?;
                        let _ = ack.send(());
                    }
                    Ok(None) | Err(RecvTimeoutError::Disconnected) => break,
                    Err(RecvTimeoutError::Timeout) => {
                        self.flush_updates(events, recorder.take(), &mut on_phase)?;
                    }
                }
                if let Some(Update {
                    phase,
                    done: None,
                    total: None,
                }) = self.last
                {
                    let since_alive = self.last_alive.map_or(Duration::ZERO, |t| t.elapsed());
                    if since_alive >= HEARTBEAT_INTERVAL {
                        let alive_ms = self.phase_started.map_or(1, |t| {
                            i64::try_from(t.elapsed().as_millis().max(1)).unwrap_or(i64::MAX)
                        });
                        events.alive(phase, alive_ms);
                        self.last_alive = Some(Instant::now());
                    }
                }
            }
            self.flush_updates(events, recorder.take(), &mut on_phase)?;
            Ok(worker
                .join()
                .map_err(|panic| TransferPanic(panic_message(&*panic))))
        })
    }
}
