//! The unprivileged mount route (host mode): the setuid `fusermount3` helper
//! mounts and unmounts for an ordinary user.
//!
//! Mount follows libfuse's `_FUSE_COMMFD` protocol: one end of a socket
//! pair is the helper's standard input and `_FUSE_COMMFD=0` names it; the
//! helper opens `/dev/fuse`, mounts and sends the device back as one
//! `SCM_RIGHTS` message, then exits. The descriptor is received as an
//! `OwnedFd` through rustix, so no unsafe code is needed. fuser's own
//! `Session::new` mounts too, but it first tries mount(2) and falls back to
//! the helper on `EPERM`, and it unmounts when the session drops; this
//! crate keeps one mount attempt and its explicit detach.
//!
//! Every helper run is bounded: its answer and exit within [`HELPER_WAIT`];
//! past it the helper is killed and its exit awaited for [`REAP_WAIT`].
use nix::errno::Errno;
use rustix::net::{RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags};
use std::{
    io::{self, IoSliceMut, Read},
    mem::MaybeUninit,
    os::{fd::OwnedFd, unix::net::UnixStream},
    path::Path,
    process::{Child, Command, ExitStatus, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

/// The helper, found on `PATH` (libfuse 3 installs it setuid root).
pub const HELPER: &str = "fusermount3";
/// How long one helper run may take to answer and exit. A local mount
/// takes milliseconds; past this the helper is killed.
pub const HELPER_WAIT: Duration = Duration::from_secs(10);
/// How long a killed helper's exit is awaited.
pub const REAP_WAIT: Duration = Duration::from_secs(5);
const COMMFD: &str = "_FUSE_COMMFD";
/// Helper output kept for a refusal's text.
const OUTPUT: usize = 4096;
const PAUSE: Duration = Duration::from_millis(5);

/// A helper mount that answered no device.
#[derive(Debug)]
pub(crate) struct Refused {
    pub cause: io::Error,
    /// False when a mount may remain at the target: the helper outlived
    /// its kill, the mount table could not be read, or the one detach of a
    /// mount found there failed. True when nothing of this run is left.
    pub settled: bool,
}

/// One helper mount of `target` with `options`; the answer is the mounted
/// connection's device. Without one, the mount table is read for this
/// product's mount at `target` (the helper may have mounted before its
/// answer was lost) and a mount found there gets one bounded detach; the
/// refusal says what was found and done. One attempt; nothing is retried.
pub(crate) fn mount(target: &Path, options: &str) -> Result<OwnedFd, Refused> {
    let refused = |cause: io::Error| Refused {
        cause,
        settled: true,
    };
    let (ours, theirs) = UnixStream::pair().map_err(refused)?;
    ours.set_read_timeout(Some(HELPER_WAIT)).map_err(refused)?;
    let mut child = Command::new(HELPER)
        .arg("-o")
        .arg(options)
        .arg("--")
        .arg(target)
        .env(COMMFD, "0")
        .stdin(Stdio::from(OwnedFd::from(theirs)))
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| refused(io::Error::new(error.kind(), format!("{HELPER}: {error}"))))?;
    let started = Instant::now();
    let words = words(&mut child);
    let received = receive(&ours);
    drop(ours);
    let ended = finish(&mut child, started + HELPER_WAIT);
    let said = said(&words, &ended);
    let answer = match received {
        // The device is sent only after the mount succeeded.
        Ok(Some(device)) => return Ok(device),
        Ok(None) => format!("{HELPER} sent no device ({said})"),
        Err(error) => format!("{HELPER} answer unread: {error} ({said})"),
    };
    // A helper whose exit was seen can mount nothing more.
    let reaped = ended.as_ref().map_or_else(|(_, reaped)| *reaped, |_| true);
    let (left, settled) = match crate::mount::mounted_at(target) {
        Ok(None) => ("nothing mounted at the target".to_owned(), reaped),
        Err(error) => (format!("mount table unreadable: {error}"), false),
        Ok(Some(entry)) if !crate::mount::ours(&entry) => (
            "the mount at the target is not this product's; left alone".to_owned(),
            reaped,
        ),
        Ok(Some(_)) => match unmount(target) {
            Ok(()) => ("the mount it left was detached".to_owned(), reaped),
            Err(errno) => (format!("the mount it left remains: detach {errno}"), false),
        },
    };
    Err(Refused {
        cause: io::Error::other(format!("{answer}; {left}")),
        settled,
    })
}

/// The one message: a byte and at most one descriptor. End of stream (the
/// helper failed) is `None`; no answer within [`HELPER_WAIT`] is an error.
/// An interrupted wait is waited again: no message was consumed.
fn receive(socket: &UnixStream) -> io::Result<Option<OwnedFd>> {
    let mut byte = [0u8; 1];
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = RecvAncillaryBuffer::new(&mut space);
    let message = loop {
        let mut iov = [IoSliceMut::new(&mut byte)];
        match rustix::net::recvmsg(socket, &mut iov, &mut control, RecvFlags::CMSG_CLOEXEC) {
            Ok(message) => break message,
            Err(rustix::io::Errno::INTR) => continue,
            Err(rustix::io::Errno::AGAIN) => {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("no answer in {HELPER_WAIT:?}"),
                ))
            }
            Err(errno) => return Err(errno.into()),
        }
    };
    if message.bytes == 0 {
        return Ok(None);
    }
    let mut device = None;
    for received in control.drain() {
        if let RecvAncillaryMessage::ScmRights(mut fds) = received {
            device = device.or_else(|| fds.next());
        }
    }
    device
        .map(Some)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "no descriptor in the answer"))
}

