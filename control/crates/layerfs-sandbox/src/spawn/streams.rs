//! An ordinary command's streams, copied to the caller's sinks as they
//! arrive, and its standard input fed without blocking the answer once the
//! root process exits. Both local backends share [`drive`]: stdout and
//! stderr are drained until EOF while the root runs and for up to
//! [`POST_EXIT_DRAIN`] after it exits; stdin feeding stops immediately when
//! the root exits. Whoever reaps the root says so on a pipe ([`Ended`]): a
//! `namespaces` Sandbox's init stage, or on `process` the [`Waiter`], a
//! thread admitted before the command is launched.
use nix::errno::Errno;
#[cfg(not(target_os = "linux"))]
use nix::fcntl::FdFlag;
use nix::fcntl::{fcntl, FcntlArg, OFlag};
use nix::poll::{poll, PollFd, PollFlags, PollTimeout};
use nix::time::{clock_gettime, ClockId};
use std::fs::File;
use std::io::{self, Read, Write};
#[cfg(target_os = "linux")]
use std::net::Shutdown;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
#[cfg(target_os = "linux")]
use std::os::unix::net::UnixStream;
use std::os::unix::process::ExitStatusExt;
use std::process::{Child, ChildStdin, ExitStatus};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// Fixed time limit for draining stdout and stderr after the command's root
/// process exits. Output written after this limit is not returned.
pub const POST_EXIT_DRAIN: Duration = Duration::from_millis(200);

/// One read/write window for stream copying and stdin feeding.
const WINDOW: usize = 8192;

/// How a command's root process ended, as whoever reaped it says once on a
/// pipe: its wait status and when that was, on the monotonic clock, which
/// every process of this kernel reads alike. A pipe that closes without it
/// is a root process nobody saw end.
#[derive(Clone, Copy, Debug)]
pub struct Ended {
    status: ExitStatus,
    at: Duration,
}

impl Ended {
    /// The bytes it is said in, few enough that a pipe never splits them.
    const SIZE: usize = 12;

    /// The end of a process just reaped with `status`.
    pub fn now(status: ExitStatus) -> Self {
        Self {
            status,
            at: monotonic(),
        }
    }

    /// Says it on `pipe`; nothing changes when the run it is for is gone.
    pub fn say(self, pipe: impl AsFd) {
        let mut said = [0u8; Self::SIZE];
        let (status, at) = said.split_at_mut(4);
        status.copy_from_slice(&self.status.into_raw().to_ne_bytes());
        at.copy_from_slice(&(self.at.as_nanos() as u64).to_ne_bytes());
        while matches!(nix::unistd::write(&pipe, &said), Err(Errno::EINTR)) {}
    }

    /// Waits for it on `pipe`.
    fn hear(pipe: impl AsFd) -> Option<Self> {
        let mut said = [0u8; Self::SIZE];
        let read = loop {
            match nix::unistd::read(&pipe, &mut said) {
                Err(Errno::EINTR) => continue,
                other => break other,
            }
        };
        if read != Ok(Self::SIZE) {
            return None;
        }
        let (status, at) = said.split_at(4);
        Some(Self {
            status: ExitStatus::from_raw(i32::from_ne_bytes(status.try_into().ok()?)),
            at: Duration::from_nanos(u64::from_ne_bytes(at.try_into().ok()?)),
        })
    }

    /// When it was, on this process's clock.
    fn instant(self) -> Instant {
        let now = Instant::now();
        now.checked_sub(monotonic().saturating_sub(self.at))
            .unwrap_or(now)
    }
}

fn monotonic() -> Duration {
    clock_gettime(ClockId::CLOCK_MONOTONIC).map_or(Duration::ZERO, Duration::from)
}

/// The pipe a root process's end is said on, heard once. Dropped before
/// that, it waits for it: no run returns, a panic of its sink included,
/// while its root process runs.
pub(crate) struct End {
    pipe: OwnedFd,
    heard: Option<Option<Ended>>,
}

impl End {
    pub(crate) fn on(pipe: OwnedFd) -> Self {
        Self { pipe, heard: None }
    }

    /// The end, waited for unless it was heard; `None` when nobody saw it.
    pub(crate) fn hear(&mut self) -> Option<Ended> {
        *self.heard.get_or_insert_with(|| Ended::hear(&self.pipe))
    }
}

impl Drop for End {
    fn drop(&mut self) {
        self.hear();
    }
}

/// Where a command's standard input is written: its stdin pipe, or (on
/// `namespaces`) a socket pair.
pub(crate) enum Input {
    Pipe(ChildStdin),
    #[cfg(target_os = "linux")]
    Socket(UnixStream),
}

