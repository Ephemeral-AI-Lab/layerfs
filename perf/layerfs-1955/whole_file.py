#!/usr/bin/env python3
"""Mini benchmark for #1955: remove the intermediate whole-file construction allocation.

    python3 perf/layerfs-1955/whole_file.py <main source tree> <change source tree> [<main Commit> <change Commit>]

Compiles a release Rust driver against each source tree's `layerfs-content`
crate with a thin counting `#[global_allocator]` over `std::alloc::System` to
measure exact construction wall time, loop CPU, heap allocations, allocated
bytes, peak live construction bytes, and process peak RSS (`VmHWM`) for
`construct_bytes` into a discarding `FinalizedConsumer`:
- `small`: 64 files x 131,071 bytes (default cutoff - 1, 20 rounds = 1,280 files)
- `large`: 640 files x 1,048,575 bytes (1 MiB policy cutoff - 1, 2 rounds = 1,280 files)
- `opposite`: 64 files x 131,072 bytes (default cutoff -> Chunked, 5 rounds = 320 files)
"""
import json
import os
import platform
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from statistics import median

CASE = "whole_file_construction"
GOAL = "time_ms"
SIZES = {
    "small": (64, 131_071, 131_072, 20),
    "large": (640, 1_048_575, 1_048_576, 2),
    "opposite": (64, 131_072, 131_072, 5),
}
ITEM = "file"
ITEMS_KEY = "files"
PAIRS = 3
LIMIT = 180
HERE = Path(__file__).resolve().parent

DRIVER_CARGO = """\
[package]
name = "whole-file-bench"
version = "0.1.0"
edition = "2021"

[dependencies]
layerfs-content = {{ path = "{src}/core/crates/layerfs-content" }}
layerfs-telemetry = {{ path = "{src}/core/crates/layerfs-telemetry" }}
"""

