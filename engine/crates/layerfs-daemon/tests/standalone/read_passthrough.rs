//! FUSE read passthrough (layerfs-project#413 change 7) on a real kernel
//! mount: an unchanged committed file opened read-only is read from its copy
//! (the connection counts no READ), and no open ever shows bytes other than
//! the file's. A writer of a file a passthrough reader holds is refused (EIO).
//! The copy cache is one per process, so this is a binary of its own.
//!
//! - Mount A reads one file whole and another's first 256 KiB: served as
//!   before; the READ replies write the copies, the second one's last RELEASE
//!   fills the rest.
//! - Mount B (same daemon) reads both from their copies: zero READ frames,
//!   although, while a passthrough reader holds big.bin, an open for
//!   writing and an `O_TRUNC` open were refused by the kernel (EIO; their
//!   handles released, or the next opens would be cached) and a path
//!   truncate by the daemon (ETXTBSY); the copy is unchanged.
//! - Mount G: a chmod and a utimes of a file a passthrough reader holds
//!   leave its later opens passing through (no READ, no EIO).
//! - Mount C: a reader's shared writable mapping is refused; a writer that
//!   opens as soon as the reader closed is admitted, and its shared
//!   mapping's writes reach the Workspace, the Commit and a fresh mount; a
//!   reader that opens while a writer holds the file is served as before; a
//!   Commit with a passthrough reader open succeeds, and so does a merged
//!   Commit that changes only the mode of the file the reader holds. A
//!   merged Commit that changes the content of a file a passthrough reader
//!   holds is refused (`LiveConflict`) and installs once the reader closed,
//!   the merged bytes then shown.
//! - Mount I: a reader of a file with no copy (served as before) does not
//!   keep a merged Commit that changes it from installing. A file a
//!   passthrough reader holds that I unlinks and another Workspace (K)
//!   rewrites: I's merged Commit is refused while the reader holds it, or,
//!   when the merge keeps it removed, installs; a later open never shows
//!   the old bytes.
//! - Mount D (writeback) negotiates no passthrough and reads as before.
//!
//! A kernel that does not offer `FUSE_PASSTHROUGH` skips the passthrough
//! assertions and says so.
#![cfg(target_os = "linux")]
#[allow(dead_code)]
#[path = "../support/kernel/fusectl.rs"]
mod fusectl;
#[allow(dead_code)]
#[path = "../support/installed_store.rs"]
mod installed;
#[allow(dead_code)]
#[path = "../support/rigs/namespace_model.rs"]
mod model;
#[allow(dead_code)]
#[path = "../support/mounted.rs"]
mod mounted;
#[allow(dead_code)]
#[path = "../support/mounted_commit.rs"]
mod rig;
use layerfs_daemon::workspace::Failure;
use layerfs_fuse::{passthrough::ContentCache, request::Opcode};
use layerfs_store_service::store::CommitError;
use mounted::mount_entry;
use nix::errno::Errno;
use rig::{bash_in, passed, pattern, root, Rig};
use std::{
    fs::{self, File, OpenOptions},
    io::Read,
    os::unix::fs::PermissionsExt,
    path::Path,
    process::Command as Process,
    thread,
    time::{Duration, Instant, SystemTime},
};

const PASSTHROUGH: u64 = 1 << 37;
/// A read-only open: a shared writable mapping is refused (EACCES), a shared
/// read-only one shows the file.
const MAP_READ_ONLY: &str = r#"python3 - <<'EOF'
import errno, mmap, os, sys
fd = os.open('big.bin', os.O_RDONLY)
try:
    mmap.mmap(fd, 4096, mmap.MAP_SHARED, mmap.PROT_READ | mmap.PROT_WRITE)
    sys.exit('a shared writable mapping of a read-only open')
except OSError as error:
    if error.errno != errno.EACCES:
        sys.exit(f'refused with {error.errno}')
