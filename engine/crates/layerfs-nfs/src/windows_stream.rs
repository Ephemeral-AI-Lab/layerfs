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
pub(crate) struct Records(std::sync::Mutex<State>);
#[derive(Default)]
struct State {
    closed: bool,
    lost: bool,
    reading: usize,
}
impl Records {
    fn state(&self) -> io::Result<std::sync::MutexGuard<'_, State>> {
        self.0
            .lock()
            .map_err(|_| io::Error::other("NFS record state unavailable"))
    }
    pub(crate) fn seal(&self) -> io::Result<()> {
        let mut state = self.state()?;
        if state.lost || state.closed {
            return Err(io::Error::other("NFS record completion unknown"));
        }
        if state.reading != 0 {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "NFS record still in progress",
            ));
        }
        state.closed = true;
        Ok(())
    }
}

pub(crate) struct Stream<'a, F> {
    records: &'a Records,
    active: bool,
    socket: TcpStream,
    cancelled: F,
}

impl<F> Drop for Stream<'_, F> {
    fn drop(&mut self) {
        if self.active {
            // Partial record, failed reply or unwind. Do not turn a
            // disconnected writer into proof of a completed UNC export.
            if let Ok(mut state) = self.records.state() {
                state.lost = true;
                state.reading -= 1;
            }
        }
        // The accept table keeps another descriptor until the next accept.
        // Signal end of replies now, even after a truncated final record.
        drop(self.socket.shutdown(std::net::Shutdown::Write));
    }
}

impl<'a, F: Fn() -> bool> Stream<'a, F> {
    pub(crate) fn new(socket: TcpStream, records: &'a Records, cancelled: F) -> io::Result<Self> {
        socket.set_nonblocking(true)?;
        Ok(Self {
            socket,
            records,
            active: false,
            cancelled,
        })
    }

    /// Only after releasing the publication tickets and writing the
    /// response. Read-ahead remains admitted through the next reply.
    pub(crate) fn completed(&mut self, buffered: bool) {
        if self.active && !buffered {
            if let Ok(mut state) = self.records.state() {
                state.reading -= 1;
                self.active = false;
            }
        }
    }

    /// WouldBlock means zero progress. Wait for readiness of this same
    /// buffer only. Pass every transfer count or terminal error straight
    /// back to the RPC framer, which owns the remaining bytes.
    fn ready(
        &mut self,
        mut part: impl FnMut(&mut TcpStream) -> io::Result<usize>,
    ) -> io::Result<usize> {
        // A loopback peer often has its next fragment ready within the
        // current clock tick. Yield briefly before parking an idle worker.
        let waiting = Instant::now();
        let mut pause = Duration::from_micros(250);
        loop {
            if (self.cancelled)() {
                return Err(io::ErrorKind::ConnectionAborted.into());
            }
            match part(&mut self.socket) {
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
        let n = self.ready(|socket| socket.read(bytes))?;
        if n > 0 && !self.active {
            let mut state = self.records.state()?;
            if state.closed {
                return Err(io::ErrorKind::ConnectionAborted.into());
            }
            state.reading += 1;
            self.active = true;
        }
        Ok(n)
    }
}

impl<F: Fn() -> bool> Write for Stream<'_, F> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.ready(|socket| socket.write(bytes))
    }

    fn write_vectored(&mut self, bytes: &[IoSlice<'_>]) -> io::Result<usize> {
        self.ready(|socket| socket.write_vectored(bytes))
    }

    fn flush(&mut self) -> io::Result<()> {
        self.socket.flush()
    }
}
