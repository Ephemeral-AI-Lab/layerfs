//! Opt-in per-export NFS profiling, enabled when `LAYERFS_NFS_PROFILE=1`.
use crate::procedures::{mount, program};
use layerfs_vfs::requests::phase::{Phase, Phases, PHASES};
use std::{
    fmt::Write,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, OnceLock,
    },
    time::Instant,
};

const MOUNT_NAMES: [&str; 6] = ["MNT_NULL", "MNT", "DUMP", "UMNT", "UMNTALL", "EXPORT"];
const SAMPLE_CAP: usize = 65_536;

pub fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("LAYERFS_NFS_PROFILE").as_deref() == Ok("1"))
}

pub struct Profile {
    nfs_samples: [Mutex<Vec<u32>>; 22],
    mount_samples: [Mutex<Vec<u32>>; 6],
    pub phases: Arc<Phases>,
    pub connections_accepted: AtomicU64,
    pub connections_active: AtomicU64,
    pub connections_max: AtomicU64,
    pub read_calls: AtomicU64,
    pub read_ns: AtomicU64,
    pub write_calls: AtomicU64,
    pub write_ns: AtomicU64,
    pub tickets_calls: AtomicU64,
    pub tickets_ns: AtomicU64,
    pub parse_ns: AtomicU64,
    pub read_bytes: AtomicU64,
    pub write_bytes: AtomicU64,
}

impl Default for Profile {
    fn default() -> Self {
        Self {
            nfs_samples: std::array::from_fn(|_| Mutex::new(Vec::new())),
            mount_samples: std::array::from_fn(|_| Mutex::new(Vec::new())),
            phases: Arc::new(Phases::default()),
            connections_accepted: AtomicU64::new(0),
            connections_active: AtomicU64::new(0),
            connections_max: AtomicU64::new(0),
            read_calls: AtomicU64::new(0),
            read_ns: AtomicU64::new(0),
            write_calls: AtomicU64::new(0),
            write_ns: AtomicU64::new(0),
            tickets_calls: AtomicU64::new(0),
            tickets_ns: AtomicU64::new(0),
            parse_ns: AtomicU64::new(0),
            read_bytes: AtomicU64::new(0),
            write_bytes: AtomicU64::new(0),
        }
    }
}

impl Profile {
    pub fn connection_open(&self) {
        if !enabled() {
            return;
        }
        self.connections_accepted.fetch_add(1, Ordering::Relaxed);
        let active = self.connections_active.fetch_add(1, Ordering::Relaxed) + 1;
        let mut max = self.connections_max.load(Ordering::Relaxed);
        while active > max {
            match self.connections_max.compare_exchange_weak(
                max,
                active,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(cur) => max = cur,
            }
        }
    }

    pub fn connection_close(&self) {
        if !enabled() {
            return;
        }
        self.connections_active.fetch_sub(1, Ordering::Relaxed);
    }

    pub fn record_proc(&self, prog: u32, proc_id: u32, started: Instant) {
        if !enabled() {
            return;
        }
        let us = started.elapsed().as_micros().min(u32::MAX as u128) as u32;
        let slot = match prog {
            program::PROGRAM => self.nfs_samples.get(proc_id as usize),
            mount::PROGRAM => self.mount_samples.get(proc_id as usize),
            _ => None,
        };
        if let Some(lock) = slot {
            let mut guard = lock.lock().unwrap_or_else(|p| p.into_inner());
            if guard.len() < SAMPLE_CAP {
                guard.push(us);
            }
        }
    }

    pub fn add_read(&self, started: Instant, bytes: usize) {
        if !enabled() {
            return;
        }
        self.read_calls.fetch_add(1, Ordering::Relaxed);
        self.read_ns.fetch_add(
            started.elapsed().as_nanos().min(u64::MAX as u128) as u64,
            Ordering::Relaxed,
        );
        self.read_bytes.fetch_add(bytes as u64, Ordering::Relaxed);
    }

    pub fn add_write(&self, started: Instant, bytes: usize) {
        if !enabled() {
            return;
        }
        self.write_calls.fetch_add(1, Ordering::Relaxed);
        self.write_ns.fetch_add(
            started.elapsed().as_nanos().min(u64::MAX as u128) as u64,
            Ordering::Relaxed,
        );
        self.write_bytes.fetch_add(bytes as u64, Ordering::Relaxed);
    }

