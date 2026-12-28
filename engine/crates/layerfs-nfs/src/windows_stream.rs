//! On Windows a shutdown from a cloned socket can send FIN and leave a
//! blocking recv pending until the client closes. Keep even partial RPC
//! fragments cancellable. Stop and eviction of an unnamed peer both wake its worker.
use std::{
    io::{self, IoSlice, Read, Write},
    net::TcpStream,
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex, MutexGuard, TryLockError,
    },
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

// The controller alone waits here. A blocked acceptor can be creating
// a worker or joining an evicted peer. A record lock can also be busy
// when a poll or reply retires. Neither wait gets a new budget.
#[derive(Clone, Copy)]
pub(crate) struct Deadline(Instant);
impl Deadline {
    pub(crate) fn unc() -> Self {
        Self(Instant::now() + Duration::from_secs(2))
    }

    fn remaining(self) -> io::Result<Duration> {
        let left = self.0.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "NFS release deadline elapsed",
            ));
        }
        Ok(left)
    }

    fn pause(self) -> io::Result<()> {
        thread::sleep(self.remaining()?.min(Duration::from_millis(1)));
        Ok(())
    }

    pub(crate) fn lock<T>(self, lock: &Mutex<T>) -> io::Result<MutexGuard<'_, T>> {
        loop {
            self.remaining()?;
            match lock.try_lock() {
                Ok(guard) => return Ok(guard),
                Err(TryLockError::Poisoned(_)) => {
                    return Err(io::Error::other("NFS release state unavailable"))
                }
                Err(TryLockError::WouldBlock) => self.pause()?,
            }
        }
    }
}

/// The redirector can keep idle TCP connections after every file is
/// closed. Admit received bytes before handing them to the decoder. The
/// short lock covers only admission, completion and the one seal decision.
#[derive(Default)]
pub(crate) struct Records {
    state: Mutex<State>,
}
#[derive(Default)]
struct State {
    closed: bool,
    lost: bool,
    // First-read reservations cover only the nonblocking syscall. No
    // reservation survives a readiness wait on an otherwise idle socket.
    polling: usize,
    pause_until: Option<Instant>,
    reading: usize,
    // A subset of reading. Each has a complete request, no buffered
    // successor and a reply attempt which can still fail.
    replying: usize,
}
impl Records {
    fn state(&self) -> io::Result<MutexGuard<'_, State>> {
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
            // If closing timed out with the lock held by another thread,
            // the pause expires without requiring the controller to re-lock.
            if let Some(until) = state.pause_until {
                if Instant::now() < until {
                    return Err(io::ErrorKind::WouldBlock.into());
                }
                state.pause_until = None;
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
        result
    }

    // Direct and drive have no live workers here. Only UNC can have
    // reserved polls or replies with publication tickets still held.
    pub(crate) fn seal(
        &self,
        deadline: Option<Deadline>,
        eligible: impl FnOnce() -> bool,
    ) -> io::Result<()> {
        let mut state = if let Some(limit) = deadline {
            loop {
                let mut state = limit.lock(&self.state)?;
                if !state.retiring() {
                    state.pause_until = None;
                    break state;
                }
                // Pause only first reads. A poll must reserve a record or
                // release its slot. A buffered successor or a running
                // procedure cannot be treated as the last reply.
                state.pause_until = Some(limit.0);
                drop(state);
                limit.pause()?;
            }
        } else {
            self.state()?
        };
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
        // A late wake or lock handoff cannot authorize success.
        if let Some(limit) = deadline {
            limit.remaining()?;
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
