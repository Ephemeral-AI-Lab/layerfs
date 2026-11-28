//! The drain names each file open for writing by a current path. Attacks:
//! shared mappings outliving their descriptor, close racing the drain,
//! hard links (also with the first base name removed), renames of the file
//! and of its directory, unlinks and recreates, and many open files.
use crate::{
    absent, bounded_commit, bytes_seeded, commit_ok, file, put, rig, rig::root, rw, same_bytes,
    PAGE,
};
use std::{
    fs,
    io::Write,
    time::{Duration, Instant},
};

/// Stores through a shared mapping whose descriptor is already closed, with
/// no `msync`: in the Commit while still mapped, and after `munmap` with no
/// `msync`. The mapping lives in a forked writer process, as an agent's
/// tool's would, never in the daemon's own process: there `munmap` runs
/// `fuse_vma_close` (a write-out and a `fuse_flush_times` SETATTR) under
/// that process's `mmap_lock`, while the receive worker serving it can
/// need the same lock to grow its heap (`mprotect`), a deadlock of the
/// rig alone. A stall of 15 s dumps every task's kernel stack.
#[test]
fn shared_mapping_outlives_descriptor() {
    let rig = rig::Rig::new("wbf-mmap");
    let ready = rig.mount_writeback(1);
    let mount = root(&ready);
    let path = mount.join("mapped.bin");
    let mut model = bytes_seeded(5, 4 * PAGE);
    {
        let handle = rw(&path);
        put(&handle, 0, &model);
    }
    let watch = stall::Watch::start();
    let first: &[(usize, &[u8])] = &[(PAGE + 3, b"mapped-store-one")];
    let second: &[(usize, &[u8])] = &[(4 * PAGE - 5, b"tail!"), (10, b"head")];
    let writer = stall::MappedWriter::spawn(&path, 4 * PAGE, first, second);
    writer.wait_stored(&watch);
    watch.step();
    model[PAGE + 3..PAGE + 19].copy_from_slice(b"mapped-store-one");
    let one = commit_ok(&rig, ready.token, "mapped, descriptor closed");
    same_bytes(file(&one, "mapped.bin"), &model, "store while mapped");
    watch.step();
    writer.go();
    model[4 * PAGE - 5..].copy_from_slice(b"tail!");
    model[10..14].copy_from_slice(b"head");
    writer.wait_exit(&watch);
    watch.step();
    let two = commit_ok(&rig, ready.token, "after munmap, no msync");
    same_bytes(file(&two, "mapped.bin"), &model, "store before munmap");
    watch.step();
    rig.harness.unmount(&ready);
    rig.finish();
}

/// Write, close, Commit at once, many times: RELEASE races the drain. Each
/// round truncates and rewrites with a different length, so a stale size
/// or a lost page shows.
#[test]
fn close_then_commit_many_rounds() {
    let rig = rig::Rig::new("wbf-close-race");
    let ready = rig.mount_writeback(1);
    let mount = root(&ready);
    let path = mount.join("race.bin");
    for round in 0..40u32 {
        let length =
            [1usize, 4095, 4096, 4097, 70_001, 300_000, 12][round as usize % 7] + round as usize;
        let content = bytes_seeded(round, length);
        {
            let mut handle = fs::File::create(&path).unwrap();
            handle.write_all(&content).unwrap();
        }
        let tree = commit_ok(&rig, ready.token, &format!("close race round {round}"));
        same_bytes(file(&tree, "race.bin"), &content, &format!("round {round}"));
    }
    rig.harness.unmount(&ready);
    rig.finish();
}

/// A base file with two names: written through one, committed, both names
/// show it. Then the first base name (the one a breadth-first walk of the
/// base finds first) is removed while the other descriptor stays open and
/// writes again: the file still has a current name, so the Commit must
/// hold the bytes under it.
#[test]
fn hard_link_names() {
    let rig = rig::Rig::new("wbf-hardlink");
    let ready = rig.mount_writeback(1);
    let mount = root(&ready);
    let alias = mount.join("docs/README-alias.md");
    let handle = rw(&alias);
    let mut model = b"# base\n".to_vec();
    put(&handle, 0, b"HARDLINK");
    model.splice(0..7, b"HARDLINK".iter().copied());
    let one = commit_ok(&rig, ready.token, "hard link written via alias");
    same_bytes(file(&one, "README.md"), &model, "README.md");
    same_bytes(file(&one, "docs/README-alias.md"), &model, "alias");
    same_bytes(
        &fs::read(mount.join("README.md")).unwrap(),
        &model,
        "mount view",
    );
    fs::remove_file(mount.join("README.md")).unwrap();
    put(&handle, 8, b"-after-unlink");
    model.extend_from_slice(b"-after-unlink");
    let two = bounded_commit(&rig, ready.token, "other name removed, alias open");
    match two {
        Ok(done) => {
            let tree = crate::tree_of(&rig, &done, "alias only");
            absent(&tree, "README.md");
            same_bytes(file(&tree, "docs/README-alias.md"), &model, "alias only");
        }
        Err(failure) => panic!(
            "Commit refused although the open file is named docs/README-alias.md: {failure:?}"
        ),
    }
    drop(handle);
    rig.harness.unmount(&ready);
    rig.finish();
}

