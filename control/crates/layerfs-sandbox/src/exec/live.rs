//! Bounded live output relay for streaming `workspace.exec` calls.
//!
//! The command's pipe loop writes every chunk into its [`super::output::Spool`]
//! first, then offers the chunk to [`LiveChannel`] without blocking. When the
//! queue reaches [`LIVE_QUEUE_BYTES`] (or [`LIVE_MAX_CHUNKS`] under tiny
//! alternating writes), the offering stream stops live delivery and records
//! the exact byte offset accepted so far; after the command exits, `drain`
//! resumes from that offset using the spool so callers observe zero lost bytes
//! and zero duplicates.
use layerfs_protocol::sdk::SdkValue;
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};

/// Maximum queued output bytes per live streaming exec (512 KiB).
pub const LIVE_QUEUE_BYTES: usize = 512 * 1024;

/// Maximum bytes coalesced into one live output event chunk (64 KiB).
const LIVE_CHUNK_BYTES: usize = 64 * 1024;

/// Maximum queued output chunks, bounding per-entry `Vec` header overhead
/// under tiny alternating stdout/stderr writes.
const LIVE_MAX_CHUNKS: usize = 1024;

enum Item {
    /// Control event (such as `exec_started`), never subject to output backpressure.
    Control(SdkValue),
    /// One live output chunk for `"stdout"` or `"stderr"`.
    Output(&'static str, Vec<u8>),
}

#[derive(Default)]
struct State {
    items: VecDeque<Item>,
    queued_bytes: usize,
    queued_chunks: usize,
    closed: bool,
    abandoned: bool,
}

/// One exec's thread-safe bounded relay between the runner thread and the
/// calling thread that delivers events.
pub struct LiveChannel {
    state: Mutex<State>,
    wake: Condvar,
    limit_bytes: usize,
}

impl Default for LiveChannel {
    fn default() -> Self {
        Self::new()
    }
}

impl LiveChannel {
    /// Creates a relay bounded at [`LIVE_QUEUE_BYTES`].
    pub fn new() -> Self {
        Self::with_limit(LIVE_QUEUE_BYTES)
    }

    /// Creates a relay with an explicit byte limit (`limit_bytes`).
    pub fn with_limit(limit_bytes: usize) -> Self {
        Self {
            state: Mutex::new(State::default()),
            wake: Condvar::new(),
            limit_bytes,
        }
    }

    /// Enqueues a control event (such as `exec_started`), bypassing output
    /// backpressure so stop-handle delivery is never dropped.
    pub fn send_control(&self, event: SdkValue) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.closed || state.abandoned {
            return;
        }
        state.items.push_back(Item::Control(event));
        self.wake.notify_one();
    }

    /// Non-blocking offer of one output chunk for `stream` (`"stdout"` or
    /// `"stderr"`). Returns `true` when accepted into the bounded queue and
    /// `false` when full, closed, or abandoned (in which case the caller's
    /// stream falls back to post-exit delivery from its spool).
    pub fn offer_output(&self, stream: &'static str, data: &[u8]) -> bool {
        if data.is_empty() {
            return true;
        }
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.closed || state.abandoned {
            return false;
        }
        if state.queued_bytes.saturating_add(data.len()) > self.limit_bytes {
            return false;
        }
        if let Some(Item::Output(last_stream, buf)) = state.items.back_mut() {
            if *last_stream == stream && buf.len().saturating_add(data.len()) <= LIVE_CHUNK_BYTES {
                buf.extend_from_slice(data);
                state.queued_bytes += data.len();
                self.wake.notify_one();
                return true;
            }
        }
        if state.queued_chunks >= LIVE_MAX_CHUNKS {
            return false;
        }
        state.items.push_back(Item::Output(stream, data.to_vec()));
        state.queued_bytes += data.len();
        state.queued_chunks += 1;
        self.wake.notify_one();
        true
    }

    /// Receives the next queued event, blocking until one arrives or the
    /// producer closes the channel after draining all queued items.
    pub fn recv(&self) -> Option<SdkValue> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(item) = state.items.pop_front() {
                match item {
                    Item::Control(event) => return Some(event),
                    Item::Output(stream, bytes) => {
                        state.queued_bytes = state.queued_bytes.saturating_sub(bytes.len());
                        state.queued_chunks = state.queued_chunks.saturating_sub(1);
                        return Some(SdkValue::map([
                            ("stream", SdkValue::text(stream)),
                            ("bytes", SdkValue::Bytes(bytes)),
                        ]));
                    }
                }
            }
            if state.closed {
                return None;
            }
            state = self.wake.wait(state).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Marks the producer finished; queued items remain deliverable until
    /// drained, after which [`Self::recv`] returns `None`.
    pub fn close(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.closed = true;
        self.wake.notify_all();
    }

    /// Marks the consumer gone (for example if event delivery unwound), so
    /// further offers fail immediately without retaining bytes.
    pub fn abandon(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.abandoned = true;
        state.items.clear();
        state.queued_bytes = 0;
        state.queued_chunks = 0;
        self.wake.notify_all();
    }
}

/// Per-stream live publisher attached to one [`super::output::Spool`].
///
/// Tracks the contiguous byte prefix `0..sent` accepted into [`LiveChannel`].
/// Once an offer is rejected (queue full or consumer gone), `fell_back` latches
/// so no later chunks skip ahead out of order; post-exit drain resumes from
/// `sent`.
pub struct LiveWriter {
    stream: &'static str,
    channel: Arc<LiveChannel>,
    sent: u64,
    fell_back: bool,
}

impl LiveWriter {
    /// Creates a live publisher for `stream` (`"stdout"` or `"stderr"`).
    pub fn new(stream: &'static str, channel: Arc<LiveChannel>) -> Self {
        Self {
            stream,
            channel,
            sent: 0,
            fell_back: false,
        }
    }

    /// Offers `data` without blocking; latches fallback on the first refusal.
    pub fn offer(&mut self, data: &[u8]) {
        if self.fell_back || data.is_empty() {
            return;
        }
        if self.channel.offer_output(self.stream, data) {
            self.sent = self.sent.saturating_add(data.len() as u64);
        } else {
            self.fell_back = true;
        }
    }

    /// Total contiguous bytes of this stream accepted for live delivery.
    pub fn sent(&self) -> u64 {
        self.sent
    }

    /// Whether this stream fell back to post-exit spool delivery.
    pub fn fell_back(&self) -> bool {
        self.fell_back
    }
}
