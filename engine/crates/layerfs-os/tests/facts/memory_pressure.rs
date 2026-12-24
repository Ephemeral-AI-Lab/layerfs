//! Host RAM, pressure classification, and interruptible kernel pressure
//! waiting (`layerfs_os::process`).
use layerfs_os::process::{
    memory_info, parse_linux_meminfo, pressure_from_darwin_level, MemoryPressure, PressureMonitor,
    PressureWake,
};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn memory_info_reports_positive_total_and_bounded_available() {
    let info = memory_info().expect("host memory_info should succeed");
    assert!(info.total_bytes > 0);
    assert!(info.available_bytes <= info.total_bytes);
}

#[test]
fn darwin_pressure_level_maps_xnu_flags() {
    assert_eq!(pressure_from_darwin_level(0), MemoryPressure::Normal);
    assert_eq!(pressure_from_darwin_level(1), MemoryPressure::Normal);
    assert_eq!(pressure_from_darwin_level(2), MemoryPressure::Warn);
    assert_eq!(pressure_from_darwin_level(4), MemoryPressure::Critical);
    assert_eq!(pressure_from_darwin_level(6), MemoryPressure::Critical);
}

#[test]
fn linux_meminfo_parser_handles_levels_and_fallback() {
    let normal = "\
MemTotal:       16777216 kB
MemFree:          524288 kB
MemAvailable:    8388608 kB
";
    let parsed = parse_linux_meminfo(normal).unwrap();
    assert_eq!(parsed.total_bytes, 16 * 1024 * 1024 * 1024);
    assert_eq!(parsed.available_bytes, 8 * 1024 * 1024 * 1024);
    assert_eq!(parsed.pressure, MemoryPressure::Normal);

    let warn = "\
MemTotal:       16777216 kB
MemAvailable:    2097152 kB
";
    assert_eq!(
        parse_linux_meminfo(warn).unwrap().pressure,
        MemoryPressure::Warn
    );

    let critical = "\
MemTotal:       16777216 kB
MemAvailable:     524288 kB
";
    assert_eq!(
        parse_linux_meminfo(critical).unwrap().pressure,
        MemoryPressure::Critical
    );

    let fallback = "\
MemTotal:        4194304 kB
MemFree:         1048576 kB
Buffers:          524288 kB
Cached:           524288 kB
";
    let fb = parse_linux_meminfo(fallback).unwrap();
    assert_eq!(fb.available_bytes, 2 * 1024 * 1024 * 1024);
    assert_eq!(fb.pressure, MemoryPressure::Normal);
}

#[test]
fn pressure_monitor_wakes_and_blocks_without_spinning() {
    let monitor = Arc::new(PressureMonitor::new().expect("PressureMonitor::new"));

    // Drain at most one initial level-triggered VM pressure note on macOS.
    let _ = monitor.wait(Some(Duration::from_millis(5))).unwrap();

    // Subsequent timeout wait must actually wait rather than busy-spinning.
    let start = Instant::now();
    let timeout_wake = monitor.wait(Some(Duration::from_millis(25))).unwrap();
    assert_eq!(timeout_wake, PressureWake::Timeout);
    assert!(
        start.elapsed() >= Duration::from_millis(10),
        "wait returned too fast: {:?}",
        start.elapsed()
    );

    // Pre-wait wake is delivered without blocking.
    monitor.wake().unwrap();
    let pre_wake = monitor.wait(Some(Duration::from_secs(2))).unwrap();
    assert_ne!(pre_wake, PressureWake::Timeout);

    // Cross-thread wake interrupts a sleeping wait promptly.
    let waker = Arc::clone(&monitor);
    let handle = std::thread::Builder::new()
        .name("test-pressure-wake".to_owned())
        .spawn(move || {
            std::thread::sleep(Duration::from_millis(15));
            waker.wake().unwrap();
        })
        .unwrap();
    let wake_start = Instant::now();
    let woken = monitor.wait(Some(Duration::from_secs(2))).unwrap();
    assert_ne!(woken, PressureWake::Timeout);
    assert!(wake_start.elapsed() < Duration::from_secs(1));
    handle.join().unwrap();
}
