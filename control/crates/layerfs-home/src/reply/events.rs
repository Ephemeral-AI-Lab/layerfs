//! A running call's one event stream (O22): progress, a worker's events and
//! a command's output. The entities emit through it; the call surface
//! (`layerfs-api`) gives each call one (layerfs-project#107).
use crate::reply::outcome::refused;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// A per-call cooperative stop request carried alongside a call's events.
#[derive(Clone, Debug, Default)]
pub struct Stop(Arc<AtomicBool>);

impl Stop {
    /// Creates a new unrequested stop flag.
    pub fn new() -> Self {
        Self::default()
    }

    /// Wraps a caller-owned atomic flag as a stop request.
    pub fn from_flag(flag: Arc<AtomicBool>) -> Self {
        Self(flag)
    }

    /// Sets the stop request for the call holding this handle.
    pub fn request(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    /// Returns whether a stop has been requested for this call.
    pub fn requested(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }

    /// Borrows the underlying atomic flag.
    pub fn flag(&self) -> &AtomicBool {
        &self.0
    }

    /// Clones the shared underlying atomic flag.
    pub fn share(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.0)
    }
}

/// How often a phase without byte counts sends `{ phase, done: null, total: null, alive_ms }`.
pub const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(3);

/// An update sent from a worker thread to [`Events::run_phased`].
#[derive(Clone, Debug)]
pub enum PhaseUpdate {
    /// Entered `phase` without byte counts.
    Phase(String),
    /// Byte progress within `phase`.
    Bytes {
        /// Phase name.
        phase: String,
        /// Bytes completed so far.
        done: u64,
        /// Total expected bytes, if known.
        total: Option<u64>,
    },
    /// A raw event (for example relayed from a worker), forwarded as-is while
    /// updating heartbeat tracking if it carries `progress`.
    Event(SdkValue),
}

/// A handle for sending [`PhaseUpdate`]s from the worker thread of [`Events::run_phased`].
#[derive(Clone, Debug)]
pub struct PhaseSender(mpsc::Sender<(PhaseUpdate, Option<mpsc::SyncSender<()>>)>);

impl PhaseSender {
    /// Sends one update to the enclosing [`Events::run_phased`] loop.
    ///
    /// [`PhaseUpdate::Phase`] waits until the event loop has run
    /// `on_phase_entered` and delivered the progress event to its sink,
    /// preserving synchronous phase-entry semantics such as cancellation checks.
    pub fn send(&self, update: PhaseUpdate) -> Result<(), mpsc::SendError<PhaseUpdate>> {
        let (ack_tx, ack_rx) = match &update {
            PhaseUpdate::Phase(_) => {
                let (tx, rx) = mpsc::sync_channel::<()>(1);
                (Some(tx), Some(rx))
            }
            _ => (None, None),
        };
        if let Err(err) = self.0.send((update, ack_tx)) {
            return Err(mpsc::SendError(err.0 .0));
        }
        if let Some(rx) = ack_rx {
            let _ = rx.recv();
        }
        Ok(())
    }
}

/// A call's one event stream.
pub struct Events<'a> {
    sink: &'a mut dyn FnMut(SdkValue),
    stop: Stop,
}

impl<'a> Events<'a> {
    /// The stream that sends each event to `sink`.
    pub fn new(sink: &'a mut dyn FnMut(SdkValue)) -> Self {
        Events {
            sink,
            stop: Stop::new(),
        }
    }

    /// The stream that sends each event to `sink` and checks `stop`.
    pub fn with_stop(sink: &'a mut dyn FnMut(SdkValue), stop: Stop) -> Self {
        Events { sink, stop }
    }
}

