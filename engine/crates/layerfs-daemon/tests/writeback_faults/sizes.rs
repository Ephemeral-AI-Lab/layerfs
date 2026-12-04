//! Bytes and sizes a writeback Workspace commits against a plain model:
//! writes through a descriptor kept open across two Commits, sparse
//! extension and truncation, `O_APPEND` from two descriptors, and a partial
//! page appended through a write-only descriptor of a mode 0200 file.
use crate::{
    bytes_seeded, commit_ok, file, mounted::COMMAND, put, rig, rig::root, rw, same_bytes, PAGE,
};
use std::{
    fs::{self, OpenOptions},
    os::unix::fs::MetadataExt,
    path::Path,
};

/// A sparse byte model of one file.
struct Model(Vec<u8>);
impl Model {
    fn write(&mut self, offset: usize, bytes: &[u8]) {
        if self.0.len() < offset + bytes.len() {
            self.0.resize(offset + bytes.len(), 0);
        }
        self.0[offset..offset + bytes.len()].copy_from_slice(bytes);
    }
    fn truncate(&mut self, size: usize) {
        self.0.resize(size, 0);
    }
}

/// Commit with a writer's descriptor open and its writes unsynced, keep
/// writing through the same descriptor, Commit again: each Commit holds
/// exactly the bytes written before it.
#[test]
fn open_descriptor_spans_two_commits() {
    let rig = rig::Rig::new("wbf-two-commits");
    let ready = rig.mount_writeback(1);
    let mount = root(&ready);
    let path = mount.join("spans.bin");
    let handle = rw(&path);
    let mut model = Model(Vec::new());
    let first = bytes_seeded(1, 10 * PAGE + 77);
    put(&handle, 0, &first);
    model.write(0, &first);
    let one = commit_ok(&rig, ready.token, "first commit, descriptor open");
    same_bytes(file(&one, "spans.bin"), &model.0, "first commit");
    // Overwrite across the old EOF and extend, then a second Commit.
    let second = bytes_seeded(2, 7 * PAGE + 5);
    put(&handle, 9 * PAGE as u64 + 13, &second);
    model.write(9 * PAGE + 13, &second);
    let two = commit_ok(&rig, ready.token, "second commit, descriptor open");
    same_bytes(file(&two, "spans.bin"), &model.0, "second commit");
    assert_eq!(handle.metadata().unwrap().size(), model.0.len() as u64);
    // A third write that lands strictly inside the file.
    put(&handle, 3, b"inside");
    model.write(3, b"inside");
    let three = commit_ok(&rig, ready.token, "third commit, descriptor open");
    same_bytes(file(&three, "spans.bin"), &model.0, "third commit");
    drop(handle);
    same_bytes(&fs::read(&path).unwrap(), &model.0, "mount view");
    rig.harness.unmount(&ready);
    rig.finish();
}

/// pwrite far beyond EOF, ftruncate shrink and grow, writes in the page of
/// a new EOF and across a page boundary: committed bytes and size match the
/// model while the descriptor stays open, and again after a second round.
#[test]
fn extend_truncate_model() {
    let rig = rig::Rig::new("wbf-truncate-model");
    let ready = rig.mount_writeback(1);
    let mount = root(&ready);
    let path = mount.join("model.bin");
    let handle = rw(&path);
    let mut model = Model(Vec::new());
    let step = |handle: &fs::File, model: &mut Model, op: (&str, usize, &[u8])| match op {
        ("w", offset, bytes) => {
            put(handle, offset as u64, bytes);
            model.write(offset, bytes);
        }
        ("t", size, _) => {
            handle.set_len(size as u64).unwrap();
            model.truncate(size);
        }
        _ => unreachable!(),
    };
    for op in [
        ("w", 0, &[b'A'; 100][..]),
        ("w", (1 << 20) + 123, &[b'B'; 50][..]),
        ("t", 5000, &[][..]),
        ("w", 4995, &[b'C'; 10][..]),
        ("t", 20_000, &[][..]),
        ("w", 8191, &[b'D'; 3][..]),
        ("t", 8193, &[][..]),
        ("w", 9000, &[b'E'][..]),
    ] {
        step(&handle, &mut model, op);
    }
    assert_eq!(handle.metadata().unwrap().size(), model.0.len() as u64);
    let one = commit_ok(&rig, ready.token, "truncate model round 1");
    same_bytes(file(&one, "model.bin"), &model.0, "round 1 committed");
    for op in [
        ("t", 0, &[][..]),
        ("w", PAGE, &bytes_seeded(3, PAGE)[..]),
        ("t", PAGE + 10, &[][..]),
        ("w", 3 * PAGE + 1, &[b'F'; 2][..]),
    ] {
        step(&handle, &mut model, op);
    }
    let two = commit_ok(&rig, ready.token, "truncate model round 2");
    same_bytes(file(&two, "model.bin"), &model.0, "round 2 committed");
    drop(handle);
    same_bytes(&fs::read(&path).unwrap(), &model.0, "mount view");
    rig.harness.unmount(&ready);
    rig.finish();
}

