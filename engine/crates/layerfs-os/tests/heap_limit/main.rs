//! The limits a process gives its own heap (`heap::limit`, layerfs-project#544).
//! A program of its own: they hold for the whole process.
#![cfg(all(target_os = "linux", target_env = "gnu"))]

use layerfs_os::process::heap;

const MIB: usize = 1 << 20;

/// This process's anonymous resident bytes.
fn anonymous() -> usize {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let line = status.lines().find_map(|l| l.strip_prefix("RssAnon:"));
    let kib = line.unwrap().trim().trim_end_matches(" kB");
    kib.parse::<usize>().unwrap() * 1024
}

/// Left alone, glibc maps no block of 12 MiB on its own once one of 24 MiB was
/// freed, and keeps it in the heap when it is freed: always where a later
/// block lies behind it, so no trim can give it back. Which blocks are mapped
/// is a rule, not a measurement. No other thread allocates: this is the only
/// test here, and the harness waits.
#[test]
fn a_freed_large_block_goes_back_whatever_was_freed_before() {
    let set = |name: &str| name == "GLIBC_TUNABLES" || name.starts_with("MALLOC_");
    if std::env::vars_os().any(|(name, _)| name.to_str().is_some_and(set)) {
        return println!("NOT_RUN: glibc's own limits are set");
    }
    heap::limit();
    drop(std::hint::black_box(vec![1_u8; 24 * MIB]));
    let before = anonymous();
    let block = std::hint::black_box(vec![1_u8; 12 * MIB]);
    let behind = std::hint::black_box(vec![1_u8; 64 << 10]);
    assert!(anonymous() >= before + 11 * MIB, "the block is in use");
    drop(block);
    let after = anonymous();
    drop(behind);
    assert!(after < before + 2 * MIB, "{before} before, {after} after");
}