m = mmap.mmap(fd, 4096, mmap.MAP_SHARED, mmap.PROT_READ)
print('PT C read-only mapping', list(m[:3]))
EOF"#;
/// A writer's shared mapping writes XYZ at offset 0 and synchronizes it.
const MAP_WRITER: &str = r#"python3 - <<'EOF'
import mmap, os
fd = os.open('big.bin', os.O_RDWR)
m = mmap.mmap(fd, 4096, mmap.MAP_SHARED, mmap.PROT_READ | mmap.PROT_WRITE)
m[0:3] = b'XYZ'
m.flush()
m.close()
os.close(fd)
EOF"#;
const BIG: usize = 3 << 20;
const OTHER: usize = 2 << 20;

/// Never leaves a kernel mount behind.
struct Mounted(String);
impl Drop for Mounted {
    fn drop(&mut self) {
        if mount_entry(&self.0).is_some() {
            let _ = Process::new("umount").arg("-l").arg(&self.0).output();
        }
    }
}
/// Per-opcode frame counts out of a Debug-rendered drain receipt.
fn opcodes(receipt: &str) -> Vec<u64> {
    let key = "OpcodeWork { opcodes: [";
    let at = receipt.find(key).unwrap_or_else(|| panic!("{receipt}")) + key.len();
    let end = at + receipt[at..].find(']').unwrap();
    receipt[at..end]
        .split(", ")
        .map(|count| count.parse().unwrap())
        .collect()
}
fn read(path: &Path) -> Vec<u8> {
    let mut bytes = Vec::new();
    File::open(path)
        .unwrap_or_else(|error| panic!("open {path:?}: {error}"))
        .read_to_end(&mut bytes)
        .unwrap();
    bytes
}
/// Complete copies in the cache directory (temporary names start with a dot).
fn copies(directory: &Path) -> usize {
    fs::read_dir(directory)
        .unwrap()
        .filter(|entry| {
            !entry
                .as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with('.')
        })
        .count()
}

