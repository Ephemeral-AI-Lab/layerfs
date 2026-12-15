//! A live exec's output on its way to its caller while the command runs
//! (`workspace.exec` with `stream`, or a front end's output functions,
//! #1193).
//!
//! Each stream's sink on the side that runs the command is a [`Tee`]: every
//! chunk the Sandbox backend reads goes to the stream's spool first, as for
//! any exec (`crate::exec::output`), then a copy is offered to the
//! caller's bounded [`Queue`] without waiting. A full queue (a caller
//! slower than the command) or one whose caller is gone marks that stream
//! behind: it sends nothing more live, so the pipe loop never waits on the
//! caller and `POST_EXIT_DRAIN` and `output_held` hold as before. Once the
//! command's streams closed, [`Tee::finish`] sends what did not go out live
//! from the finished spool, in order and after the live chunks. Each byte
//! of a stream reaches the caller once, in order; stdout and stderr are not
//! ordered against each other.
use crate::exec::output::Spool;
use layerfs_protocol::sdk::SdkValue;
use std::io::{self, Write};
use std::sync::mpsc::SyncSender;

/// Events a live exec's queue holds at most: with pieces of at most
/// [`CHUNK`] bytes, about 512 KiB of output per exec.
pub const DEPTH: usize = 64;

/// Largest piece of output one event from the side that runs a command
/// carries: the backend's read window.
const CHUNK: usize = 8 * 1024;

/// The queue a live exec's events go to its caller by, the relay's
/// (`route::machine::relay`): bounded at [`DEPTH`] events.
pub type Queue = SyncSender<SdkValue>;

/// One piece of a command's output as an event, `{ stream, bytes }`.
pub fn event(stream: &str, bytes: &[u8]) -> SdkValue {
    SdkValue::map([
        ("stream", SdkValue::text(stream)),
        ("bytes", SdkValue::Bytes(bytes.to_vec())),
    ])
}

/// One stream's sink on the side that runs a command: its spool, and for a
/// live exec the caller's queue with how many bytes went out live.
pub struct Tee {
    spool: Spool,
    stream: &'static str,
    queue: Option<Queue>,
    behind: bool,
    sent: u64,
}

impl Tee {
    /// Stream `stream` (`stdout` or `stderr`) kept in `spool`, and passed
    /// on to `queue` while the command runs when the exec is live.
    pub fn new(spool: Spool, stream: &'static str, queue: Option<Queue>) -> Self {
        Self {
            spool,
            stream,
            queue,
            behind: false,
            sent: 0,
        }
    }

    /// Whether its stream goes to a caller: then every byte has reached the
    /// queue once [`Self::finish`] returned, unless the caller went away.
    pub fn live(&self) -> bool {
        self.queue.is_some()
    }

    /// Its spool, once the command's streams closed: for a live exec, the
    /// bytes that did not go out live are sent first, in pieces of at most
    /// [`CHUNK`] bytes and waiting on the caller as long as it takes; a
    /// caller that went away gets nothing more. Nothing else times it.
    pub fn finish(mut self) -> io::Result<Spool> {
        if let Some(queue) = self.queue.take() {
            let stream = self.stream;
            let mut sent = |bytes: &[u8]| queue.send(event(stream, bytes)).is_ok();
            self.spool.replay(self.sent, CHUNK, &mut sent)?;
        }
        Ok(self.spool)
    }
}

impl Write for Tee {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let written = self.spool.write(data)?;
        if let (Some(queue), false) = (&self.queue, self.behind) {
            for piece in data[..written].chunks(CHUNK) {
                // a full queue or a caller gone: the rest of this stream
                // goes once the command's streams closed
                if queue.try_send(event(self.stream, piece)).is_err() {
                    self.behind = true;
                    break;
                }
                self.sent += piece.len() as u64;
            }
        }
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.spool.flush()
    }
}
