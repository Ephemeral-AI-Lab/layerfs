//! F-046: a process forked by another thread of the test process copies the
//! whole descriptor table. Under single-path `abort + lazy detach` (#1774),
//! a close-on-exec mount descriptor held between fork and exec does not block
//! terminal unmount: detach succeeds immediately while the child still holds
//! the copied fd, and the child exits cleanly once released.
#![cfg(target_os = "linux")]
use crate::mounted::{mount_entry, until};
use crate::mutating;
use layerfs_daemon::workspace::Failure;
use layerfs_protocol::daemon::{AbortDisposition, ControlCode, DetachDisposition, Reply, Request};
use mutating::{harness, quiet};
use nix::libc;
use std::{
    fs::{self, File},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::process::CommandExt,
    },
    path::Path,
    process::{Command, Stdio},
};

fn pipe() -> (OwnedFd, OwnedFd) {
    let mut ends = [0 as RawFd; 2];
    assert_eq!(
        unsafe { libc::pipe2(ends.as_mut_ptr(), libc::O_CLOEXEC) },
        0
    );
    unsafe { (OwnedFd::from_raw_fd(ends[0]), OwnedFd::from_raw_fd(ends[1])) }
}
/// One bounded read of the forked child's pid; the child writes it from
/// between fork and exec.
fn forked_pid(from: &OwnedFd) -> libc::pid_t {
    let mut poll = libc::pollfd {
        fd: from.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    assert_eq!(
        unsafe { libc::poll(&mut poll, 1, 10_000) },
        1,
        "fork signal"
    );
    let mut pid = [0u8; 4];
    let read = unsafe { libc::read(from.as_raw_fd(), pid.as_mut_ptr().cast(), 4) };
    assert_eq!(read, 4);
    libc::pid_t::from_ne_bytes(pid)
}
/// Paths the process's descriptors name, as the kernel reports them.
fn descriptors(pid: libc::pid_t) -> Vec<String> {
    fs::read_dir(format!("/proc/{pid}/fd"))
        .unwrap()
        .filter_map(|entry| fs::read_link(entry.ok()?.path()).ok())
        .map(|target| target.display().to_string())
        .collect()
}

#[test]
fn a_descriptor_copied_by_another_threads_fork_does_not_block_detach() {
    let (f, h) = harness("-f046");
    let ready = h.mount(3);
    let root = Path::new(&ready.directory);
    let path = root.join("held");
    fs::write(&path, b"held").unwrap();
    let (signal_read, signal_write) = pipe();
    let (release_read, release_write) = pipe();
    let (signal, release, release_copy) = (
        signal_write.as_raw_fd(),
        release_read.as_raw_fd(),
        release_write.as_raw_fd(),
    );

    // This thread holds a mount file for a moment, as `fs::read` or a
    // tree walk does. Another thread forks meanwhile: an ordinary spawn whose
    // child, like every child between fork and exec, holds the copied table.
    let file = File::open(&path).unwrap();
    let spawner = std::thread::spawn(move || {
        let mut command = Command::new("true");
        command.stdin(Stdio::null());
        // Only async-signal-safe calls. The child drops its copy of the
        // release write end, reports its pid, and waits for the release
        // (or end of file, should the test thread unwind).
        unsafe {
            command.pre_exec(move || {
                libc::close(release_copy);
                let pid = libc::getpid().to_ne_bytes();
                libc::write(signal, pid.as_ptr().cast(), 4);
                let mut byte = 0u8;
                libc::read(release, (&mut byte as *mut u8).cast(), 1);
                Ok(())
            });
        }
        command.spawn().unwrap().wait().unwrap()
    });
    let child = forked_pid(&signal_read);
    drop(file);
    let held = path.display().to_string();
    let copies = descriptors(child);
    assert!(copies.contains(&held), "child {child} holds {copies:?}");
    quiet(&h, ready.token);

    // Under #1774 single-path abort + lazy detach, the forked child's copied
    // descriptor does not block unmount: detach succeeds immediately without
    // returning `Failure::Retained` or `DetachDisposition::Busy`.
    let done = h.try_unmount(ready.token).unwrap_or_else(|error| {
        panic!("copied fork descriptor must not block lazy detach: {error:?}")
    });
    let Reply::ForceUnmounted(closed) = &done.reply else {
        panic!("expected ForceUnmounted reply, got {:?}", done.reply);
    };
    assert_eq!(closed.token, ready.token);
    assert_eq!(closed.outcome.facts.abort, AbortDisposition::Written);
    assert_eq!(closed.outcome.facts.detach, DetachDisposition::Detached);
    assert!(
        mount_entry(&ready.directory).is_none(),
        "mount row survived lazy detach"
    );
    until("retired token leaves registry", || {
        matches!(
            h.service.execute_control(&Request::Status(ready.token)),
            Err(Failure::Rejected(ControlCode::Missing, _))
        )
    });
    // Release the forked child so its exec closes the copy and it exits cleanly.
    drop(release_write);
    assert!(spawner.join().unwrap().success());
    assert!(!Path::new(&ready.directory).exists());
    h.stop();
    f.cleanup();
}