impl Input {
    fn as_fd(&self) -> BorrowedFd<'_> {
        match self {
            Self::Pipe(pipe) => pipe.as_fd(),
            #[cfg(target_os = "linux")]
            Self::Socket(socket) => socket.as_fd(),
        }
    }

    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        match self {
            Self::Pipe(pipe) => pipe.write(bytes),
            #[cfg(target_os = "linux")]
            Self::Socket(socket) => (&*socket).write(bytes),
        }
    }
}

/// The outcome of [`drive`].
pub(crate) struct Driven {
    /// `None` when nobody saw the root process end.
    pub(crate) status: Option<ExitStatus>,
    pub(crate) stdout_bytes: u64,
    pub(crate) stderr_bytes: u64,
    pub(crate) output_held: bool,
}

#[derive(Clone, Copy)]
enum Slot {
    End,
    Out,
    Err,
    In,
}

/// The `layerfs-exec-wait` thread and its pipe, admitted while nothing is
/// launched: a thread the OS refuses is an error then, with no command to
/// clean up. The thread waits on a one-shot channel for the launched child,
/// so it never outlives a launch that failed or was not handed to it.
pub(crate) struct Waiter {
    child: Option<mpsc::Sender<(Child, OwnedFd)>>,
    pipe: Option<(OwnedFd, OwnedFd)>,
    thread: Option<std::thread::JoinHandle<io::Result<()>>>,
}

impl Waiter {
    /// The pipe and the waiter, before the command starts.
    pub(crate) fn admit() -> io::Result<Self> {
        let pipe = end_pipe()?;
        let (child, handed) = mpsc::channel::<(Child, OwnedFd)>();
        let thread = std::thread::Builder::new()
            .name("layerfs-exec-wait".into())
            .spawn(move || {
                let (mut child, end) = handed
                    .recv()
                    .map_err(|_| io::Error::other("exec waiter was not handed its command"))?;
                Ended::now(child.wait()?).say(&end);
                Ok(())
            })?;
        Ok(Self {
            child: Some(child),
            pipe: Some(pipe),
            thread: Some(thread),
        })
    }

    /// This end of the launched command's pipes, non-blocking: they exist
    /// only once it started.
    pub(crate) fn prepare(&self, input: &Option<Input>, child: &mut Child) -> io::Result<()> {
        if let Some(ref stream) = input {
            set_nonblocking(stream.as_fd())?;
        }
        if let Some(ref pipe) = child.stdout {
            set_nonblocking(pipe.as_fd())?;
        }
        if let Some(ref pipe) = child.stderr {
            set_nonblocking(pipe.as_fd())?;
        }
        Ok(())
    }

    /// Hands `child` to the waiter and [`drive`]s its stdin, stdout and
    /// stderr.
    pub(crate) fn drive(
        mut self,
        mut child: Child,
        input: Option<Input>,
        stdin_bytes: Option<&[u8]>,
        stdout: &mut (dyn Write + Send),
        stderr: &mut (dyn Write + Send),
    ) -> io::Result<Driven> {
        let out = child.stdout.take().map(OwnedFd::from).map(File::from);
        let err = child.stderr.take().map(OwnedFd::from).map(File::from);
        let (end, said) = self.pipe.take().expect("admitted");
        self.child
            .take()
            .expect("admitted")
            .send((child, said))
            .map_err(|_| io::Error::other("exec waiter ended before its command came"))?;
        let driven = drive(
            End::on(end),
            (out, err),
            (input, stdin_bytes),
            (stdout, stderr),
        );
        let waited = self
            .thread
            .take()
            .expect("admitted")
            .join()
            .unwrap_or_else(|_| Err(io::Error::other("exec waiter panicked")));
        // the sink's error first, else the wait's
        let driven = driven?;
        waited?;
        Ok(driven)
    }
}