/// The open file itself renamed between the write and the Commit: the
/// drain finds it under its new name.
#[test]
fn rename_open_file() {
    let rig = rig::Rig::new("wbf-rename-file");
    let ready = rig.mount_writeback(1);
    let mount = root(&ready);
    let handle = rw(&mount.join("src/main.rs"));
    put(&handle, 0, b"fn main() { renamed(); }\n");
    fs::rename(mount.join("src/main.rs"), mount.join("src/moved.rs")).unwrap();
    put(&handle, 25, b"// after rename\n");
    let tree = commit_ok(&rig, ready.token, "renamed open base file");
    absent(&tree, "src/main.rs");
    same_bytes(
        file(&tree, "src/moved.rs"),
        b"fn main() { renamed(); }\n// after rename\n",
        "renamed",
    );
    // A new file, then renamed twice.
    let fresh = rw(&mount.join("fresh.txt"));
    put(&fresh, 0, b"fresh bytes");
    fs::rename(mount.join("fresh.txt"), mount.join("docs/fresh2.txt")).unwrap();
    fs::rename(mount.join("docs/fresh2.txt"), mount.join("fresh3.txt")).unwrap();
    let tree = commit_ok(&rig, ready.token, "renamed open new file");
    same_bytes(
        file(&tree, "fresh3.txt"),
        b"fresh bytes",
        "renamed new file",
    );
    drop((handle, fresh));
    rig.harness.unmount(&ready);
    rig.finish();
}

/// The directory of an open base file renamed between the write and the
/// Commit. The file has a current name; the spec asks the drain to render
/// it. A refusal is accepted only as `Busy` naming a path, and the bytes
/// must reach the Commit after close.
#[test]
fn rename_directory_of_open_file() {
    let rig = rig::Rig::new("wbf-rename-dir");
    let ready = rig.mount_writeback(1);
    let mount = root(&ready);
    let handle = rw(&mount.join("src/deep/a/b/c/leaf.txt"));
    put(&handle, 0, b"LEAF-WRITTEN\n");
    fs::rename(mount.join("src/deep/a"), mount.join("src/deep/z")).unwrap();
    let first = bounded_commit(&rig, ready.token, "directory renamed, file open");
    let verdict = match first {
        Ok(done) => {
            let tree = crate::tree_of(&rig, &done, "dir rename");
            same_bytes(
                file(&tree, "src/deep/z/b/c/leaf.txt"),
                b"LEAF-WRITTEN\n",
                "leaf",
            );
            "committed".to_owned()
        }
        Err(failure) => {
            let text = format!("{failure:?}");
            assert!(text.contains("Busy") && text.contains("leaf.txt"), "{text}");
            format!("refused: {text}")
        }
    };
    println!("WB_FAULT rename_directory_of_open_file: {verdict}");
    drop(handle);
    let after = commit_ok(&rig, ready.token, "directory renamed, closed");
    same_bytes(
        file(&after, "src/deep/z/b/c/leaf.txt"),
        b"LEAF-WRITTEN\n",
        "leaf after close",
    );
    assert!(
        verdict == "committed",
        "a file with a current name blocked the Commit while open: {verdict}"
    );
    rig.harness.unmount(&ready);
    rig.finish();
}

/// Unlinked while open: a new file and a base file. Neither is committed and
/// the Commit is not refused.
#[test]
fn unlink_open_files() {
    let rig = rig::Rig::new("wbf-unlink");
    let ready = rig.mount_writeback(1);
    let mount = root(&ready);
    let fresh = rw(&mount.join("gone-new.bin"));
    put(&fresh, 0, &bytes_seeded(9, 3 * PAGE));
    fs::remove_file(mount.join("gone-new.bin")).unwrap();
    put(&fresh, 0, b"after unlink");
    let tree = commit_ok(&rig, ready.token, "unlinked open new file");
    absent(&tree, "gone-new.bin");
    let base = rw(&mount.join("docs/guide.md"));
    put(&base, 7, b"edited base");
    fs::remove_file(mount.join("docs/guide.md")).unwrap();
    put(&base, 100, b"after unlink");
    let tree = commit_ok(&rig, ready.token, "unlinked open base file");
    absent(&tree, "docs/guide.md");
    drop((fresh, base));
    rig.harness.unmount(&ready);
    rig.finish();
}