DRIVER_MAIN = r"""
use layerfs_content::{
    construct_bytes, ConstructionPolicy, ContentResult, FinalizedConsumer, FinalizedObject,
};
use layerfs_telemetry::timer::Timing;
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Instant;

struct CountingAlloc;

static TRACKING: AtomicBool = AtomicBool::new(false);
static ALLOC_COUNT: AtomicUsize = AtomicUsize::new(0);
static ALLOC_BYTES: AtomicUsize = AtomicUsize::new(0);
static LIVE_BYTES: AtomicUsize = AtomicUsize::new(0);
static PEAK_LIVE: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = System.alloc(layout);
        if !ptr.is_null() && TRACKING.load(Ordering::Relaxed) {
            let n = layout.size();
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(n, Ordering::Relaxed);
            let live = LIVE_BYTES.fetch_add(n, Ordering::Relaxed) + n;
            let mut prev = PEAK_LIVE.load(Ordering::Relaxed);
            while live > prev {
                match PEAK_LIVE.compare_exchange_weak(
                    prev,
                    live,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => break,
                    Err(actual) => prev = actual,
                }
            }
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if TRACKING.load(Ordering::Relaxed) {
            LIVE_BYTES.fetch_sub(layout.size(), Ordering::Relaxed);
        }
        System.dealloc(ptr, layout);
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let out = System.realloc(ptr, layout, new_size);
        if !out.is_null() && TRACKING.load(Ordering::Relaxed) {
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
            if new_size >= layout.size() {
                let delta = new_size - layout.size();
                ALLOC_BYTES.fetch_add(delta, Ordering::Relaxed);
                let live = LIVE_BYTES.fetch_add(delta, Ordering::Relaxed) + delta;
                let mut prev = PEAK_LIVE.load(Ordering::Relaxed);
                while live > prev {
                    match PEAK_LIVE.compare_exchange_weak(
                        prev,
                        live,
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                    ) {
                        Ok(_) => break,
                        Err(actual) => prev = actual,
                    }
                }
            } else {
                LIVE_BYTES.fetch_sub(layout.size() - new_size, Ordering::Relaxed);
            }
        }
        out
    }
}

#[global_allocator]
static ALLOC: CountingAlloc = CountingAlloc;

struct DigestConsumer {
    hash: u64,
    objects: u64,
}

impl FinalizedConsumer for DigestConsumer {
    fn accept(&mut self, object: FinalizedObject) -> ContentResult<()> {
        self.objects += 1;
        for &b in object.id().as_bytes() {
            self.hash ^= u64::from(b);
            self.hash = self.hash.wrapping_mul(0x1000_0000_01b3);
        }
        Ok(())
    }
}

fn self_cpu_ms() -> f64 {
    let stat = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
    let Some(rest) = stat.rsplit_once(')').map(|(_, r)| r) else {
        return 0.0;
    };
    let fields: Vec<&str> = rest.split_whitespace().collect();
    let utime: u64 = fields.get(11).and_then(|s| s.parse().ok()).unwrap_or(0);
    let stime: u64 = fields.get(12).and_then(|s| s.parse().ok()).unwrap_or(0);
    (utime + stime) as f64 * 10.0
}

fn vm_hwm_mb() -> f64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmHWM:") {
            let kib: f64 = rest
                .split_whitespace()
                .next()
                .and_then(|v| v.parse().ok())
                .unwrap_or(0.0);
            return kib * 1024.0 / 1_000_000.0;
        }
    }
    0.0
}

fn make_payload(seed: u64, len: usize) -> Vec<u8> {
    let mut s = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 0x1955;
    let mut out = vec![0u8; len];
    for chunk in out.chunks_exact_mut(8) {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        chunk.copy_from_slice(&s.to_le_bytes());
    }
    for b in out.chunks_exact_mut(8).into_remainder() {
        s ^= s << 13;
        *b = s as u8;
    }
    out
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 5 {
        eprintln!("usage: whole-file-bench <files> <len> <cutoff> <rounds>");
        std::process::exit(2);
    }
    let files: usize = args[1].parse().unwrap();
    let len: usize = args[2].parse().unwrap();
    let cutoff: u64 = args[3].parse().unwrap();
    let rounds: usize = args[4].parse().unwrap();

    let policy = ConstructionPolicy::new(cutoff, 8, 4);
    policy.validated().unwrap();
    let capacities = policy.capacities();

    // Unmeasured setup: prepare 8 distinct input payloads (cycled across files so
    // setup RSS stays small and symmetric while inputs stay realistic).
    let inputs: Vec<Vec<u8>> = (0..8).map(|i| make_payload(1 + i as u64, len)).collect();

    let mut consumer = DigestConsumer {
        hash: 0xcbf2_9ce4_8422_2325,
        objects: 0,
    };

    ALLOC_COUNT.store(0, Ordering::SeqCst);
    ALLOC_BYTES.store(0, Ordering::SeqCst);
    LIVE_BYTES.store(0, Ordering::SeqCst);
    PEAK_LIVE.store(0, Ordering::SeqCst);

    let cpu0 = self_cpu_ms();
    TRACKING.store(true, Ordering::SeqCst);
    let t0 = Instant::now();
    for _ in 0..rounds {
        for i in 0..files {
            let bytes = &inputs[i % inputs.len()];
            Timing::disabled("bench", |scope| {
                construct_bytes(policy, &capacities, bytes, &mut consumer, scope.child("content"))
            })
            .0
            .unwrap();
        }
    }
    let time_ms = t0.elapsed().as_secs_f64() * 1000.0;
    TRACKING.store(false, Ordering::SeqCst);
    let cpu_ms = (self_cpu_ms() - cpu0).max(0.0);

    let total_files = (files * rounds) as u64;
    let allocs = ALLOC_COUNT.load(Ordering::SeqCst) as u64;
    let alloc_kb = ALLOC_BYTES.load(Ordering::SeqCst) as u64 / 1000;
    let peak_live_kb = PEAK_LIVE.load(Ordering::SeqCst) as u64 / 1000;
    let peak_mb = vm_hwm_mb();

    println!(
        "{{\"same\":\"{:016x}:{}\",\"time_ms\":{time_ms:.3},\"cpu_ms\":{cpu_ms:.3},\"peak_memory_mb\":{peak_mb:.3},\"idle_memory_mb\":0.0,\"disk_kb\":0.0,\"counts\":{{\"allocations\":{allocs},\"allocated_kb\":{alloc_kb},\"peak_live_kb\":{peak_live_kb},\"files_constructed\":{total_files}}}}}",
        consumer.hash, consumer.objects
    );
}
"""


def build_driver(src_tree: Path, work_dir: Path, label: str) -> Path:
    proj = work_dir / f"driver-{label}"
    (proj / "src").mkdir(parents=True, exist_ok=True)
    (proj / "Cargo.toml").write_text(DRIVER_CARGO.format(src=str(src_tree.resolve())))
    (proj / "src" / "main.rs").write_text(DRIVER_MAIN)
    target = work_dir / f"target-{label}"
    env = {**os.environ, "CARGO_TARGET_DIR": str(target)}
    r = subprocess.run(
        ["cargo", "build", "--release", "-j", "16", "--manifest-path", str(proj / "Cargo.toml")],
        env=env,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
        text=True,
    )
    if r.returncode != 0:
        raise RuntimeError(f"driver build failed ({r.returncode}):\n{r.stderr}")
    return target / "release" / "whole-file-bench"


