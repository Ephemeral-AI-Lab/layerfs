//! A Commit holds what the kernel caches: bytes written through a descriptor
//! still open and never synced, and stores through a shared mapping with no
//! `msync`. `close` and `fsync` return only after the write-out.
#![cfg(target_os = "linux")]
use crate::hold_dirty::hold_dirty_pages;
use crate::rig::{pattern, root, Rig};
use crate::writer::Writer;
use crate::{file, published, revision, same_bytes, PAGE};
use std::{
    fs::{self, OpenOptions},
    io::{BufRead, BufReader},
    os::unix::{fs::FileExt, process::CommandExt},
    path::Path,
    process::{Child, Command, Stdio},
    sync::mpsc,
    time::{Duration, Instant},
};

fn rig(label: &str) -> Rig {
    Rig::built(label, |source| {
        fs::write(source.join("data"), pattern(3, 3 * PAGE + 11)).unwrap();
    })
}

#[test]
fn bytes_of_an_open_unsynced_descriptor_are_committed() {
    let rig = rig("wb-descriptor");
    let ready = rig.mount_writeback(1);
    // The kernel may write a dirty page of a mount whenever it weighs it
    // (`support/hold_dirty.rs`).
    let held = hold_dirty_pages(root(&ready));
    if let Err(why) = &held {
        println!("dirty pages not held: {why}");
    }
    let mut writer = Writer::open(root(&ready), &["data"]);
    let before = revision(&rig, ready.token);
    let mut expected = pattern(3, 3 * PAGE + 11);
    writer.write(0, PAGE + 7, "held-in-the-kernel");
    expected[PAGE + 7..PAGE + 25].copy_from_slice(b"held-in-the-kernel");
    writer.write(0, 5 * PAGE, "past-the-end");
    expected.resize(5 * PAGE, 0);
    expected.extend_from_slice(b"past-the-end");
    assert_eq!(
        revision(&rig, ready.token),
        before,
        "the kernel holds the writes: the daemon received none"
    );
    let tree = published(&rig, ready.token, "unsynced descriptor");
    same_bytes(file(&tree, "data"), &expected, "published after the drain");
    drop(writer);
    drop(held);
    rig.unmount(&ready);
    rig.finish();
}

/// The mapping lives in a child process, never in this one: a `munmap`
/// here runs `fuse_vma_close` (a write-out and a SETATTR) under this
/// process's `mmap_lock`, which the in-process daemon's receive worker can
/// need too, a deadlock of the rig alone.
#[test]
fn stores_through_a_shared_mapping_without_msync_are_committed() {
    let rig = rig("wb-mapping");
    let ready = rig.mount_writeback(1);
    // The kernel may write a dirty page of a mount whenever it weighs it, so
    // the mount's share of the dirty limit is raised while the store has to
    // stay in the kernel (`support/hold_dirty.rs`).
    let held = hold_dirty_pages(root(&ready));
    let hold = match &held {
        Ok(_) => "held".to_owned(),
        Err(why) => format!("not held: {why}"),
    };
    println!("WB mapping: dirty pages {hold}");
    let before = revision(&rig, ready.token);
    let mut expected = pattern(3, 3 * PAGE + 11);
    let offset = 2 * PAGE - 3;
    let mut writer = MappedWriter::spawn(root(&ready), offset);
    expected[offset..offset + 12].copy_from_slice(b"mapped-store");
    assert_eq!(
        revision(&rig, ready.token),
        before,
        "no msync: nothing sent; dirty pages {hold}"
    );
    let tree = published(&rig, ready.token, "unsynced mapping");
    same_bytes(file(&tree, "data"), &expected, "published after the drain");
    assert!(writer.finish(), "the mapping child did not exit cleanly");
    // Released only here. Releasing runs programs, whose exec closes the
    // descriptors they inherit, and a FUSE close writes dirty pages: earlier,
    // that could have done the drain's work. The Commit has written the page
    // out and the mapping's process has ended.
    drop(held);
    rig.unmount(&ready);
    rig.finish();
}

/// A child that maps `data` shared, stores `mapped-store` at an offset,
/// closes its descriptor and keeps the mapping until its input closes. It
/// keeps only its standard streams, so a hung child holds no descriptor of
/// this process.
struct MappedWriter {
    child: Child,
}
impl MappedWriter {
    const SCRIPT: &'static str = "import mmap,os,sys\n\
fd=os.open('data',os.O_RDWR)\n\
m=mmap.mmap(fd,0,mmap.MAP_SHARED,mmap.PROT_READ|mmap.PROT_WRITE)\n\
os.close(fd)\n\
o=int(sys.argv[1])\n\
m[o:o+12]=b'mapped-store'\n\
print('stored'); sys.stdout.flush()\n\
sys.stdin.read()\n\
m.close()\n";
    fn spawn(directory: &Path, offset: usize) -> Self {
        let mut command = Command::new("python3");
        unsafe {
            command.pre_exec(|| {
                nix::libc::syscall(nix::libc::SYS_close_range, 3u32, u32::MAX, 0u32);
                Ok(())
            });
        }
        let mut child = command
            .args(["-c", Self::SCRIPT, &offset.to_string()])
            .current_dir(directory)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let (send, receive) = mpsc::channel();
        std::thread::spawn(move || {
            let mut line = String::new();
            let _ = send.send(stdout.read_line(&mut line).map(|_| line));
        });
        let line = receive.recv_timeout(Duration::from_secs(20));
        let mut writer = Self { child };
        if !matches!(&line, Ok(Ok(line)) if line.trim_end() == "stored") {
            writer.kill();
            panic!("the mapping child did not store: {line:?}");
        }
        writer
    }
    /// Closes its input, so it unmaps and exits; waits at most 20 s.
    fn finish(&mut self) -> bool {
        drop(self.child.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            if let Ok(Some(status)) = self.child.try_wait() {
                return status.success();
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        self.kill();
        false
    }
    fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
impl Drop for MappedWriter {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            self.kill();
        }
    }
}

#[test]
fn close_and_fsync_return_after_the_write_out() {
    let rig = rig("wb-close-fsync");
    let ready = rig.mount_writeback(1);
    let path = root(&ready).join("data");
    let handle = OpenOptions::new().write(true).open(&path).unwrap();
    let before = revision(&rig, ready.token);
    handle.write_all_at(b"synced", 0).unwrap();
    handle.sync_all().unwrap();
    let synced = revision(&rig, ready.token);
    assert!(
        synced > before,
        "fsync returned after the WRITE: {before} -> {synced}"
    );
    handle.write_all_at(b"closed", (2 * PAGE) as u64).unwrap();
    drop(handle);
    let closed = revision(&rig, ready.token);
    assert!(
        closed > synced,
        "close returned after the WRITE: {synced} -> {closed}"
    );
    let mut expected = pattern(3, 3 * PAGE + 11);
    expected[..6].copy_from_slice(b"synced");
    expected[2 * PAGE..2 * PAGE + 6].copy_from_slice(b"closed");
    let tree = published(&rig, ready.token, "after close");
    same_bytes(file(&tree, "data"), &expected, "published");
    rig.unmount(&ready);
    rig.finish();
}
