//! Live protocol trace for overlay custody and reclaim.
//!
//! The test drives the real `Overlay`: two files are opened, unlinked while
//! open, the workspace is closed and reopened, and maintenance reclaims the
//! orphans only after every descriptor is gone. When `LAYERFS_TRACE_OUT`
//! names a file, each real step appends its JSONL event for the
//! verification spec (`tools/verification/protocols/overlay_custody.toml`).
//! With the variable unset the test runs as an ordinary custody test and
//! emits nothing.
use crate::orphans::{maintain, plain, put};
use crate::support::fixture as payload_support;
use crate::support::fixture::{kernel_close_open_file, kernel_open_file, Temp};
use layerfs_overlay::*;
use payload_support::File;

fn trace_out() -> Option<std::fs::File> {
    std::env::var_os("LAYERFS_TRACE_OUT").map(|path| {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .expect("trace out")
    })
}

/// Appends one JSONL event to the trace file when `LAYERFS_TRACE_OUT` is
/// set.
fn emit(event: &str) {
    let Some(mut file) = trace_out() else {
        return;
    };
    use std::io::Write as _;
    file.write_all(format!("{{\"event\":\"{event}\"}}\n").as_bytes())
        .expect("trace write");
}

/// Opens a file through the kernel path and unlinks it while it stays open.
fn acquire_and_detach(
    db: &Overlay,
    source: BaseSource,
    serial: u64,
    request: u64,
    size: u64,
) -> OpenFile {
    put(db, source, plain(serial, size, 1), Some((0, vec![7; size as usize]))).unwrap();
    let open = kernel_open_file(db, request, &plain(serial, size, 1), true);
    let p = db
        .apply(
            source,
            &Changes {
                inodes: vec![plain(serial, size, 0)],
                ..Changes::default()
            },
        )
        .unwrap();
    db.reply_attempted(p).unwrap();
    open
}

#[test]
fn trace_overlay_custody_reclaim() {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([213; 32]).unwrap();
    let source = db.acquire_base_source(1).unwrap();

    // s0: opened, then unlinked while open.
    let open0 = acquire_and_detach(&db, source, 400, 1, 5);
    emit("acquire_s0");
    emit("detach_s0");

    // s1: opened a second time (the pin) and unlinked while open.
    let open1 = acquire_and_detach(&db, source, 401, 2, 5);
    emit("pin_s1");
    emit("detach_s1");

    // A crash: the workspace closes and the open descriptors are dropped.
    // Maintenance alone must not reclaim an open orphan.
    db.close().unwrap();
    assert_eq!(db.resources().unwrap().open.orphan_files, 2, "both orphans are open and retained");
    emit("crash");

    // Restart: every descriptor is closed before reclaim is allowed.
    kernel_close_open_file(&db, open0).unwrap();
    kernel_close_open_file(&db, open1).unwrap();
    db.revoke_kernel_mount(
        db.retained_kernel_mount().unwrap().unwrap(),
    )
    .unwrap();
    maintain(&db);
    assert_eq!(db.resources().unwrap().open.orphan_files, 0);
    emit("restart_reclaim_s1");
    emit("restart_reclaim_s0");
    emit("recover");
    db.close_database().unwrap();
    let _ = File::new; // keep the fixture helper linked in this module
}