def measure(binary: Path, spec: tuple) -> dict:
    files, length, cutoff, rounds = spec
    out = subprocess.check_output(
        [str(binary), str(files), str(length), str(cutoff), str(rounds)],
        text=True,
        timeout=LIMIT,
    ).strip()
    return json.loads(out)


def cell(key, main_val, change_val):
    percent = f" ({(change_val - main_val) / main_val * 100:+.0f}%)" if main_val else ""
    text = f"{main_val:,.1f} → {change_val:,.1f}{percent}"
    return f"**{text}**" if key == GOAL else text


def table(head, rows):
    print("| " + " | ".join(head) + " |\n| --- |" + " ---: |" * (len(head) - 1))
    for row in rows:
        print("| " + " | ".join(row) + " |")
    print()


def main(words):
    if len(words) not in (2, 4):
        sys.exit(__doc__)
    trees = [Path(w).resolve() for w in words[:2]]
    same_tree = trees[0] == trees[1]
    busy = os.getloadavg()[0] > (os.cpu_count() or 1) / 2
    base_tmp = "/var/tmp" if Path("/var/tmp").exists() else "/tmp"
    work = Path(tempfile.mkdtemp(prefix="lfs-drv-1955-", dir=base_tmp))
    try:
        bin_main = build_driver(trees[0], work, "main")
        bin_change = bin_main if same_tree else build_driver(trees[1], work, "change")
        binaries = [bin_main, bin_change]
        result, began = {}, time.monotonic()
        for name, spec in SIZES.items():
            runs = [[], []]
            for pair in range(PAIRS):
                for arm in (0, 1) if pair % 2 == 0 else (1, 0):
                    if time.monotonic() - began > LIMIT:
                        sys.exit(f"stopped: over {LIMIT} seconds")
                    runs[arm].append(measure(binaries[arm], spec))
                    if runs[arm][-1]["same"] != runs[0][0]["same"]:
                        sys.exit(f"stopped: {name} gives different results")
            numbers = [k for k in runs[0][0] if k not in ("counts", "same")]
            pairs = {
                k: [[round(a[k], 1) + 0.0, round(b[k], 1) + 0.0] for a, b in zip(*runs)]
                for k in numbers
            }
            first = [arm[0]["counts"] for arm in runs]
            result[name] = {
                ITEMS_KEY: spec[0] * spec[3],
                "payload_bytes": spec[1],
                **{k: [round(median(p[arm] for p in pairs[k]), 1) for arm in (0, 1)] for k in numbers},
                "pairs": pairs,
                "counts": {k: [c.get(k) for c in first] for k in {**first[0], **first[1]}},
            }
    finally:
        shutil.rmtree(work, ignore_errors=True)

    names = {
        "time_ms": "Time, ms",
        "cpu_ms": "CPU, ms",
        "peak_memory_mb": "Peak memory, MB",
        "idle_memory_mb": "Idle memory, MB",
        "disk_kb": "Disk added, KB",
    }
    order = ["large", "small", "opposite"]
    table(
        [CASE] + [names[k] for k in numbers],
        [
            [f"{name}: {SIZES[name][0] * SIZES[name][3]:,} {ITEM}s ({SIZES[name][1]:,} B)"]
            + [cell(k, *result[name][k]) for k in numbers]
            for name in order
        ],
    )
    kept = list(result["large"]["counts"].keys())
    table(
        ["Count", "Small", "Large", f"For each {ITEM}"],
        [
            [k]
            + [f"{a:,} → {b:,}" for a, b in (result["small"]["counts"][k], result["large"]["counts"][k])]
            + [" → ".join(f"{n / (SIZES['large'][0] * SIZES['large'][3]):.2f}" for n in result["large"]["counts"][k])]
            for k in kept
        ],
    )
    print(f"Same results on both builds. Took {time.monotonic() - began:.1f} s.")
    if busy:
        print("The machine was busy: say so in the pull request.")
    if same_tree:
        print("The same build twice: these differences are noise. result.json is not written.")
        return

    path = HERE / "result.json"
    whole = json.loads(path.read_text()) if path.exists() else {"cases": {}}
    whole["main"], whole["change"] = words[2:] if len(words) == 4 else ["main", "change"]
    whole["cases"].setdefault(CASE, {})["no_mount"] = {
        "goal": GOAL,
        "env": {
            "os": platform.platform(terse=True),
            "cpu": f"{platform.machine()}, {os.cpu_count()} cores",
            "store": "none (in-memory layerfs-content construction; SQLite Normal unused)",
            "cache_state": "fresh process per run; 8 pre-built payload buffers constructed into a discarding consumer",
            "warnings": ["the machine was busy"] if busy else [],
        },
        **result,
    }
    path.write_text(json.dumps(whole, indent=2) + "\n")


if __name__ == "__main__":
    main(sys.argv[1:])