/// Unlinked while open and recreated under the same name: the new file is
/// committed, the old one's later writes are not.
#[test]
fn unlink_recreate_same_name() {
    let rig = rig::Rig::new("wbf-recreate");
    let ready = rig.mount_writeback(1);
    let mount = root(&ready);
    let old = rw(&mount.join("re.bin"));
    put(&old, 0, b"old file bytes");
    fs::remove_file(mount.join("re.bin")).unwrap();
    let new = rw(&mount.join("re.bin"));
    put(&new, 0, b"new");
    put(&old, 0, b"OLD AGAIN");
    let tree = commit_ok(&rig, ready.token, "recreated new file");
    same_bytes(file(&tree, "re.bin"), b"new", "recreated new file");
    // The same against a base file.
    let base_old = rw(&mount.join("src/lib.rs"));
    put(&base_old, 0, b"pub fn changed() {}\n");
    fs::remove_file(mount.join("src/lib.rs")).unwrap();
    let base_new = rw(&mount.join("src/lib.rs"));
    put(&base_new, 0, b"// recreated\n");
    put(&base_old, 0, b"pub fn later() {}\n");
    let tree = commit_ok(&rig, ready.token, "recreated base file");
    same_bytes(
        file(&tree, "src/lib.rs"),
        b"// recreated\n",
        "recreated base",
    );
    // The old inode keeps its other name.
    same_bytes(
        file(&tree, "src/lib-alias.rs"),
        // 18 bytes over the earlier 20: the last two stay.
        b"pub fn later() {}\n}\n",
        "alias of the old inode",
    );
    drop((old, new, base_old, base_new));
    rig.harness.unmount(&ready);
    rig.finish();
}

/// 500 files open for writing with unsynced bytes at Commit: the drain ends
/// in bounded time and every file is committed.
#[test]
fn many_open_writable_files() {
    let rig = rig::Rig::new("wbf-many-open");
    let ready = rig.mount_writeback(1);
    let mount = root(&ready);
    fs::create_dir(mount.join("many")).unwrap();
    let handles: Vec<_> = (0..500u32)
        .map(|n| {
            let handle = rw(&mount.join(format!("many/f{n:03}")));
            put(&handle, 0, &bytes_seeded(n, 100 + n as usize));
            handle
        })
        .collect();
    let started = Instant::now();
    let tree = commit_ok(&rig, ready.token, "500 open files");
    let took = started.elapsed();
    println!("WB_FAULT many_open: commit with 500 open files took {took:?}");
    assert!(took < Duration::from_secs(20), "drain took {took:?}");
    for n in 0..500u32 {
        same_bytes(
            file(&tree, &format!("many/f{n:03}")),
            &bytes_seeded(n, 100 + n as usize),
            &format!("f{n:03}"),
        );
    }
    drop(handles);
    rig.harness.unmount(&ready);
    rig.finish();
}

/// A forked writer process for the shared-mapping test, and the stall dump.
mod stall {
    use nix::libc;
    use std::{
        ffi::CString,
        fs,
        os::unix::ffi::OsStrExt,
        path::Path,
        sync::{
            atomic::{AtomicBool, AtomicU64, Ordering},
            Arc,
        },
        thread,
        time::{Duration, Instant},
    };

    /// How long a step may make no progress before the dump.
    const STALL: Duration = Duration::from_secs(15);
    /// How long the parent waits for the writer at each handshake.
    const WRITER_WAIT: Duration = Duration::from_secs(20);

