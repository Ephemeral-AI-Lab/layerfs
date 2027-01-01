mod files;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod inspect_admission;
mod machine_files;
#[cfg(feature = "machine")]
mod machine_network;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod machine_stats;
mod root_files;
mod run_root_layout;
#[path = "../../../layerfs-machine/tests/support/shortened.rs"]
mod shortened;
mod space;

use std::time::{Duration, Instant};

/// The soft budget and the deadline of the tests that shorten them.
pub const SOFT_NOW: Duration = Duration::from_millis(1_500);
pub const HARD_NOW: Duration = Duration::from_millis(2_250);
pub const SHORT: (&str, u64) = ("LAYERFS_TEST_INSPECT_SOFT_MS", 1_500);

/// The inspect permits and helpers are the process's, which every module of
/// this binary shares (one binary since #828): a test that takes a permit or
/// waits for the helpers holds this turn.
fn permits() -> std::sync::MutexGuard<'static, ()> {
    static PERMITS: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let guard = PERMITS.lock().unwrap_or_else(|poison| poison.into_inner());
    // A timed-out request can leave a helper holding a permit after its test ends.
    let started = Instant::now();
    while layerfs_inspect::running() != 0 {
        assert!(started.elapsed() < Duration::from_secs(15), "helpers");
        std::thread::sleep(Duration::from_millis(10));
    }
    guard
}
