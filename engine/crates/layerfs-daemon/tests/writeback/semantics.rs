//! Kernel-owned size and offsets: `O_APPEND` from two descriptors, extend
//! then truncate, a partial-page write through a write-only descriptor (the
//! kernel reads the page first) and a sparse extension.
#![cfg(target_os = "linux")]
use crate::rig::{pattern, root, Rig};
use crate::{file, published, same_bytes, PAGE};
use std::{
    fs::{self, OpenOptions},
    io::Write,
    os::unix::fs::FileExt,
};

#[test]
fn appends_truncation_partial_pages_and_holes_land_where_the_kernel_says() {
    let rig = Rig::built("wb-semantics", |source| {
        fs::write(source.join("log"), b"L1\n").unwrap();
        fs::write(source.join("page"), pattern(9, 2 * PAGE)).unwrap();
    });
    let ready = rig.mount_writeback(1);
    let mount = root(&ready);

    // Two appending descriptors interleave at the end the kernel holds.
    let mut first = OpenOptions::new()
        .append(true)
        .open(mount.join("log"))
        .unwrap();
    let mut second = OpenOptions::new()
        .append(true)
        .open(mount.join("log"))
        .unwrap();
    first.write_all(b"a1\n").unwrap();
    second.write_all(b"b1\n").unwrap();
    first.write_all(b"a2\n").unwrap();
    drop((first, second));
    same_bytes(
        &fs::read(mount.join("log")).unwrap(),
        b"L1\na1\nb1\na2\n",
        "live log",
    );

    // Extend, truncate inside the written range, then write past the end.
    let grown = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(mount.join("grown"))
        .unwrap();
    grown.write_all_at(&pattern(4, 3 * PAGE), 0).unwrap();
    grown.set_len(5000).unwrap();
    grown.write_all_at(b"x", 6000).unwrap();
    let mut expected_grown = pattern(4, 3 * PAGE);
    expected_grown.truncate(5000);
    expected_grown.resize(6000, 0);
    expected_grown.push(b'x');

    // A partial page through a write-only descriptor.
    let partial = OpenOptions::new()
        .write(true)
        .open(mount.join("page"))
        .unwrap();
    partial.write_all_at(b"patch", (PAGE + 100) as u64).unwrap();
    drop(partial);
    let mut expected_page = pattern(9, 2 * PAGE);
    expected_page[PAGE + 100..PAGE + 105].copy_from_slice(b"patch");

    // A sparse extension of a new file.
    let sparse = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(mount.join("sparse"))
        .unwrap();
    sparse.write_all_at(b"end", (1 << 20) + 7).unwrap();
    let mut expected_sparse = vec![0; (1 << 20) + 7];
    expected_sparse.extend_from_slice(b"end");

    // Still open: the Commit's drain writes `grown` and `sparse` out.
    let tree = published(&rig, ready.token, "kernel-owned sizes");
    same_bytes(file(&tree, "log"), b"L1\na1\nb1\na2\n", "log");
    same_bytes(file(&tree, "grown"), &expected_grown, "grown");
    same_bytes(file(&tree, "page"), &expected_page, "page");
    same_bytes(file(&tree, "sparse"), &expected_sparse, "sparse");
    drop((grown, sparse));
    same_bytes(
        &fs::read(mount.join("grown")).unwrap(),
        &expected_grown,
        "live grown",
    );
    rig.unmount(&ready);
    rig.finish();
}
