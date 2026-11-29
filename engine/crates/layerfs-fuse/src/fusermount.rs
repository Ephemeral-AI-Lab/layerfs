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
use nix::errno::Errno;
use rustix::net::{RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags};
use std::{
    io::{self, IoSliceMut, Read},
    mem::MaybeUninit,
    os::{fd::OwnedFd, unix::net::UnixStream},
    path::Path,
    process::{Command, Stdio},
};

/// The helper, found on `PATH` (libfuse 3 installs it setuid root).
pub const HELPER: &str = "fusermount3";
const COMMFD: &str = "_FUSE_COMMFD";
/// Helper output kept for a refusal's text.
const OUTPUT: usize = 4096;

/// One helper mount of `target` with `options`. The answer is the mounted
/// connection's device, or the helper's own words when it sent none (it
/// mounted nothing then). One attempt; nothing is retried.
pub(crate) fn mount(target: &Path, options: &str) -> io::Result<OwnedFd> {
    let (ours, theirs) = UnixStream::pair()?;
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
        .map_err(|error| io::Error::new(error.kind(), format!("{HELPER}: {error}")))?;
    let received = receive(&ours);
    drop(ours);
    // The helper exits once it sent the device or gave up; its stderr is
    // read to its end first, so a full pipe cannot stop it.
    let mut words = Vec::new();
    if let Some(stderr) = child.stderr.take() {
        let _ = stderr.take(OUTPUT as u64).read_to_end(&mut words);
    }
    let status = child.wait()?;
    match received {
        // The device is sent only after the mount succeeded.
        Ok(Some(device)) => Ok(device),
        Ok(None) => Err(io::Error::other(format!(
            "{HELPER} mounted nothing ({status}): {}",
            String::from_utf8_lossy(&words).trim()
        ))),
        Err(error) => Err(io::Error::new(
            error.kind(),
            format!(
                "{HELPER} answer unread: {error}; helper ({status}): {}",
                String::from_utf8_lossy(&words).trim()
            ),
        )),
    }
}

/// The one message: a byte and at most one descriptor. End of stream (the
/// helper failed) is `None`. An interrupted wait is waited again: no
/// message was consumed.
fn receive(socket: &UnixStream) -> io::Result<Option<OwnedFd>> {
    let mut byte = [0u8; 1];
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = RecvAncillaryBuffer::new(&mut space);
    let message = loop {
        let mut iov = [IoSliceMut::new(&mut byte)];
        match rustix::net::recvmsg(socket, &mut iov, &mut control, RecvFlags::CMSG_CLOEXEC) {
            Ok(message) => break message,
            Err(rustix::io::Errno::INTR) => continue,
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

/// One plain `fusermount3 -u` (never `-z`). The helper reports the
/// kernel's answer in words; they are mapped back to the errno they
/// describe so `EBUSY` stays the reversible answer. Unrecognised words are
/// `EIO`, with the helper's text on stderr of the daemon.
pub(crate) fn unmount(target: &Path) -> Result<(), Errno> {
    let output = Command::new(HELPER)
        .arg("-u")
        .arg("--")
        .arg(target)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|error| Errno::from_raw(error.raw_os_error().unwrap_or(Errno::EIO as i32)))?;
    if output.status.success() {
        return Ok(());
    }
    let words = String::from_utf8_lossy(&output.stderr[..output.stderr.len().min(OUTPUT)]);
    let known = [
        Errno::EBUSY,
        Errno::EINVAL,
        Errno::EPERM,
        Errno::EACCES,
        Errno::ENOENT,
        Errno::ENOTCONN,
        Errno::ENOTDIR,
    ];
    match known.into_iter().find(|errno| words.contains(errno.desc())) {
        Some(errno) => Err(errno),
        None => {
            eprintln!("LAYERFS_FUSERMOUNT_UNMOUNT {}", words.trim());
            Err(Errno::EIO)
        }
    }
}