/// The helper's stderr, read to its end on a thread of its own so that a
/// full pipe cannot stop the helper and a stalled one cannot stop us.
fn words(child: &mut Child) -> mpsc::Receiver<Vec<u8>> {
    let (send, receive) = mpsc::sync_channel(1);
    if let Some(stderr) = child.stderr.take() {
        let _ = thread::Builder::new()
            .name("layerfs-fusermount".into())
            .spawn(move || {
                let mut words = Vec::new();
                let _ = stderr.take(OUTPUT as u64).read_to_end(&mut words);
                let _ = send.send(words);
            });
    }
    receive
}
/// What the helper said and how it ended; its words are awaited briefly
/// once it exited, never while it may still run.
fn said(words: &mpsc::Receiver<Vec<u8>>, ended: &Result<ExitStatus, (String, bool)>) -> String {
    match ended {
        Ok(status) => {
            let words = words.recv_timeout(Duration::from_millis(500));
            let text = words.map(|words| String::from_utf8_lossy(&words).trim().to_owned());
            format!("helper {status}: {}", text.unwrap_or_default())
        }
        Err((detail, _)) => format!("helper {detail}"),
    }
}
/// The helper's exit by `deadline`; past it one kill and a [`REAP_WAIT`]
/// for its exit. Otherwise an error says how it ended, and whether its exit
/// was seen (it can act no more).
fn finish(child: &mut Child, deadline: Instant) -> Result<ExitStatus, (String, bool)> {
    let waited = |child: &mut Child, until: Instant| loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) if Instant::now() < until => thread::sleep(PAUSE),
            Ok(None) => break Err(None),
            Err(error) => break Err(Some(error)),
        }
    };
    match waited(child, deadline) {
        Ok(status) => Ok(status),
        Err(Some(error)) => Err((format!("wait failed: {error}"), false)),
        Err(None) => {
            let kill = child.kill();
            match waited(child, Instant::now() + REAP_WAIT) {
                Ok(status) => Err((
                    format!(
                        "did not finish in {HELPER_WAIT:?}; killed ({kill:?}), reaped ({status})"
                    ),
                    true,
                )),
                Err(_) => Err((
                    format!(
                        "did not finish in {HELPER_WAIT:?}; killed ({kill:?}), exit not seen in \
                         {REAP_WAIT:?}: it may still act"
                    ),
                    false,
                )),
            }
        }
    }
}

/// One plain `fusermount3 -u`, bounded as every helper run.
/// The helper reports the kernel's answer in words; they are mapped back
/// to the errno they describe so `EBUSY` stays the reversible answer.
/// Unrecognised words are `EIO` and a helper past its deadline
/// `ETIMEDOUT`, with the helper's text on stderr of the daemon.
pub(crate) fn unmount(target: &Path) -> Result<(), Errno> {
    unmount_with(target, "-u")
}

/// One lazy `fusermount3 -uz` for forced teardown, bounded as every helper
/// run. Single attempt; never retried.
pub(crate) fn unmount_lazy(target: &Path) -> Result<(), Errno> {
    unmount_with(target, "-uz")
}

fn unmount_with(target: &Path, flag: &str) -> Result<(), Errno> {
    let mut child = Command::new(HELPER)
        .arg(flag)
        .arg("--")
        .arg(target)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| Errno::from_raw(error.raw_os_error().unwrap_or(Errno::EIO as i32)))?;
    let words = words(&mut child);
    let ended = finish(&mut child, Instant::now() + HELPER_WAIT);
    if matches!(ended, Ok(status) if status.success()) {
        return Ok(());
    }
    let said = said(&words, &ended);
    let known = [
        Errno::EBUSY,
        Errno::EINVAL,
        Errno::EPERM,
        Errno::EACCES,
        Errno::ENOENT,
        Errno::ENOTCONN,
        Errno::ENOTDIR,
    ];
    match known.into_iter().find(|errno| said.contains(errno.desc())) {
        Some(errno) if ended.is_ok() => Err(errno),
        _ => {
            eprintln!("LAYERFS_FUSERMOUNT_UNMOUNT {said}");
            Err(if ended.is_ok() {
                Errno::EIO
            } else {
                Errno::ETIMEDOUT
            })
        }
    }
}
