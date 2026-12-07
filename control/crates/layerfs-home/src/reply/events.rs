//! A running call's one event stream (O22): progress, a worker's events and
//! a command's output. The entities emit through it; the call surface
//! (`layerfs-api`) gives each call one (layerfs-project#107).
use layerfs_protocol::sdk::SdkValue;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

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
