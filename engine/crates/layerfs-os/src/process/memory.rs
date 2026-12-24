//! Host memory capacity, availability and kernel memory-pressure state.
use std::io;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

/// Kernel-reported or availability-derived host memory pressure level.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum MemoryPressure {
    /// Memory is not constrained.
    Normal,
    /// Kernel or host memory availability indicates moderate pressure.
    Warn,
    /// Kernel or host memory availability indicates severe pressure.
    Critical,
}

/// Snapshot of host physical memory and current pressure state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MemoryInfo {
    /// Total physical RAM in bytes.
    pub total_bytes: u64,
    /// Estimated bytes available without forcing heavy swap or reclaim.
    pub available_bytes: u64,
    /// Current memory pressure classification.
    pub pressure: MemoryPressure,
}

/// Result of waiting on [`PressureMonitor::wait`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PressureWake {
    /// The wait timed out without a trigger or kernel notification.
    Timeout,
    /// Another thread called [`PressureMonitor::wake`].
    Woken,
    /// Kernel memory pressure notification observed with updated level.
    Pressure(MemoryPressure),
}

/// Samples current host physical memory, available bytes and pressure.
pub fn memory_info() -> Option<MemoryInfo> {
    #[cfg(target_os = "macos")]
    {
        super::darwin::host_memory_info()
    }
    #[cfg(target_os = "linux")]
    {
        super::linux::host_memory_info()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        None
    }
}

/// Maps macOS `kern.memorystatus_vm_pressure_level` or
/// `DISPATCH_MEMORYPRESSURE_*` flag bits.
pub fn pressure_from_darwin_level(level: i32) -> MemoryPressure {
    if (level & 4) != 0 || level > 4 {
        MemoryPressure::Critical
    } else if (level & 2) != 0 {
        MemoryPressure::Warn
    } else {
        MemoryPressure::Normal
    }
}

/// Derives a pressure level from total and available RAM ratios.
pub fn pressure_from_ratio(total_bytes: u64, available_bytes: u64) -> MemoryPressure {
    if total_bytes == 0 {
        return MemoryPressure::Normal;
    }
    if available_bytes <= total_bytes / 16 {
        MemoryPressure::Critical
    } else if available_bytes <= (total_bytes / 6) || available_bytes < 512 * 1024 * 1024 {
        MemoryPressure::Warn
    } else {
        MemoryPressure::Normal
    }
}

/// Parses Linux `/proc/meminfo` text into [`MemoryInfo`].
pub fn parse_linux_meminfo(text: &str) -> Option<MemoryInfo> {
    let mut total_kib: Option<u64> = None;
    let mut available_kib: Option<u64> = None;
    let mut free_kib: u64 = 0;
    let mut buffers_kib: u64 = 0;
    let mut cached_kib: u64 = 0;

    for line in text.lines() {
        let Some((key, rest)) = line.split_once(':') else {
            continue;
        };
        let value = rest
            .split_whitespace()
            .next()
            .and_then(|token| token.parse::<u64>().ok());
        let Some(kib) = value else {
            continue;
        };
        match key {
            "MemTotal" => total_kib = Some(kib),
            "MemAvailable" => available_kib = Some(kib),
            "MemFree" => free_kib = kib,
            "Buffers" => buffers_kib = kib,
            "Cached" => cached_kib = kib,
            _ => {}
        }
    }

    let total_bytes = total_kib?.saturating_mul(1024);
    let avail_kib = available_kib.unwrap_or_else(|| {
        free_kib
            .saturating_add(buffers_kib)
            .saturating_add(cached_kib)
    });
    let available_bytes = avail_kib.saturating_mul(1024).min(total_bytes);
    let pressure = pressure_from_ratio(total_bytes, available_bytes);
    Some(MemoryInfo {
        total_bytes,
        available_bytes,
        pressure,
    })
}

#[derive(Default)]
struct SignalState {
    woken: bool,
    pressure: Option<MemoryPressure>,
}

/// Shared signal woken either by [`PressureMonitor::wake`] or a macOS
/// libdispatch memory-pressure notification.
#[derive(Default)]
pub(super) struct PressureSignal {
    state: Mutex<SignalState>,
    changed: Condvar,
}

impl PressureSignal {
    fn wake(&self) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.woken = true;
        self.changed.notify_one();
    }

    #[cfg(target_os = "macos")]
    pub(super) fn notify_pressure(&self, pressure: MemoryPressure) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.pressure = Some(pressure);
        self.changed.notify_one();
    }

    fn take_pending(guard: &mut SignalState) -> Option<PressureWake> {
        if let Some(level) = guard.pressure.take() {
            guard.woken = false;
            Some(PressureWake::Pressure(level))
        } else if guard.woken {
            guard.woken = false;
            Some(PressureWake::Woken)
        } else {
            None
        }
    }
}

/// Interruptible wait handle that wakes on kernel VM pressure (macOS) or
/// [`PressureMonitor::wake`].
pub struct PressureMonitor {
    signal: Arc<PressureSignal>,
    #[cfg(target_os = "macos")]
    _darwin: super::darwin::DarwinPressureSource,
}

impl PressureMonitor {
    /// Creates a new monitor registered for kernel VM pressure events when
    /// supported by this platform.
    pub fn new() -> io::Result<Self> {
        let signal = Arc::new(PressureSignal::default());
        #[cfg(target_os = "macos")]
        let _darwin = super::darwin::DarwinPressureSource::new(Arc::clone(&signal))?;
        Ok(Self {
            signal,
            #[cfg(target_os = "macos")]
            _darwin,
        })
    }

    /// Wakes a waiting [`Self::wait`] call, or marks a wakeup pending for the
    /// next call.
    pub fn wake(&self) -> io::Result<()> {
        self.signal.wake();
        Ok(())
    }

    /// Waits up to `timeout` (or indefinitely if `None`) for a wakeup or
    /// kernel memory pressure event.
    pub fn wait(&self, timeout: Option<Duration>) -> io::Result<PressureWake> {
        let mut guard = self
            .signal
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(ev) = PressureSignal::take_pending(&mut guard) {
            return Ok(ev);
        }
        match timeout {
            None => loop {
                guard = self
                    .signal
                    .changed
                    .wait(guard)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if let Some(ev) = PressureSignal::take_pending(&mut guard) {
                    return Ok(ev);
                }
            },
            Some(limit) => {
                let (mut guard, result) = self
                    .signal
                    .changed
                    .wait_timeout(guard, limit)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if let Some(ev) = PressureSignal::take_pending(&mut guard) {
                    Ok(ev)
                } else if result.timed_out() {
                    Ok(PressureWake::Timeout)
                } else {
                    Ok(PressureWake::Woken)
                }
            }
        }
    }
}
