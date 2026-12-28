//! On Windows a shutdown from a cloned socket can send FIN and leave a
//! blocking recv pending until the client closes. Keep even partial RPC
//! fragments cancellable. Stop and eviction of an unnamed peer both wake its worker.
use std::{
    io::{self, IoSlice, Read, Write},
    net::TcpStream,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

/// The accept loop can reclaim a finished thread before a direct drain.
/// Preserve an unwind even after the worker leaves the connection table.
pub(crate) struct WorkerExit<'a>(pub(crate) &'a AtomicBool);
impl Drop for WorkerExit<'_> {
    fn drop(&mut self) {
        if thread::panicking() {
            self.0.store(true, Ordering::Release);
        }
    }
}

/// The redirector can keep idle TCP connections after every file is
/// closed. Admit received bytes before handing them to the decoder. The
/// short lock covers only admission, completion and the one seal decision.
#[derive(Default)]
pub(crate) struct Records {
    state: std::sync::Mutex<State>,
    retired: std::sync::Condvar,
}
#[derive(Default)]
struct State {
    closed: bool,
    lost: bool,
    // First-read reservations cover only the nonblocking syscall. No
    // reservation survives a readiness wait on an otherwise idle socket.
    polling: usize,
    sealing: bool,
    reading: usize,
    // A subset of reading. Each has a complete request, no buffered
    // successor and a reply attempt which can still fail.
    replying: usize,
}
impl Records {
    fn state(&self) -> io::Result<std::sync::MutexGuard<'_, State>> {
        self.state
            .lock()
            .map_err(|_| io::Error::other("NFS record state unavailable"))
    }

    // An idle peer owns no record. Before receiving its first byte, reserve
    // a poll so a concurrent seal cannot run between receive and admission.
    fn first(
        &self,
        socket: &mut TcpStream,
        bytes: &mut [u8],
        active: &mut bool,
    ) -> io::Result<usize> {
        {
            let mut state = self.state()?;
            if state.closed {
                return Err(io::ErrorKind::ConnectionAborted.into());
            }
            if state.sealing {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            state.polling += 1;
        }
        let result = socket.read(bytes);
        let mut state = self.state()?;
        state.polling -= 1;
        if matches!(&result, Ok(n) if *n > 0) {
            state.reading += 1;
            *active = true;
        }
        if state.sealing && state.polling == 0 {
            self.retired.notify_all();
        }
        result
    }

    pub(crate) fn seal(&self, eligible: impl FnOnce() -> bool) -> io::Result<()> {
        let mut state = self.state()?;
        // A client can already have the last byte while this worker still
        // owns reply tickets. Wait only for the final reply phase. A partial
        // record, read-ahead or a still-running procedure is never a reply.
        if state.retiring() {
            // Pause only new first reads. An in-progress poll is converted
            // into a record or released before this decision. Both phases
            // share one deadline. A refused seal must leave the export live.
            state.sealing = true;
            (state, _) = self
                .retired
                .wait_timeout_while(state, Duration::from_secs(2), |s| s.retiring())
                .map_err(|_| io::Error::other("NFS record state unavailable"))?;
            state.sealing = false;
        }
        if state.lost || state.closed {
            return Err(io::Error::other("NFS record completion unknown"));
        }
        if state.polling != 0 || state.reading != 0 {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "NFS record still in progress",
            ));
        }
        if !eligible() {
            return Err(io::Error::other("NFS release not confirmed"));
        }
        state.closed = true;
        Ok(())
    }
}

impl State {
    fn retiring(&self) -> bool {
        !self.lost && (self.polling != 0 || (self.reading != 0 && self.reading == self.replying))
    }
}

pub(crate) struct Stream<'a, F> {
    records: &'a Records,
    active: bool,
    replying: bool,
    socket: TcpStream,
    cancelled: F,
}

impl<F> Stream<'_, F> {
    fn retire(&mut self, lost: bool, publish: impl FnOnce()) {
        if let Ok(mut state) = self.records.state() {
            state.lost |= lost;
            state.reading -= 1;
            state.replying -= usize::from(self.replying);
            self.active = false;
            self.replying = false;
            publish();
            if lost || state.reading == 0 {
                self.records.retired.notify_all();
            }
        }
    }
}

impl<F> Drop for Stream<'_, F> {
    fn drop(&mut self) {
        if self.active {
            // Disconnect, failed reply or unwind. Keep the loss even after
            // the accept loop reaps this worker and its last descriptor.
            self.retire(true, || {});
        }
        // The accept table keeps another descriptor until the next accept.
        // Signal end of replies now, even after a truncated final record.
        drop(self.socket.shutdown(std::net::Shutdown::Write));
    }
}

impl<'a, F: Fn() -> bool> Stream<'a, F> {
    pub(crate) fn new(socket: TcpStream, records: &'a Records, cancelled: F) -> Self {
        Self {
            socket,
            records,
            active: false,
            replying: false,
            cancelled,
        }
    }

    /// Announce before the first reply byte, without holding a lock over
    /// socket I/O or ticket release. A buffered successor keeps admission.
    pub(crate) fn begin_reply(&mut self, buffered: bool) {
        if self.active && !buffered {
            if let Ok(mut state) = self.records.state() {
                state.replying += 1;
                self.replying = true;
            }
        }
    }

    pub(crate) fn completed(&mut self, buffered: bool, publish: impl FnOnce()) {
        if self.active && !buffered {
            self.retire(false, publish);
        } else {
            publish();
        }
    }

    /// WouldBlock means zero progress. Wait for readiness of this same
    /// buffer only. Pass every transfer count or terminal error straight
    /// back to the RPC framer, which owns the remaining bytes.
    fn ready(&mut self, mut part: impl FnMut(&mut Self) -> io::Result<usize>) -> io::Result<usize> {
        // A loopback peer often has its next fragment ready within the
        // current clock tick. Yield briefly before parking an idle worker.
        let waiting = Instant::now();
        let mut pause = Duration::from_micros(250);
        loop {
            if (self.cancelled)() {
                return Err(io::ErrorKind::ConnectionAborted.into());
            }
            match part(self) {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    // A client can spend several milliseconds consuming a
                    // directory reply. A short park can still cost an entire
                    // Windows clock tick, so reserve it for idle connections.
                    let elapsed = waiting.elapsed();
                    if elapsed < Duration::from_micros(200) {
                        thread::yield_now();
                    } else if elapsed < Duration::from_millis(32) {
                        thread::sleep(pause);
                        pause = (pause * 2).min(Duration::from_millis(1));
                    } else {
                        thread::park_timeout(Duration::from_millis(16));
                    }
                }
                result => return result,
            }
        }
    }
}

impl<F: Fn() -> bool> Read for Stream<'_, F> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.ready(|s| {
            if s.active {
                s.socket.read(bytes)
            } else {
                s.records.first(&mut s.socket, bytes, &mut s.active)
            }
        })
    }
}

impl<F: Fn() -> bool> Write for Stream<'_, F> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.ready(|s| s.socket.write(bytes))
    }

    fn write_vectored(&mut self, bytes: &[IoSlice<'_>]) -> io::Result<usize> {
        self.ready(|s| s.socket.write_vectored(bytes))
    }

    fn flush(&mut self) -> io::Result<()> {
        self.socket.flush()
    }
}