impl Events<'_> {
    /// Returns this call's stop request handle.
    pub fn stop(&self) -> &Stop {
        &self.stop
    }

    /// Returns whether the caller requested this call to stop.
    pub fn stopped(&self) -> bool {
        self.stop.requested()
    }

    /// Borrows the underlying stop flag for operations taking `&AtomicBool`.
    pub fn stop_flag(&self) -> &AtomicBool {
        self.stop.flag()
    }

    /// Sends one progress update, `{ progress: value }`.
    pub fn progress(&mut self, value: SdkValue) {
        (self.sink)(SdkValue::map([("progress", value)]));
    }

    /// Sends one progress event of the public shape, `{ phase, done, total }`
    /// (call surface 2.0), by the same route as [`Self::progress`]: `done`
    /// and `total` are null while they are not known, and `extra` keys go
    /// beside the three (a doctor's `node`).
    pub fn phase(
        &mut self,
        phase: &str,
        done: Option<i64>,
        total: Option<i64>,
        extra: Vec<(&str, SdkValue)>,
    ) {
        let count = |n: Option<i64>| n.map_or(SdkValue::Null, SdkValue::Int);
        let mut fields = vec![
            ("phase".to_owned(), SdkValue::text(phase)),
            ("done".to_owned(), count(done)),
            ("total".to_owned(), count(total)),
        ];
        fields.extend(
            extra
                .into_iter()
                .map(|(name, value)| (name.to_owned(), value)),
        );
        self.progress(SdkValue::Map(fields));
    }

    /// Sends one keepalive event `{ phase, done: null, total: null, alive_ms }`.
    pub fn alive(&mut self, phase: &str, alive_ms: i64) {
        self.phase(
            phase,
            None,
            None,
            vec![("alive_ms", SdkValue::Int(alive_ms))],
        );
    }

    /// Runs `work` while in `phase`, emitting `{ phase, done: null, total: null, alive_ms }`
    /// at most every [`HEARTBEAT_INTERVAL`] while it stays silent.
    pub fn run_alive<T: Send>(
        &mut self,
        phase: &str,
        work: impl FnOnce() -> T + Send,
    ) -> Result<T, SdkRefusal> {
        self.run_alive_every(phase, HEARTBEAT_INTERVAL, work)
    }

    /// [`Self::run_alive`] with an explicit heartbeat `interval`.
    pub fn run_alive_every<T: Send>(
        &mut self,
        phase: &str,
        interval: Duration,
        work: impl FnOnce() -> T + Send,
    ) -> Result<T, SdkRefusal> {
        self.run_phased_with_every(Some(phase), interval, |_tx| work(), &mut |_| {})
    }

    /// Runs `work` on a scoped thread while emitting progress updates and
    /// periodic `alive_ms` heartbeats during phases without byte counts.
    pub fn run_phased<T: Send>(
        &mut self,
        initial_phase: Option<&str>,
        work: impl FnOnce(&PhaseSender) -> T + Send,
    ) -> Result<T, SdkRefusal> {
        self.run_phased_with(initial_phase, work, &mut |_| {})
    }

    /// [`Self::run_phased`], calling `on_phase_entered` on the calling thread
    /// before emitting each new phase from [`PhaseUpdate::Phase`].
    pub fn run_phased_with<T: Send>(
        &mut self,
        initial_phase: Option<&str>,
        work: impl FnOnce(&PhaseSender) -> T + Send,
        on_phase_entered: &mut dyn FnMut(&str),
    ) -> Result<T, SdkRefusal> {
        self.run_phased_with_every(initial_phase, HEARTBEAT_INTERVAL, work, on_phase_entered)
    }

    /// [`Self::run_phased_with`] with an explicit heartbeat `interval`.
    pub fn run_phased_with_every<T: Send>(
        &mut self,
        initial_phase: Option<&str>,
        interval: Duration,
        work: impl FnOnce(&PhaseSender) -> T + Send,
        on_phase_entered: &mut dyn FnMut(&str),
    ) -> Result<T, SdkRefusal> {
        self.run_phased_with_tick(initial_phase, interval, work, on_phase_entered, &mut || {})
    }

    /// [`Self::run_phased_with_every`], calling `on_tick` after each heartbeat wait timeout.
    #[doc(hidden)]
    pub fn run_phased_with_tick<T: Send>(
        &mut self,
        initial_phase: Option<&str>,
        interval: Duration,
        work: impl FnOnce(&PhaseSender) -> T + Send,
        on_phase_entered: &mut dyn FnMut(&str),
        on_tick: &mut dyn FnMut(),
    ) -> Result<T, SdkRefusal> {
        let interval = interval.max(Duration::from_millis(1));
        struct Tracker {
            active: Option<String>,
            byte_counted: bool,
            last_bytes: Option<(String, u64, Option<u64>)>,
            phase_started: Instant,
            last_emit: Instant,
        }
        impl Tracker {
            fn apply(
                &mut self,
                events: &mut Events<'_>,
                update: PhaseUpdate,
                on_phase_entered: &mut dyn FnMut(&str),
            ) {
                match update {
                    PhaseUpdate::Phase(phase) => {
                        if self.active.as_deref() != Some(phase.as_str()) {
                            self.active = Some(phase.clone());
                            self.byte_counted = false;
                            self.last_bytes = None;
                            self.phase_started = Instant::now();
                            on_phase_entered(&phase);
                        }
                        self.last_emit = Instant::now();
                        events.phase(&phase, None, None, Vec::new());
                    }
                    PhaseUpdate::Bytes { phase, done, total } => {
                        if self.active.as_deref() != Some(phase.as_str()) {
                            self.active = Some(phase.clone());
                            self.phase_started = Instant::now();
                            on_phase_entered(&phase);
                        }
                        self.byte_counted = true;
                        self.last_emit = Instant::now();
                        let next = (phase.clone(), done, total);
                        if self.last_bytes.as_ref() != Some(&next) {
                            let count = |n: u64| Some(n.min(i64::MAX as u64) as i64);
                            events.phase(&phase, count(done), total.and_then(count), Vec::new());
                            self.last_bytes = Some(next);
                        }
                    }
                    PhaseUpdate::Event(event) => {
                        if let Some(p) = event.get("progress") {
                            if let Some(phase) = p.get_text("phase") {
                                if self.active.as_deref() != Some(phase) {
                                    self.active = Some(phase.to_owned());
                                    self.byte_counted = false;
                                    self.last_bytes = None;
                                    self.phase_started = Instant::now();
                                }
                                if p.get_int("done").is_some() {
                                    self.byte_counted = true;
                                }
                                self.last_emit = Instant::now();
                            }
                        }
                        events.event(event);
                    }
                }
            }
        }
        std::thread::scope(|scope| {
            let (tx, rx) = mpsc::channel::<(PhaseUpdate, Option<mpsc::SyncSender<()>>)>();
            let sender = PhaseSender(tx);
            // the phase thread works for this thread's home: a worker call
            // made there sends this thread's home id (`disk::guest`), which
            // a new thread does not have of its own
            let home_id = crate::disk::guest::current_id();
            let spawned = if take_phase_thread_refusal() {
                Err(std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    "injected layerfs-phase spawn failure",
                ))
            } else {
                std::thread::Builder::new()
                    .name("layerfs-phase".into())
                    .spawn_scoped(scope, move || {
                        let _home = crate::disk::guest::sent(home_id.as_deref());
                        work(&sender)
                    })
            };
            let worker = spawned.map_err(|error| {
                refused(
                    "Unavailable",
                    format!("the phase thread did not start ({error})"),
                )
            })?;
            let mut tracker = Tracker {
                active: initial_phase.map(str::to_owned),
                byte_counted: false,
                last_bytes: None,
                phase_started: Instant::now(),
                last_emit: Instant::now(),
            };

            loop {
                let wait = interval.saturating_sub(tracker.last_emit.elapsed());
                match rx.recv_timeout(wait) {
                    Ok((update, ack)) => {
                        tracker.apply(self, update, on_phase_entered);
                        if let Some(ack) = ack {
                            let _ = ack.send(());
                        }
                        while let Ok((more, ack)) = rx.try_recv() {
                            tracker.apply(self, more, on_phase_entered);
                            if let Some(ack) = ack {
                                let _ = ack.send(());
                            }
                        }
                    }
                    Err(RecvTimeoutError::Timeout) => {
                        if !tracker.byte_counted {
                            if let Some(phase) = tracker.active.as_deref() {
                                let alive_ms = i64::try_from(
                                    tracker.phase_started.elapsed().as_millis().max(1),
                                )
                                .unwrap_or(i64::MAX);
                                self.alive(phase, alive_ms);
                            }
                        }
                        tracker.last_emit = Instant::now();
                        on_tick();
                    }
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
            while let Ok((update, ack)) = rx.try_recv() {
                tracker.apply(self, update, on_phase_entered);
                if let Some(ack) = ack {
                    let _ = ack.send(());
                }
            }
            Ok(worker
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic)))
        })
    }

    /// Passes on one event a worker sent, as it came.
    pub fn event(&mut self, event: SdkValue) {
        (self.sink)(event);
    }

    /// Sends one piece of a command's output, `{ stream, bytes }`.
    pub fn output(&mut self, stream: &str, bytes: &[u8]) {
        (self.sink)(SdkValue::map([
            ("stream", SdkValue::text(stream)),
            ("bytes", SdkValue::Bytes(bytes.to_vec())),
        ]));
    }
}

std::thread_local! {
    static REFUSE_NEXT_PHASE_THREAD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn take_phase_thread_refusal() -> bool {
    REFUSE_NEXT_PHASE_THREAD.with(|flag| flag.replace(false))
}

/// Clears any unconsumed one-shot `"layerfs-phase"` refusal on drop.
#[doc(hidden)]
pub struct PhaseThreadRefusalGuard(());

impl Drop for PhaseThreadRefusalGuard {
    fn drop(&mut self) {
        REFUSE_NEXT_PHASE_THREAD.with(|flag| flag.set(false));
    }
}

/// Refuses only the next `"layerfs-phase"` thread spawn on the calling thread.
#[doc(hidden)]
pub fn refuse_next_phase_thread() -> PhaseThreadRefusalGuard {
    REFUSE_NEXT_PHASE_THREAD.with(|flag| flag.set(true));
    PhaseThreadRefusalGuard(())
}