/// Drives a started command's streams (`out`, `err` and `input`, this
/// process's ends of them, non-blocking) until its root process ended
/// (`end`) and its output either reaches EOF or hits [`POST_EXIT_DRAIN`].
///
/// A sink failure closes all pipes, still waits for the root process to
/// exit, and returns the sink's error. Stdin stops as soon as the root
/// process exits and never blocks the answer.
pub(crate) fn drive(
    mut end: End,
    (mut out, mut err): (Option<File>, Option<File>),
    (mut input, stdin_bytes): (Option<Input>, Option<&[u8]>),
    (stdout, stderr): (&mut (dyn Write + Send), &mut (dyn Write + Send)),
) -> io::Result<Driven> {
    let stdin_bytes = stdin_bytes.filter(|bytes| !bytes.is_empty());
    if stdin_bytes.is_none() {
        close_input(&mut input);
    }
    let mut stdin_pos = 0usize;
    let mut stdout_bytes = 0u64;
    let mut stderr_bytes = 0u64;
    let mut drain_deadline: Option<Instant> = None;
    let mut sink_error: Option<io::Error> = None;
    let mut window = [0u8; WINDOW];

    loop {
        if drain_deadline.is_some() && out.is_none() && err.is_none() {
            break;
        }
        let timeout = match drain_deadline {
            None => PollTimeout::NONE,
            Some(deadline) => {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    if let Err(error) = drain_available(
                        &mut out,
                        stdout,
                        &mut stdout_bytes,
                        &mut err,
                        stderr,
                        &mut stderr_bytes,
                        &mut window,
                    ) {
                        sink_error = Some(error);
                    }
                    break;
                }
                PollTimeout::try_from(left.max(Duration::from_millis(1)))
                    .unwrap_or(PollTimeout::MAX)
            }
        };

        let mut fds = Vec::with_capacity(4);
        let mut tags = [Slot::End; 4];
        let mut count = 0usize;
        if drain_deadline.is_none() {
            fds.push(PollFd::new(end.pipe.as_fd(), PollFlags::POLLIN));
            tags[count] = Slot::End;
            count += 1;
        }
        if let Some(ref stream) = out {
            fds.push(PollFd::new(stream.as_fd(), PollFlags::POLLIN));
            tags[count] = Slot::Out;
            count += 1;
        }
        if let Some(ref stream) = err {
            fds.push(PollFd::new(stream.as_fd(), PollFlags::POLLIN));
            tags[count] = Slot::Err;
            count += 1;
        }
        if let Some(ref stream) = input {
            fds.push(PollFd::new(stream.as_fd(), PollFlags::POLLOUT));
            tags[count] = Slot::In;
            count += 1;
        }

        let ready = match poll(&mut fds, timeout) {
            Ok(n) => n,
            Err(Errno::EINTR) => continue,
            Err(errno) => {
                sink_error = Some(io::Error::from(errno));
                break;
            }
        };
        if ready == 0 {
            continue;
        }

        let mut revents = [PollFlags::empty(); 4];
        for (i, fd) in fds.iter().enumerate() {
            revents[i] = fd.revents().unwrap_or_else(PollFlags::empty);
        }
        drop(fds);

        for i in 0..count {
            let flags = revents[i];
            if flags.is_empty() {
                continue;
            }
            match tags[i] {
                Slot::End => {
                    let exited = end.hear().map_or_else(Instant::now, Ended::instant);
                    close_input(&mut input);
                    // the drain limit starts at the root's end; other streams
                    // that are ready in this same poll are still read below,
                    // even when the limit has already passed (a late answer,
                    // a mount or unmount holding the Sandbox's lock)
                    drain_deadline = Some(exited + POST_EXIT_DRAIN);
                }
                Slot::Out => {
                    if let Err(error) =
                        read_stream(&mut out, stdout, &mut stdout_bytes, &mut window, false)
                    {
                        sink_error = Some(error);
                        break;
                    }
                }
                Slot::Err => {
                    if let Err(error) =
                        read_stream(&mut err, stderr, &mut stderr_bytes, &mut window, false)
                    {
                        sink_error = Some(error);
                        break;
                    }
                }
                Slot::In => {
                    if let Some(bytes) = stdin_bytes {
                        write_step(&mut input, bytes, &mut stdin_pos, flags);
                    }
                }
            }
        }
        if sink_error.is_some() {
            break;
        }
    }

    let output_held = sink_error.is_none() && (out.is_some() || err.is_some());
    close_input(&mut input);
    drop(out);
    drop(err);

    let ended = end.hear();
    if let Some(error) = sink_error {
        return Err(error);
    }
    Ok(Driven {
        status: ended.map(|ended| ended.status),
        stdout_bytes,
        stderr_bytes,
        output_held,
    })
}