    pub fn add_tickets(&self, started: Instant, count: usize) {
        if !enabled() || count == 0 {
            return;
        }
        self.tickets_calls
            .fetch_add(count as u64, Ordering::Relaxed);
        self.tickets_ns.fetch_add(
            started.elapsed().as_nanos().min(u64::MAX as u128) as u64,
            Ordering::Relaxed,
        );
    }

    pub fn add_parse(&self, started: Instant) {
        if !enabled() {
            return;
        }
        self.parse_ns.fetch_add(
            started.elapsed().as_nanos().min(u64::MAX as u128) as u64,
            Ordering::Relaxed,
        );
    }

    pub fn format(&self, counters: &[crate::Count]) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "=== LAYERFS_NFS_PROFILE ===\nconnections: accepted={} max_concurrent={}",
            self.connections_accepted.load(Ordering::Relaxed),
            self.connections_max.load(Ordering::Relaxed),
        );
        let _ = writeln!(
            out,
            "rpc_io: read_calls={} read_ms={:.2} read_bytes={} write_calls={} write_ms={:.2} write_bytes={} parse_ms={:.2} tickets={} tickets_ms={:.2}",
            self.read_calls.load(Ordering::Relaxed),
            self.read_ns.load(Ordering::Relaxed) as f64 / 1e6,
            self.read_bytes.load(Ordering::Relaxed),
            self.write_calls.load(Ordering::Relaxed),
            self.write_ns.load(Ordering::Relaxed) as f64 / 1e6,
            self.write_bytes.load(Ordering::Relaxed),
            self.parse_ns.load(Ordering::Relaxed) as f64 / 1e6,
            self.tickets_calls.load(Ordering::Relaxed),
            self.tickets_ns.load(Ordering::Relaxed) as f64 / 1e6,
        );
        let _ = writeln!(
            out,
            "{:<14} {:>8} {:>10} {:>8} {:>8} {:>8} {:>8} {:>8}",
            "PROC", "CALLS", "TOTAL_MS", "AVG_US", "P50_US", "P95_US", "P99_US", "MAX_US"
        );
        for c in counters {
            let samples = self.samples_for(c.procedure);
            let (p50, p95, p99, max) = percentiles(samples);
            let avg = if c.calls > 0 {
                (c.nanoseconds as f64 / c.calls as f64) / 1e3
            } else {
                0.0
            };
            let _ = writeln!(
                out,
                "{:<14} {:>8} {:>10.2} {:>8.1} {:>8} {:>8} {:>8} {:>8}",
                c.procedure,
                c.calls,
                c.nanoseconds as f64 / 1e6,
                avg,
                p50,
                p95,
                p99,
                max,
            );
        }
        let counts = self.phases.counts();
        let nanos = self.phases.nanos();
        let _ = writeln!(out, "--- VFS PHASES ---");
        for i in 0..PHASES {
            if counts[i] > 0 {
                let _ = writeln!(
                    out,
                    "  {:<18} calls={:<8} total_ms={:<10.2} avg_us={:.1}",
                    Phase::NAMES[i],
                    counts[i],
                    nanos[i] as f64 / 1e6,
                    (nanos[i] as f64 / counts[i] as f64) / 1e3,
                );
            }
        }
        out
    }

    fn samples_for(&self, name: &str) -> Vec<u32> {
        if let Some(idx) = program::PROCEDURES.iter().position(|n| *n == name) {
            return self.nfs_samples[idx]
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
        }
        if let Some(idx) = MOUNT_NAMES.iter().position(|n| *n == name) {
            return self.mount_samples[idx]
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
        }
        Vec::new()
    }
}

fn percentiles(mut samples: Vec<u32>) -> (u32, u32, u32, u32) {
    if samples.is_empty() {
        return (0, 0, 0, 0);
    }
    samples.sort_unstable();
    let at = |pct: usize| samples[(samples.len() - 1) * pct / 100];
    (at(50), at(95), at(99), *samples.last().unwrap_or(&0))
}
