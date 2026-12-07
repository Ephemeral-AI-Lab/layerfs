//! An ordinary command's streams, copied to the caller's sinks as they
//! arrive, and its standard input fed without blocking the answer once the
//! root process exits. Both local backends share [`Waiter`]: stdout and
//! stderr are drained until EOF while the root runs and for up to
//! [`POST_EXIT_DRAIN`] after it exits; stdin feeding stops immediately when
//! the root exits. The waiter is admitted before the command is launched.
use nix::errno::Errno;
#[cfg(not(target_os = "linux"))]
use nix::fcntl::FdFlag;
use nix::fcntl::{fcntl, FcntlArg, OFlag};
use nix::poll::{poll, PollFd, PollFlags, PollTimeout};
use std::io::{self, Read, Write};
#[cfg(target_os = "linux")]
use std::net::Shutdown;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
#[cfg(target_os = "linux")]
use std::os::unix::net::UnixStream;
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, ExitStatus};
use std::sync::mpsc;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

/// Fixed time limit for draining stdout and stderr after the command's root
/// process exits. Output written after this limit is not returned.
pub const POST_EXIT_DRAIN: Duration = Duration::from_millis(200);

/// One read/write window for stream copying and stdin feeding.
const WINDOW: usize = 8192;

/// Where a command's standard input is written: its stdin pipe, or (on
/// `namespaces` with a command cgroup) the helper's socket pair.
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

/// The outcome of [`Waiter::drive`].
pub(crate) struct Driven {
    pub(crate) status: ExitStatus,
    pub(crate) stdout_bytes: u64,
    pub(crate) stderr_bytes: u64,
    pub(crate) output_held: bool,
}

#[derive(Clone, Copy)]
enum Slot {
    Wake,
    Out,
    Err,
    In,
}

/// The `layerfs-exec-wait` thread and the wake pipe, admitted while nothing
/// is launched: a thread the OS refuses is an error then, with no command to
/// clean up. The thread waits on a one-shot channel for the launched child,
/// so it never outlives a launch that failed or was not handed to it.
pub(crate) struct Waiter {
    child: Option<mpsc::Sender<(Child, OwnedFd)>>,
    wake: Option<(OwnedFd, OwnedFd)>,
    thread: Option<std::thread::JoinHandle<io::Result<ExitStatus>>>,
    exited_at: Arc<OnceLock<Instant>>,
}

impl Waiter {
    /// The wake pipe and the waiter, before the command or helper starts.
    pub(crate) fn admit() -> io::Result<Self> {
        let (wake_read, wake_write) = wake_pipe()?;
        set_nonblocking(wake_read.as_fd())?;
        let (child, handed) = mpsc::channel::<(Child, OwnedFd)>();
        let exited_at = Arc::new(OnceLock::new());
        let seen = Arc::clone(&exited_at);
        let thread = std::thread::Builder::new()
            .name("layerfs-exec-wait".into())
            .spawn(move || {
                let (mut child, wake_write) = handed
                    .recv()
                    .map_err(|_| io::Error::other("exec waiter was not handed its command"))?;
                let status = child.wait();
                let _ = seen.set(Instant::now());
                // Writing one byte wakes poll() via POLLIN even if another
                // concurrent spawn inherited the write end before FD_CLOEXEC;
                // dropping wake_write then closes it.
                while matches!(nix::unistd::write(&wake_write, &[1]), Err(Errno::EINTR)) {}
                drop(wake_write);
                status
            })?;
        Ok(Self {
            child: Some(child),
            wake: Some((wake_read, wake_write)),
            thread: Some(thread),
            exited_at,
        })
    }

    /// This end of the launched command's pipes, non-blocking: the wake
    /// pipe is already, the command's own exist only once it started.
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