/// Two `O_APPEND` descriptors of one base file interleave records of
/// varying length; the Commit taken with both open holds the base bytes
/// followed by every record in write order.
#[test]
fn append_two_descriptors_interleaved() {
    let rig = rig::Rig::new("wbf-append-two");
    let ready = rig.mount_writeback(1);
    let mount = root(&ready);
    let path = mount.join("debug.log");
    let open = || OpenOptions::new().append(true).open(&path).unwrap();
    let (a, b) = (open(), open());
    let mut expected = b"debug line 1\n".to_vec();
    use std::io::Write;
    for n in 0..300usize {
        let (mut handle, tag) = if n % 3 == 0 { (&a, 'a') } else { (&b, 'b') };
        let record = format!("{tag}{n}:{}\n", "x".repeat(n % 97));
        handle.write_all(record.as_bytes()).unwrap();
        expected.extend_from_slice(record.as_bytes());
    }
    let one = commit_ok(&rig, ready.token, "two appenders open");
    same_bytes(file(&one, "debug.log"), &expected, "interleaved append");
    drop((a, b));
    same_bytes(&fs::read(&path).unwrap(), &expected, "mount view");
    rig.harness.unmount(&ready);
    rig.finish();
}

/// A mode 0200 file owned by the command identity, held open by a process
/// of that identity through a write-only `O_APPEND` descriptor after a
/// partial-page append (the kernel must read the page first). The daemon's
/// drain opens it read-only. Expected: the Commit holds the bytes or
/// refuses cleanly; it never hangs or drops them silently.
#[test]
fn write_only_mode_file_open_at_commit() {
    let rig = rig::Rig::new("wbf-write-only");
    let ready = rig.mount_writeback(1);
    let mount = root(&ready);
    let marker = Path::new("/tmp").join(format!("wbf-wo-{}", std::process::id()));
    let _ = fs::remove_file(&marker);
    rig::passed(
        &rig::bash_in(
            COMMAND,
            mount,
            "set -e; head -c 6000 /dev/zero | tr '\\0' 'q' > wo.bin; chmod 0200 wo.bin",
        ),
        "create a 0200 file",
    );
    // The identity may not read it: the kernel's permission check holds.
    let denied = rig::bash_in(COMMAND, mount, "cat wo.bin > /dev/null");
    assert!(!denied.status.success(), "0200 file must not be readable");
    let writer = rig::Background::spawn(
        COMMAND,
        mount,
        &format!(
            "exec 3>>wo.bin; printf 'TAIL-BYTES' >&3; : > {m}; read line || true",
            m = marker.display()
        ),
    );
    mounted_until_marker(&marker);
    let mut expected = vec![b'q'; 6000];
    expected.extend_from_slice(b"TAIL-BYTES");
    let done = crate::bounded_commit(&rig, ready.token, "0200 file open for write");
    match done {
        Ok(done) => {
            let tree = crate::tree_of(&rig, &done, "0200 commit");
            same_bytes(file(&tree, "wo.bin"), &expected, "0200 file committed");
            let mode = tree.get(&b"wo.bin"[..]).unwrap().mode & 0o7777;
            assert_eq!(mode, 0o200, "mode kept");
        }
        Err(failure) => {
            let text = format!("{failure:?}");
            assert!(text.contains("Busy"), "unclean refusal: {text}");
            println!("WB_FAULT 0200: refused {text}");
        }
    }
    assert!(writer.release().success());
    let _ = fs::remove_file(&marker);
    let after = commit_ok(&rig, ready.token, "0200 after close");
    same_bytes(file(&after, "wo.bin"), &expected, "0200 after close");
    rig.harness.unmount(&ready);
    rig.finish();
}

fn mounted_until_marker(marker: &Path) {
    crate::mounted::until("writer marker", || marker.exists());
}