#[test]
fn read_passthrough_serves_unchanged_files_from_their_copy_and_never_stale_bytes() {
    fusectl::mount();
    let cache = std::env::temp_dir().join(format!("layerfs-copies-{}", std::process::id()));
    ContentCache::install(&cache).unwrap();
    let rig = Rig::built("read-passthrough", |source| {
        fs::write(source.join("big.bin"), pattern(7, BIG)).unwrap();
        fs::write(source.join("other.bin"), pattern(9, OTHER)).unwrap();
        fs::write(source.join("cold.bin"), pattern(11, OTHER)).unwrap();
        fs::write(source.join("gone.bin"), pattern(13, OTHER)).unwrap();
    });
    let (big, other) = (pattern(7, BIG), pattern(9, OTHER));
    let helper = rig.harness.bind(1);

    // A: first opens are served as before; their READ replies write the
    // copies. big.bin is read whole; other.bin only its first 256 KiB, so its
    // last RELEASE fills the rest from the Store.
    let a = rig.mount(2);
    let guard = Mounted(a.directory.clone());
    let offered = a.receipt.selected & PASSTHROUGH != 0;
    println!(
        "PT selected={:#x} passthrough={offered}",
        a.receipt.selected
    );
    assert!(read(&root(&a).join("big.bin")) == big, "A: big.bin");
    let mut head = vec![0_u8; 256 << 10];
    File::open(root(&a).join("other.bin"))
        .unwrap()
        .read_exact(&mut head)
        .unwrap();
    assert!(head[..] == other[..256 << 10], "A: other.bin head");
    if offered {
        let deadline = Instant::now() + Duration::from_secs(30);
        while copies(&cache) < 2 {
            assert!(Instant::now() < deadline, "copies not made");
            thread::sleep(Duration::from_millis(10));
        }
    }
    let receipt = rig.unmount(&a);
    drop(guard);
    println!("PT A reads={}", opcodes(&receipt)[Opcode::Read as usize]);

    // B: unchanged files from their copies: no READ frame, the right bytes
    // (big.bin made from READ replies only, other.bin with a filled gap).
    let b = rig.mount(3);
    let guard = Mounted(b.directory.clone());
    let path = root(&b).join("big.bin");
    let held = File::open(&path).unwrap();
    if offered {
        // The kernel refuses a writer of an inode in passthrough mode (EIO),
        // an `O_TRUNC` open too; the daemon refuses a path truncate.
        let refused = OpenOptions::new().write(true).open(&path).unwrap_err();
        assert_eq!(refused.raw_os_error(), Some(Errno::EIO as i32), "{refused}");
        let refused = OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&path)
            .unwrap_err();
        assert_eq!(refused.raw_os_error(), Some(Errno::EIO as i32), "{refused}");
        let refused = nix::unistd::truncate(&path, 0).unwrap_err();
        assert_eq!(refused, Errno::ETXTBSY, "path truncate");
        assert_eq!(fs::metadata(&path).unwrap().len(), BIG as u64);
    }
    drop(held);
    for _ in 0..2 {
        assert!(read(&root(&b).join("big.bin")) == big, "B: big.bin");
    }
    assert!(read(&root(&b).join("other.bin")) == other, "B: other.bin");
    let receipt = rig.unmount(&b);
    drop(guard);
    let reads = opcodes(&receipt)[Opcode::Read as usize];
    println!("PT B reads={reads}");
    if offered {
        assert_eq!(reads, 0, "B read through the daemon: {receipt}");
    } else {
        println!("PT NOT_RUN: the kernel offers no FUSE_PASSTHROUGH");
    }

    // G: metadata changes of a file a passthrough reader holds (a mode and
    // a time row in the Workspace) leave its later opens passing through.
    let g = rig.mount(8);
    let guard = Mounted(g.directory.clone());
    let path = root(&g).join("big.bin");
    let held = File::open(&path).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    held.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1 << 30))
        .unwrap();
    assert!(read(&path) == big, "G: a reader after a chmod and a utimes");
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    drop(held);
    let receipt = rig.unmount(&g);
    drop(guard);
    let reads = opcodes(&receipt)[Opcode::Read as usize];
    println!("PT G reads={reads}");
    if offered {
        assert_eq!(reads, 0, "G read through the daemon: {receipt}");
    }

    // C: no writer ever gets the copy.
    let c = rig.mount(4);
    let guard = Mounted(c.directory.clone());
    let mount = root(&c);
    let path = mount.join("big.bin");
    let held = File::open(&path).unwrap();
    if offered {
        // A read-only open's shared writable mapping is refused; its shared
        // read-only mapping shows the file.
        passed(
            &bash_in(0, mount, MAP_READ_ONLY),
            "C: mappings of a read-only open",
        );
    }
    drop(held);
    // A writer as soon as the reader closed (its RELEASE may still be on its
    // way): the kernel left passthrough mode, so the open is admitted.
    drop(
        OpenOptions::new()
            .write(true)
            .open(&path)
            .expect("C: a writer after the reader closed"),
    );
    // Once the reader closed: an ordinary writer, whose shared mapping's
    // writes reach the Workspace and its Commit.
    passed(
        &bash_in(0, mount, MAP_WRITER),
        "C: a writer's shared mapping",
    );
    let after = read(&path);
    assert_eq!(
        &after[..3],
        b"XYZ",
        "C: a new reader misses the mapped write"
    );
    assert!(after[3..] == big[3..], "C: a new reader");
    // A reader that opens while a writer holds an unchanged file.
    let other_path = mount.join("other.bin");
    let writer = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&other_path)
        .unwrap();
    assert!(read(&other_path) == other, "C: reader beside a writer");
    drop(writer);
    // A Commit while a passthrough reader holds other.bin.
    let mut reader = File::open(&other_path).unwrap();
    let mut window = vec![0_u8; 4096];
    reader.read_exact(&mut window).unwrap();
    rig.commit(c.token)
        .expect("a Commit with a passthrough reader open");
    reader.read_exact(&mut window).unwrap();
    assert!(window[..] == other[4096..8192], "C: reader across a Commit");
    drop(reader);
    // Another Workspace changes only other.bin's mode and commits: C's
    // merged Commit installs while a passthrough reader holds the file.
    let h = rig.mount(9);
    let h_guard = Mounted(h.directory.clone());
    fs::set_permissions(
        root(&h).join("other.bin"),
        fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    rig.committed(h.token, "H publishes a mode change");
    rig.unmount(&h);
    drop(h_guard);
    fs::write(mount.join("from-c-mode"), b"c").unwrap();
    thread::sleep(Duration::from_millis(200));
    let mut reader = File::open(&other_path).unwrap();
    reader.read_exact(&mut window).unwrap();
    rig.commit(c.token)
        .expect("a merged mode change under a passthrough reader");
    reader.read_exact(&mut window).unwrap();
    assert!(window[..] == other[4096..8192], "C: reader across a merge");
    drop(reader);
    assert!(
        read(&other_path) == other,
        "C: other.bin after the mode merge"
    );
    // Another Workspace appends to other.bin and commits; C's merged Commit
    // is refused while the passthrough reader holds the file, which keeps
    // reading its own bytes, and installs once the reader closed.
    let f = rig.mount(7);
    let f_guard = Mounted(f.directory.clone());
    passed(
        &bash_in(0, root(&f), "printf APPENDED >> other.bin"),
        "F: an append",
    );
    rig.committed(f.token, "F publishes its append");
    rig.unmount(&f);
    drop(f_guard);
    fs::write(mount.join("from-c"), b"c").unwrap();
    // A passthrough reader, once the earlier handles' RELEASEs arrived.
    thread::sleep(Duration::from_millis(200));
    let mut reader = File::open(&other_path).unwrap();
    reader.read_exact(&mut window).unwrap();
    if offered {
        match rig.commit(c.token) {
            Err(Failure::Commit(failed)) => match &failed.error {
                CommitError::LiveConflict { paths } => {
                    assert_eq!(paths, &vec!["/other.bin".to_owned()], "{failed:?}");
                }
                other => panic!("{other:?}"),
            },
            other => panic!("a merge under a passthrough reader: {other:?}"),
        }
        reader.read_exact(&mut window).unwrap();
        assert!(window[..] == other[4096..8192], "C: reader after a refusal");
    }
    drop(reader);
    // The reader's RELEASE is sent in the background: until it arrives the
    // pin holds and the Commit is refused the same way.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match rig.commit(c.token) {
            Ok(_) => break,
            Err(Failure::Commit(failed))
                if matches!(failed.error, CommitError::LiveConflict { .. })
                    && Instant::now() < deadline =>
            {
                thread::sleep(Duration::from_millis(20));
            }
            Err(other) => panic!("the merge after the reader closed: {other:?}"),
        }
    }
    let mut appended = other.clone();
    appended.extend_from_slice(b"APPENDED");
    assert!(read(&other_path) == appended, "C: the merged other.bin");
    let receipt = rig.unmount(&c);
    drop(guard);
    println!("PT C reads={}", opcodes(&receipt)[Opcode::Read as usize]);

    // I: an open served as before keeps no pin. J appends to cold.bin,
    // which an I reader (no copy: the ordinary open) holds; I's merged
    // Commit installs.
    let i = rig.mount(10);
    let i_guard = Mounted(i.directory.clone());
    let cold_path = root(&i).join("cold.bin");
    let mut cold = File::open(&cold_path).unwrap();
    cold.read_exact(&mut window).unwrap();
    assert!(window[..] == pattern(11, OTHER)[..4096], "I: cold.bin");
    let j = rig.mount(11);
    let j_guard = Mounted(j.directory.clone());
    passed(
        &bash_in(0, root(&j), "printf COLD >> cold.bin"),
        "J: an append",
    );
    rig.committed(j.token, "J publishes its append");
    rig.unmount(&j);
    drop(j_guard);
    fs::write(root(&i).join("from-i"), b"i").unwrap();
    rig.commit(i.token)
        .expect("a merged Commit under a reader served as before");
    drop(cold);
    let mut grown = pattern(11, OTHER);
    grown.extend_from_slice(b"COLD");
    assert!(read(&cold_path) == grown, "I: the merged cold.bin");

    // A passthrough reader of gone.bin (its copy made by a first read)
    // while I unlinks it and K rewrites it.
    let gone_path = root(&i).join("gone.bin");
    let before = copies(&cache);
    assert!(read(&gone_path) == pattern(13, OTHER), "I: gone.bin");
    if offered {
        let deadline = Instant::now() + Duration::from_secs(30);
        while copies(&cache) <= before {
            assert!(Instant::now() < deadline, "gone.bin copy not made");
            thread::sleep(Duration::from_millis(10));
        }
    }
    thread::sleep(Duration::from_millis(200));
    let mut held = File::open(&gone_path).unwrap();
    held.read_exact(&mut window).unwrap();
    fs::remove_file(&gone_path).unwrap();
    let k = rig.mount(12);
    let k_guard = Mounted(k.directory.clone());
    fs::write(root(&k).join("gone.bin"), pattern(14, OTHER)).unwrap();
    rig.committed(k.token, "K publishes its rewrite");
    rig.unmount(&k);
    drop(k_guard);
    fs::write(root(&i).join("from-i-2"), b"i").unwrap();
    thread::sleep(Duration::from_millis(200));
    let mut refused = false;
    match rig.commit(i.token) {
        Ok(_) => {
            // The merge kept gone.bin removed (or the serial left): a new
            // open must not reach the reader's copy.
            if let Ok(bytes) = fs::read(&gone_path) {
                assert!(bytes == pattern(14, OTHER), "I: stale gone.bin");
            }
        }
        Err(Failure::Commit(failed))
            if matches!(failed.error, CommitError::LiveConflict { .. }) =>
        {
            assert!(offered, "a refusal with no passthrough: {failed:?}");
            refused = true;
        }
        Err(other) => panic!("I: the merge under an unlinked reader: {other:?}"),
    }
    held.read_exact(&mut window).unwrap();
    assert!(
        window[..] == pattern(13, OTHER)[4096..8192],
        "I: the unlinked reader's bytes"
    );
    drop(held);
    if refused {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match rig.commit(i.token) {
                Ok(_) => break,
                Err(Failure::Commit(failed))
                    if matches!(failed.error, CommitError::LiveConflict { .. })
                        && Instant::now() < deadline =>
                {
                    thread::sleep(Duration::from_millis(20));
                }
                Err(other) => panic!("I: the merge after the reader closed: {other:?}"),
            }
        }
    }
    let shown = fs::read(&gone_path).ok();
    println!("PT I gone.bin refused={refused} kept={}", shown.is_some());
    if let Some(bytes) = shown {
        assert!(bytes == pattern(14, OTHER), "I: gone.bin after the merge");
    }
    rig.unmount(&i);
    drop(i_guard);

    // The Commit holds the mapped write: a fresh mount reads it.
    let e = rig.mount(6);
    let guard = Mounted(e.directory.clone());
    let committed = read(&root(&e).join("big.bin"));
    assert_eq!(
        &committed[..3],
        b"XYZ",
        "the Commit misses the mapped write"
    );
    assert!(committed[3..] == big[3..], "committed big.bin");
    let mut appended = other.clone();
    appended.extend_from_slice(b"APPENDED");
    assert!(
        read(&root(&e).join("other.bin")) == appended,
        "E: other.bin"
    );
    assert_eq!(
        fs::metadata(root(&e).join("other.bin"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600,
        "E: the merged mode"
    );
    rig.unmount(&e);
    drop(guard);

    // D: a writeback mount asks for no passthrough and reads as before.
    let d = rig.mount_writeback(5);
    let guard = Mounted(d.directory.clone());
    assert_eq!(
        d.receipt.selected & PASSTHROUGH,
        0,
        "writeback with passthrough"
    );
    assert!(
        read(&root(&d).join("other.bin")) == appended,
        "D: other.bin"
    );
    rig.unmount(&d);
    drop(guard);

    drop(rig.harness.try_unmount(helper).unwrap());
    rig.finish();
    let _ = fs::remove_dir_all(&cache);
}