    /// Hands `child` to the waiter and drives its stdin, stdout and stderr
    /// until `child` exits and its output either reaches EOF or hits
    /// [`POST_EXIT_DRAIN`].
    ///
    /// A sink failure closes all pipes, still waits for `child` to exit, and
    /// returns the sink's error. Stdin stops as soon as `child` exits and never
    /// blocks the answer.
    pub(crate) fn drive(
        mut self,
        mut child: Child,
        mut input: Option<Input>,
        stdin_bytes: Option<&[u8]>,
        stdout: &mut (dyn Write + Send),
        stderr: &mut (dyn Write + Send),
    ) -> io::Result<Driven> {
        let stdin_bytes = stdin_bytes.filter(|bytes| !bytes.is_empty());
        if stdin_bytes.is_none() {
            close_input(&mut input);
        }
        let (mut out, mut err) = (child.stdout.take(), child.stderr.take());
        let (wake_read, wake_write) = self.wake.take().expect("admitted");
        self.child
            .take()
            .expect("admitted")
            .send((child, wake_write))
            .map_err(|_| io::Error::other("exec waiter ended before its command came"))?;

        let mut wake = Some(wake_read);
        let mut stdin_pos = 0usize;
        let mut stdout_bytes = 0u64;
        let mut stderr_bytes = 0u64;
        let mut drain_deadline: Option<Instant> = None;
        let mut sink_error: Option<io::Error> = None;
        let mut window = [0u8; WINDOW];

        loop {
            if wake.is_none() && out.is_none() && err.is_none() {
                break;
            }
            let timeout = match drain_deadline {
                None => PollTimeout::NONE,
                Some(deadline) => {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        if let Err(error) = drain_closed(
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
            let mut tags = [Slot::Wake; 4];
            let mut count = 0usize;
            if let Some(ref fd) = wake {
                fds.push(PollFd::new(fd.as_fd(), PollFlags::POLLIN));
                tags[count] = Slot::Wake;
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
                    Slot::Wake => {
                        wake = None;
                        close_input(&mut input);
                        if drain_deadline.is_none() {
                            let exited = self.exited_at.get().copied().unwrap_or_else(Instant::now);
                            let deadline = exited + POST_EXIT_DRAIN;
                            drain_deadline = Some(deadline);
                            if Instant::now() >= deadline {
                                break;
                            }
                        }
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
        drop(wake);

        let status = self
            .thread
            .take()
            .expect("admitted")
            .join()
            .unwrap_or_else(|_| Err(io::Error::other("exec waiter panicked")));
        if let Some(error) = sink_error {
            return Err(error);
        }
        Ok(Driven {
            status: status?,
            stdout_bytes,
            stderr_bytes,
            output_held,
        })
    }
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

fn wake_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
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

/// Drains streams whose write ends already closed (`POLLHUP`) at deadline
/// so buffered output from the exited command is never truncated or marked
/// `output_held` behind a slow sink.
fn drain_closed(
    out: &mut Option<ChildStdout>,
    stdout: &mut (dyn Write + Send),
    stdout_bytes: &mut u64,
    err: &mut Option<ChildStderr>,
    stderr: &mut (dyn Write + Send),
    stderr_bytes: &mut u64,
    window: &mut [u8; WINDOW],
) -> io::Result<()> {
    let mut closed_out = false;
    let mut closed_err = false;
    loop {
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
        match poll(&mut fds, PollTimeout::ZERO) {
            Ok(0) => return Ok(()),
            Ok(_) => {
                for (i, fd) in fds.iter().enumerate() {
                    if fd
                        .revents()
                        .is_some_and(|flags| flags.contains(PollFlags::POLLHUP))
                    {
                        match which[i] {
                            Slot::Out => closed_out = true,
                            Slot::Err => closed_err = true,
                            _ => {}
                        }
                    }
                }
                break;
            }
            Err(Errno::EINTR) => continue,
            Err(errno) => return Err(io::Error::from(errno)),
        }
    }
    if closed_out {
        read_stream(out, stdout, stdout_bytes, window, true)?;
    }
    if closed_err {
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

fn set_nonblocking(fd: BorrowedFd<'_>) -> io::Result<()> {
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