impl Drop for Waiter {
    /// A waiter no command was handed to ends here: its channel closes
    /// first, and it is joined, so none outlives the call that admitted it.
    fn drop(&mut self) {
        self.child = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn end_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    #[cfg(target_os = "linux")]
    {
        nix::unistd::pipe2(OFlag::O_CLOEXEC).map_err(io::Error::from)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let (read, write) = nix::unistd::pipe().map_err(io::Error::from)?;
        set_cloexec(read.as_fd())?;
        set_cloexec(write.as_fd())?;
        Ok((read, write))
    }
}

/// Drains what is already in the pipes at the drain deadline: every stream
/// that reports data (`POLLIN`), a closed write end (`POLLHUP`) or an error,
/// whether or not its write end closed. A descendant that still holds the
/// other end makes the pipe report data without `POLLHUP`; output written
/// before the root exited is in the pipe by the deadline, and a late answer
/// (the caller or the worker held by another call, or by a mount or unmount)
/// reaches the deadline before its first read. Reading only closed streams
/// here dropped that output.
fn drain_available(
    out: &mut Option<File>,
    stdout: &mut (dyn Write + Send),
    stdout_bytes: &mut u64,
    err: &mut Option<File>,
    stderr: &mut (dyn Write + Send),
    stderr_bytes: &mut u64,
    window: &mut [u8; WINDOW],
) -> io::Result<()> {
    let mut readable_out = false;
    let mut readable_err = false;
    let mut fds = Vec::with_capacity(2);
    let mut which = [Slot::Out; 2];
    let mut count = 0usize;
    if let Some(ref stream) = out {
        fds.push(PollFd::new(stream.as_fd(), PollFlags::POLLIN));
        which[count] = Slot::Out;
        count += 1;
    }
    if let Some(ref stream) = err {
        fds.push(PollFd::new(stream.as_fd(), PollFlags::POLLIN));
        which[count] = Slot::Err;
        count += 1;
    }
    if count == 0 {
        return Ok(());
    }
    let ready = loop {
        match poll(&mut fds, PollTimeout::ZERO) {
            Ok(ready) => break ready,
            Err(Errno::EINTR) => continue,
            Err(errno) => return Err(io::Error::from(errno)),
        }
    };
    if ready == 0 {
        return Ok(());
    }
    for (i, fd) in fds.iter().enumerate() {
        let readable = fd.revents().is_some_and(|flags| {
            flags.intersects(PollFlags::POLLIN | PollFlags::POLLHUP | PollFlags::POLLERR)
        });
        if readable {
            match which[i] {
                Slot::Out => readable_out = true,
                Slot::Err => readable_err = true,
                _ => {}
            }
        }
    }
    if readable_out {
        read_stream(out, stdout, stdout_bytes, window, true)?;
    }
    if readable_err {
        read_stream(err, stderr, stderr_bytes, window, true)?;
    }
    Ok(())
}

fn read_stream(
    source: &mut Option<impl Read>,
    sink: &mut (dyn Write + Send),
    total: &mut u64,
    window: &mut [u8; WINDOW],
    drain_all: bool,
) -> io::Result<()> {
    let Some(reader) = source.as_mut() else {
        return Ok(());
    };
    loop {
        match reader.read(window) {
            Ok(0) => {
                *source = None;
                return Ok(());
            }
            Ok(n) => {
                sink.write_all(&window[..n])?;
                *total = total.saturating_add(n as u64);
                if !drain_all {
                    return Ok(());
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
            Err(error) => return Err(error),
        }
    }
}

fn write_step(input: &mut Option<Input>, bytes: &[u8], pos: &mut usize, flags: PollFlags) {
    let Some(writer) = input.as_mut() else {
        return;
    };
    let end = (*pos + WINDOW).min(bytes.len());
    let closed = loop {
        match writer.write(&bytes[*pos..end]) {
            Ok(0) => break true,
            Ok(n) => {
                *pos += n;
                break *pos >= bytes.len();
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                break flags
                    .intersects(PollFlags::POLLERR | PollFlags::POLLHUP | PollFlags::POLLNVAL);
            }
            Err(_) => break true,
        }
    };
    if closed {
        close_input(input);
    }
}

fn close_input(input: &mut Option<Input>) {
    if let Some(stream) = input.take() {
        #[cfg(target_os = "linux")]
        if let Input::Socket(socket) = stream {
            let _ = socket.shutdown(Shutdown::Write);
            return;
        }
        drop(stream);
    }
}

pub(crate) fn set_nonblocking(fd: BorrowedFd<'_>) -> io::Result<()> {
    let bits = fcntl(fd, FcntlArg::F_GETFL).map_err(io::Error::from)?;
    let flags = OFlag::from_bits_truncate(bits) | OFlag::O_NONBLOCK;
    fcntl(fd, FcntlArg::F_SETFL(flags)).map_err(io::Error::from)?;
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn set_cloexec(fd: BorrowedFd<'_>) -> io::Result<()> {
    fcntl(fd, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC)).map_err(io::Error::from)?;
    Ok(())
}