    /// A thread that dumps every task's kernel stack once a step has made
    /// no progress for [`STALL`]. It ends on its own stop flag alone.
    pub struct Watch {
        step: Arc<AtomicU64>,
        stop: Arc<AtomicBool>,
    }
    impl Watch {
        pub fn start() -> Self {
            let step = Arc::new(AtomicU64::new(0));
            let stop = Arc::new(AtomicBool::new(false));
            let (seen, stopped) = (step.clone(), stop.clone());
            thread::spawn(move || {
                let (mut last, mut since, mut dumped) = (0, Instant::now(), false);
                while !stopped.load(Ordering::Relaxed) {
                    thread::sleep(Duration::from_millis(200));
                    let now = seen.load(Ordering::Relaxed);
                    if now != last {
                        (last, since, dumped) = (now, Instant::now(), false);
                    } else if !dumped && since.elapsed() >= STALL {
                        dumped = true;
                        dump(&format!("no progress for {STALL:?} after step {now}"));
                    }
                }
            });
            Self { step, stop }
        }
        pub fn step(&self) {
            self.step.fetch_add(1, Ordering::Relaxed);
        }
    }
    impl Drop for Watch {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
        }
    }

    /// Every task of every process this PID namespace shows: name, state,
    /// wait channel, system call and kernel stack.
    pub fn dump(why: &str) {
        let mut out = format!("WB_STALL_DUMP begin: {why}\n");
        let read = |path: &Path| {
            fs::read(path)
                .map(|bytes| String::from_utf8_lossy(&bytes).trim_end().to_owned())
                .unwrap_or_else(|error| format!("<{error}>"))
        };
        let mut pids: Vec<u32> = fs::read_dir("/proc")
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| entry.file_name().to_str()?.parse().ok())
            .collect();
        pids.sort_unstable();
        for pid in pids {
            let process = Path::new("/proc").join(pid.to_string());
            // `comm`, not `cmdline`: reading a process's memory takes its
            // `mmap_lock`, which a stalled `munmap` may hold.
            out.push_str(&format!("== pid {pid} {}\n", read(&process.join("comm"))));
            let mut tasks: Vec<u32> = fs::read_dir(process.join("task"))
                .into_iter()
                .flatten()
                .flatten()
                .filter_map(|entry| entry.file_name().to_str()?.parse().ok())
                .collect();
            tasks.sort_unstable();
            for tid in tasks {
                let task = process.join("task").join(tid.to_string());
                let stat = read(&task.join("stat"));
                let state = stat
                    .rsplit_once(") ")
                    .and_then(|(_, rest)| rest.split(' ').next())
                    .unwrap_or("?")
                    .to_owned();
                out.push_str(&format!(
                    "-- tid {tid} comm={} state={state} wchan={} syscall={}\n{}\n",
                    read(&task.join("comm")),
                    read(&task.join("wchan")),
                    read(&task.join("syscall")),
                    read(&task.join("stack")),
                ));
            }
        }
        out.push_str("WB_STALL_DUMP end\n");
        eprint!("{out}");
    }

    /// A child process that maps the file shared, closes its descriptor,
    /// stores `first`, reports, waits for the parent's go, stores `second`,
    /// unmaps with no `msync` and exits. The child calls only
    /// async-signal-safe functions: everything it reads is prepared before
    /// the fork.
    pub struct MappedWriter {
        pid: libc::pid_t,
        /// The child's reports: 1 after `first`.
        reports: libc::c_int,
        /// The parent's go.
        go: libc::c_int,
        reaped: std::cell::Cell<bool>,
    }
    impl MappedWriter {
        pub fn spawn(
            path: &Path,
            length: usize,
            first: &[(usize, &[u8])],
            second: &[(usize, &[u8])],
        ) -> Self {
            for (offset, bytes) in first.iter().chain(second) {
                assert!(offset + bytes.len() <= length);
            }
            let path = CString::new(path.as_os_str().as_bytes()).unwrap();
            let (reports, report) = pipe();
            let (wait_go, go) = pipe();
            let pid = unsafe { libc::fork() };
            assert!(pid >= 0, "fork: {}", std::io::Error::last_os_error());
            if pid == 0 {
                unsafe {
                    libc::close(reports);
                    libc::close(go);
                    child(&path, length, first, second, report, wait_go)
                }
            }
            unsafe {
                libc::close(report);
                libc::close(wait_go);
            }
            Self {
                pid,
                reports,
                go,
                reaped: std::cell::Cell::new(false),
            }
        }
        /// Waits for the child's report that `first` is stored.
        pub fn wait_stored(&self, watch: &Watch) {
            let mut fd = libc::pollfd {
                fd: self.reports,
                events: libc::POLLIN,
                revents: 0,
            };
            let ready = unsafe { libc::poll(&mut fd, 1, WRITER_WAIT.as_millis() as libc::c_int) };
            let mut byte = 0u8;
            let read = (ready == 1)
                .then(|| unsafe { libc::read(self.reports, (&mut byte as *mut u8).cast(), 1) });
            if read != Some(1) || byte != 1 {
                self.fail(
                    watch,
                    &format!(
                        "writer did not report its store: poll {ready}, read {read:?}, byte {byte}"
                    ),
                );
            }
        }
        pub fn go(&self) {
            let byte = 1u8;
            let wrote = unsafe { libc::write(self.go, (&byte as *const u8).cast(), 1) };
            assert_eq!(wrote, 1, "go: {}", std::io::Error::last_os_error());
        }
        /// Waits for the child's exit after its `munmap`; it must exit 0.
        pub fn wait_exit(&self, watch: &Watch) {
            let started = Instant::now();
            loop {
                let mut status = 0;
                let done = unsafe { libc::waitpid(self.pid, &mut status, libc::WNOHANG) };
                if done == self.pid {
                    self.reaped.set(true);
                    assert!(
                        libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0,
                        "writer process ended with status {status:#x}"
                    );
                    return;
                }
                assert_eq!(done, 0, "waitpid: {}", std::io::Error::last_os_error());
                if started.elapsed() >= WRITER_WAIT {
                    self.fail(
                        watch,
                        &format!("writer did not exit within {WRITER_WAIT:?} of its munmap"),
                    );
                }
                thread::sleep(Duration::from_millis(5));
            }
        }
        /// Dumps, kills and reaps the child, then fails the test.
        fn fail(&self, watch: &Watch, why: &str) -> ! {
            dump(why);
            watch.step();
            let reaped = self.kill();
            panic!("{why} (killed; reaped {reaped})");
        }
        /// SIGKILL, then reaps for at most 5 s: a writer whose request the
        /// daemon already read waits for its answer even when killed, and is
        /// freed when the daemon's process ends the connection.
        fn kill(&self) -> bool {
            unsafe { libc::kill(self.pid, libc::SIGKILL) };
            let started = Instant::now();
            while started.elapsed() < Duration::from_secs(5) {
                let done = unsafe { libc::waitpid(self.pid, std::ptr::null_mut(), libc::WNOHANG) };
                if done != 0 {
                    self.reaped.set(true);
                    return done == self.pid;
                }
                thread::sleep(Duration::from_millis(5));
            }
            false
        }
    }
    impl Drop for MappedWriter {
        fn drop(&mut self) {
            if !self.reaped.get() {
                self.kill();
            }
            unsafe {
                libc::close(self.reports);
                libc::close(self.go);
            }
        }
    }
    fn pipe() -> (libc::c_int, libc::c_int) {
        let mut ends = [0; 2];
        let made = unsafe { libc::pipe2(ends.as_mut_ptr(), libc::O_CLOEXEC) };
        assert_eq!(made, 0, "pipe: {}", std::io::Error::last_os_error());
        (ends[0], ends[1])
    }
    /// The forked writer; exit codes 10 and up name the failed step.
    unsafe fn child(
        path: &CString,
        length: usize,
        first: &[(usize, &[u8])],
        second: &[(usize, &[u8])],
        report: libc::c_int,
        wait_go: libc::c_int,
    ) -> ! {
        // Only the two pipe ends stay: like any other writer, this process
        // holds no descriptor of the daemon's (its `/dev/fuse` above all, so
        // the connection ends with the daemon's process).
        let (low, high) = (
            report.min(wait_go) as libc::c_uint,
            report.max(wait_go) as libc::c_uint,
        );
        for (from, to) in [
            (3, low.wrapping_sub(1)),
            (low + 1, high - 1),
            (high + 1, libc::c_uint::MAX),
        ] {
            if from <= to {
                libc::syscall(libc::SYS_close_range, from, to, 0);
            }
        }
        let fd = libc::open(path.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC);
        if fd < 0 {
            libc::_exit(10);
        }
        let address = libc::mmap(
            std::ptr::null_mut(),
            length,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            fd,
            0,
        );
        if address == libc::MAP_FAILED {
            libc::_exit(11);
        }
        if libc::close(fd) != 0 {
            libc::_exit(12);
        }
        let base = address.cast::<u8>();
        for (offset, bytes) in first {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), base.add(*offset), bytes.len());
        }
        let byte = 1u8;
        if libc::write(report, (&byte as *const u8).cast(), 1) != 1 {
            libc::_exit(13);
        }
        let mut go = 0u8;
        if libc::read(wait_go, (&mut go as *mut u8).cast(), 1) != 1 {
            libc::_exit(14);
        }
        for (offset, bytes) in second {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), base.add(*offset), bytes.len());
        }
        if libc::munmap(address, length) != 0 {
            libc::_exit(15);
        }
        libc::_exit(0)
    }
}
