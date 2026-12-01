//! Resident memory of the (in-process) daemon after the kernel looks up
//! 20,000 files on a default mount and then on a writeback mount, which
//! also records every name. Owner ruling: the writeback mount's extra resident memory stays within 3 MiB
//! at 20,000 referenced files.
use crate::{rig, rig::root};
use std::{fs, process::Command, time::Instant};

const FILES: usize = 20_000;

fn wide_tree(source: &std::path::Path) {
    for d in 0..20 {
        fs::create_dir(source.join(format!("d{d:02}"))).unwrap();
        for n in 0..FILES / 20 {
            fs::write(source.join(format!("d{d:02}/file-{n:05}.txt")), b"x").unwrap();
        }
    }
}

/// Resident KiB once freed heap memory is given back: the tests before
/// this one in the same process leave freed pages resident, which a later
/// pass would reuse without growing, so each reading first returns what is
/// free (`malloc_trim`) and a delta counts only what a pass keeps.
fn vm_rss_kib() -> u64 {
    unsafe { nix::libc::malloc_trim(0) };
    crate::vm_rss_kib()
}

fn look_up_all(mount: &std::path::Path) -> u64 {
    // One `stat` per file (LOOKUP), in a child, so this process's heap only
    // moves for the daemon.
    let out = Command::new("sh")
        .args(["-c", "find . -type f -print0 | xargs -0 stat -c %s | wc -l"])
        .current_dir(mount)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8_lossy(&out.stdout).trim().parse().unwrap()
}

#[test]
fn rss_after_20k_lookups_writeback_vs_default() {
    let started = Instant::now();
    let rig = rig::Rig::built("wb2-memory", wide_tree);
    println!("WB2 memory: rig built in {:?}", started.elapsed());
    // What any first pass pays once (the shared Store's caches, the
    // daemon's first allocations) is paid by an unmeasured pass first, so
    // both measured passes start from the same state. It stays mounted:
    // memory its unmount freed would let the next pass grow less.
    let warm = rig.mount(5);
    look_up_all(root(&warm));
    let default = rig.mount(1);
    let writeback = rig.mount_writeback(2);
    let before_default = vm_rss_kib();
    let seen = look_up_all(root(&default));
    let after_default = vm_rss_kib();
    assert_eq!(seen as usize, FILES);
    let before_writeback = vm_rss_kib();
    let timed = Instant::now();
    let seen = look_up_all(root(&writeback));
    let took = timed.elapsed();
    let after_writeback = vm_rss_kib();
    assert_eq!(seen as usize, FILES);
    let default_delta = after_default as i64 - before_default as i64;
    let writeback_delta = after_writeback as i64 - before_writeback as i64;
    println!(
        "WB2 memory: default {before_default} -> {after_default} KiB (delta {default_delta}); writeback {before_writeback} -> {after_writeback} KiB (delta {writeback_delta}, lookups {took:?}); extra {} KiB",
        writeback_delta - default_delta
    );
    // A second pass on each (the dentries are cached).
    for (label, ready) in [("default", &default), ("writeback", &writeback)] {
        let again = vm_rss_kib();
        look_up_all(root(ready));
        println!(
            "WB2 memory: {label} second pass {again} -> {} KiB",
            vm_rss_kib()
        );
    }
    // A third mount of each kind, writeback first this time.
    let writeback2 = rig.mount_writeback(3);
    let w0 = vm_rss_kib();
    look_up_all(root(&writeback2));
    let w1 = vm_rss_kib();
    rig.harness.unmount(&writeback2);
    let default2 = rig.mount(4);
    let d0 = vm_rss_kib();
    look_up_all(root(&default2));
    let d1 = vm_rss_kib();
    rig.harness.unmount(&default2);
    println!(
        "WB2 memory: reversed order: writeback {w0} -> {w1} (delta {}), default {d0} -> {d1} (delta {})",
        w1 as i64 - w0 as i64,
        d1 as i64 - d0 as i64
    );
    rig.harness.unmount(&default);
    rig.harness.unmount(&writeback);
    rig.harness.unmount(&warm);
    rig.finish();
    assert!(
        writeback_delta - default_delta <= 3 * 1024,
        "writeback mount grew {writeback_delta} KiB against {default_delta} KiB for 20,000 lookups"
    );
}
