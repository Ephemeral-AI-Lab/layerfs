//! The process that serves a writeback mount is killed while its drain waits
//! for a write-out. The drain's thread sleeps in the kernel then, on the
//! process's own mount, until the write-out is answered or the connection
//! ends. The process's end must end the connection: else that thread waits for
//! workers that are gone, the process never ends, and neither does any program
//! that waits on the mount.
//!
//! The server is this test in a process of its own, and this process is the
//! writer. The reply to the first write-out is held (`support/gate/reply.rs`),
//! so a drain that waits for it sleeps until the kill. The kernel may start that
//! write-out itself, before the drain, so the server also waits until one of its
//! threads is in an `fsync` of a file of the mount. A server that does not end
//! is freed by a forced unmount of its one mount. Everything it made lies in
//! one folder, which this process removes once the mount is gone and before it
//! judges.
#![cfg(target_os = "linux")]
use crate::{
    mounted::Serial,
    reply_gate::{hold_next, WRITE},
    rig::{root, Rig},
};
use layerfs_protocol::daemon::{CommitControl, Request};
use nix::mount::{umount2, MntFlags};
use std::{
    fs::{self, File},
    io::{BufRead, BufReader, Write},
    os::unix::fs::FileExt,
    path::Path,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

/// Set in the server's process.
const SERVES: &str = "LAYERFS_TEST_SERVES";
/// A killed process ends in milliseconds; this only bounds one that does not.
const END: Duration = Duration::from_secs(10);

/// Mounts, says where, and drains when it is told to.
fn serve() {
    let rig = Rig::built("wb-killed", |source| {
        fs::write(source.join("a"), b"a").unwrap();
    });
    let ready = rig.mount_writeback(1);
    let hold = hold_next(WRITE);
    println!("\nmounted {}", root(&ready).display());
    std::io::stdin().read_line(&mut String::new()).unwrap();
    let (service, token) = (rig.harness.service.clone(), ready.token);
    thread::spawn(move || {
        service.execute_control(&Request::Commit(
            CommitControl {
                caller: None,
                token,
                force: false,
                message: None,
                expected: None,
            },
            None,
        ))
    });
    assert!(hold.held(), "a write-out is held");
    syncs_below(root(&ready));
    println!("\ndraining");
    thread::sleep(Duration::from_secs(60));
}
/// Returns once a thread of this process is in an `fsync` of a file below
/// `mount`. That is the drain, and it cannot return: the reply to the file's
/// write-out is held already.
fn syncs_below(mount: &Path) {
    let syncs = |task: &Path| {
        // "<call> <argument in hex> ...", or "running". The descriptor is one
        // of that thread's own table.
        let call = fs::read_to_string(task.join("syscall")).ok()?;
        let mut words = call.split_whitespace();
        let fsync = words.next()? == nix::libc::SYS_fsync.to_string();
        let file = u32::from_str_radix(words.next()?.strip_prefix("0x")?, 16).ok()?;
        let name = fs::read_link(task.join(format!("fd/{file}"))).ok()?;
        (fsync && name.starts_with(mount)).then_some(())
    };
    let deadline = Instant::now() + END;
    while Instant::now() < deadline {
        let mut tasks = fs::read_dir("/proc/self/task").unwrap().flatten();
        if tasks.any(|task| syncs(&task.path()).is_some()) {
            // From the call's start to its sleep.
            return thread::sleep(Duration::from_millis(100));
        }
        thread::sleep(Duration::from_millis(5));
    }
    panic!("no thread of the server syncs a file of its mount");
}
/// What follows `word` on the next line that starts with it.
fn said(lines: &mut impl Iterator<Item = std::io::Result<String>>, word: &str) -> String {
    lines
        .map(|line| line.expect("the server's output"))
        .find_map(|line| line.strip_prefix(word).map(|rest| rest.trim().to_owned()))
        .unwrap_or_else(|| panic!("the server ended before it said {word:?}"))
}
fn ends(server: &mut Child) -> bool {
    let deadline = Instant::now() + END;
    while Instant::now() < deadline {
        if server.try_wait().unwrap().is_some() {
            return true;
        }
        thread::sleep(Duration::from_millis(5));
    }
    false
}

#[test]
fn a_server_killed_in_its_drain_ends_with_its_mount() {
    if std::env::var_os(SERVES).is_some() {
        return serve();
    }
    let _serial = Serial::take();
    let folder = std::env::temp_dir().join(format!("layerfs-killed-{}", std::process::id()));
    fs::create_dir(&folder).unwrap();
    let mut server = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "--nocapture"])
        .arg("killed::a_server_killed_in_its_drain_ends_with_its_mount")
        .env(SERVES, "1")
        .env("TMPDIR", &folder)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(server.stdout.take().unwrap()).lines();
    let mount = said(&mut lines, "mounted ");
    let mount = Path::new(&mount);
    let open = File::create(mount.join("dirty")).unwrap();
    open.write_all_at(&[7; 65536], 0).unwrap();
    server.stdin.as_mut().unwrap().write_all(b"\n").unwrap();
    said(&mut lines, "draining");

    server.kill().unwrap();
    let ended = ends(&mut server);
    if !ended {
        umount2(mount, MntFlags::MNT_FORCE).ok();
        assert!(ends(&mut server), "a forced unmount ends it");
    }
    // The connection ended with the process, so a name the kernel has not
    // cached is answered at once, with an error.
    let gone = fs::metadata(mount.join("never looked up")).map(|_| ());
    drop(open);
    umount2(mount, MntFlags::MNT_DETACH).unwrap();
    fs::remove_dir_all(&folder).unwrap();
    assert!(ended, "the killed server was still there after {END:?}");
    let gone = gone.expect_err("nothing serves the mount");
    assert_eq!(gone.raw_os_error(), Some(nix::libc::ENOTCONN));
}
