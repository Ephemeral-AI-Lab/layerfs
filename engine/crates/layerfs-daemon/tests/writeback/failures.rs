//! An overlay `NoSpace` during the kernel's write-out reaches the writer
//! at `fsync`, and the next Commit refuses `Failed` (phase
//! `commit:writeback`) naming the path; the record is then cleared, so the
//! Commit after it proceeds.
#![cfg(target_os = "linux")]
use crate::rig::{root, Rig};
use crate::PAGE;
use layerfs_daemon::workspace::Failure;
use layerfs_overlay::ProfileConfig;
use layerfs_protocol::daemon::ControlCode;
use std::{
    fs::{self, OpenOptions},
    os::unix::fs::FileExt,
};

/// The template's pages plus a little room: enough for the bind and a new
/// file's rows, far less than the megabyte written below.
fn quota() -> ProfileConfig {
    let scratch = std::env::temp_dir().join(format!("wb-quota-{}.sqlite", std::process::id()));
    let probe = layerfs_overlay::Overlay::create(&scratch, ProfileConfig::default()).unwrap();
    let pages = probe.pages().unwrap().0;
    probe.close_database().unwrap();
    fs::remove_file(&scratch).unwrap();
    ProfileConfig {
        max_pages: Some(u32::try_from(pages + 24).unwrap()),
        ..ProfileConfig::default()
    }
}

#[test]
fn a_refused_write_out_fails_fsync_and_the_next_commit_once() {
    let rig = Rig::profiled("wb-nospace", quota(), |source| {
        fs::write(source.join("a"), b"a").unwrap();
    });
    let ready = rig.mount_writeback(1);
    let big = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(root(&ready).join("big"))
        .unwrap();
    big.write_all_at(&vec![b'z'; 256 * PAGE], 0).unwrap();
    let synced = big.sync_all();
    println!("WRITEBACK_NOSPACE fsync={synced:?}");
    assert!(synced.is_err(), "the refused write-out reaches fsync");
    drop(big);

    match rig.commit(ready.token) {
        Err(Failure::Kernel(kernel)) => {
            println!("WRITEBACK_NOSPACE refusal={kernel:?}");
            assert_eq!(
                (kernel.code, kernel.phase),
                (ControlCode::Failed, "commit:writeback")
            );
            assert!(kernel.detail.contains("/big"), "{}", kernel.detail);
            assert!(kernel.detail.contains(" 1 file"), "{}", kernel.detail);
        }
        other => panic!("the next Commit must refuse: {other:?}"),
    }
    let after = rig.commit(ready.token);
    println!(
        "WRITEBACK_NOSPACE after={:?}",
        after.as_ref().map(|done| &done.reply)
    );
    assert!(
        after.is_ok(),
        "the Commit after the report proceeds: {after:?}"
    );
    rig.unmount(&ready);
    rig.finish();
}
