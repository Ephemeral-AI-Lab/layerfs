#[cfg(any(target_os = "linux", target_os = "macos"))]
mod doctor_748;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod doctor_749;
mod doctor_broken_workspace;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod doctor_remedy_proofs;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod inspect_admission;
#[cfg(feature = "machine")]
mod machine_network;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod machine_stats;
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[allow(dead_code)]
#[path = "../../../layerfs-machine/tests/support/shortened.rs"]
mod shortened;
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "../support/store_holders.rs"]
mod store_holders;

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn inspect_serial() -> std::sync::MutexGuard<'static, ()> {
    static PROCESS: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let guard = PROCESS.lock().unwrap_or_else(|poison| poison.into_inner());
    let started = std::time::Instant::now();
    while layerfs_inspect::running() != 0 {
        assert!(
            started.elapsed() < std::time::Duration::from_secs(15),
            "earlier inspect helpers did not finish"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    guard
}
