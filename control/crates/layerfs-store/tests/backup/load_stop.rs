//! D4 (stop model follow-up): a load that fails for its own reason keeps
//! that reason when a stop was requested meanwhile; only the stop's own
//! refusal reads as stopped. A load installs as the daemons' user (uid 0 on
//! Linux): under another user it says NOT_RUN.
use layerfs_home::reply::events::Stop;
use layerfs_store::backup::bucket::progress::{observe_stoppable, Progress};
use layerfs_store::backup::bucket::{pieces, Limits, Metadata};
use layerfs_store::backup::copy::{load, object::BINDING, PullFailure};
use layerfs_store::backup::providers::local_folder::LocalFolder;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Requests the transfer's stop as `download` begins, or with its first
/// bytes (`on_bytes`).
struct StopAt {
    stop: Stop,
    on_bytes: bool,
}

impl Progress for StopAt {
    fn begin(&self, phase: &'static str, _total: Option<u64>) {
        if !self.on_bytes && phase == "download" {
            self.stop.request();
        }
    }
    fn add(&self, _bytes: u64) {
        if self.on_bytes {
            self.stop.request();
        }
    }
    fn pieces(&self, _done: u64, _of: u64) {}
}

#[cfg(target_os = "linux")]
#[test]
fn a_full_download_target_reports_local_enospc_before_integrity_failure() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    use layerfs_store::backup::bucket::RemoteError;
    let root = std::env::temp_dir().join(format!("download-full-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    let driver = remote(&root);
    let mut full = fs::OpenOptions::new()
        .write(true)
        .open("/dev/full")
        .unwrap();
    let result = pieces::download(&driver, "x/store.sqlite", &mut full);
    fs::remove_dir_all(root).unwrap();
    assert!(matches!(result, Err(RemoteError::Local(ref e)) if e.contains("os error 28")));
}

/// A local folder remote holding Store copy `x`, whose bytes were changed
/// after its upload recorded their sha256 (same length), so a download of it
/// fails `sha256 mismatch`.
fn remote(root: &Path) -> LocalFolder {
    fs::create_dir_all(root.join("remote")).unwrap();
    let driver = LocalFolder::new(
        &root.join("remote"),
        Limits {
            max_file: 1 << 20,
            max_request: 1 << 20,
            piece_size: 1 << 20,
        },
    )
    .unwrap();
    fs::write(root.join("copy"), vec![7u8; 4096]).unwrap();
    let metadata = Metadata::from([(BINDING.to_owned(), "ab".repeat(16))]);
    pieces::upload(&driver, "x/store.sqlite", &root.join("copy"), &metadata).unwrap();
    fs::write(root.join("remote/objects/x/store.sqlite"), vec![8u8; 4096]).unwrap();
    driver
}

fn load_stopped(driver: &LocalFolder, root: &Path, on_bytes: bool) -> PullFailure {
    let stop = Stop::new();
    let progress = Arc::new(StopAt {
        stop: Stop::from_flag(stop.share()),
        on_bytes,
    });
    let destination = root.join(format!("new-{on_bytes}")).join("store.sqlite");
    observe_stoppable(progress, stop, || load(driver, "x", &destination, [3; 32]))
        .expect_err("the load fails")
}

#[test]
fn a_load_failure_after_a_stop_keeps_its_own_cause() {
    let _gate = crate::FORK_GATE.read().unwrap_or_else(|e| e.into_inner());
    let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("load-stop-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    let driver = remote(&root);
    // the stop's own refusal: asked as the download begins
    let stopped = load_stopped(&driver, &root, false);
    if stopped.cause.contains("must run as user") {
        eprintln!("NOT_RUN: {}", stopped.cause);
        let _ = fs::remove_dir_all(&root);
        return;
    }
    assert!(stopped.stopped, "{stopped}");
    // asked while the bytes arrive: the download ends, then its sha256 does
    // not match, which is the load's own failure, not the stop's
    let failed = load_stopped(&driver, &root, true);
    assert!(failed.cause.contains("sha256 mismatch"), "{failed}");
    assert!(
        !failed.stopped,
        "a sha256 mismatch read as stopped: {failed}"
    );
    fs::remove_dir_all(&root).unwrap();
}
