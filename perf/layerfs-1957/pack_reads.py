#!/usr/bin/env python3
"""Mini benchmark for #1957: batch SQLite dependency pack body reads.

    python3 perf/layerfs-1957/pack_reads.py <main source tree> <change source tree> [<main Commit> <change Commit>]

Compiles a release Rust driver against each source tree's `layerfs-persistence`
crate and measures `PackPersistence::read_packs` over a real SQLite Normal
(`SqlitePersistenceProfile::Normal`, WAL, `synchronous=NORMAL`) monolithic
Store on disk (no mount):
- Setup (`setup` subcommand, unmeasured, once per size in a separate process)
  creates a fresh SQLite Normal Store with N distinct monolithic packs (~4 KiB
  each), closes the writer cleanly, and records the saved pack IDs.
- Measured step (`measure` subcommand, fresh read-only process per arm) opens
  `SqliteHandles::open_read_only` under `SqlitePersistenceProfile::Normal` on
  that exact same Store and times 400 full `read_packs(&ids, &mut out)` calls at:
  - `small`: 8 distinct packs
  - `large`: 256 distinct packs (32x apart)
  - `opposite`: 1 singleton pack (unbatched 1-pack read)
- `time_ms` and `cpu_ms` (via `/proc/self/stat` delta) strictly bracket the
  400-iteration read loop only; diagnostics snapshots and 64-bit FNV-1a parity
  hashing (over `pack_id`, `domain`, `length`, `key`, and `body`) run outside
  the timed loop.
- Reports median wall time, loop CPU, peak RSS (`VmHWM`), post-loop RSS
  (`VmRSS`) of the read-only process alone, disk added, SQLite statement and
  full-scan-step counts per single `read_packs` call, and exact result parity
  across both builds.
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

CASE = "sqlite_pack_body_reads"
GOAL = "time_ms"
SIZES = {"small": 8, "large": 256, "opposite": 1}
ITEM = "pack"
ITEMS_KEY = "packs"
PAIRS = 3
ROUNDS = 400
LIMIT = 120
HERE = Path(__file__).resolve().parent

DRIVER_CARGO = """\
[package]
name = "pack-reads-bench"
version = "0.1.0"
edition = "2021"

[dependencies]
layerfs-content = {{ path = "{src}/core/crates/layerfs-content" }}
layerfs-history = {{ path = "{src}/core/crates/layerfs-history" }}
layerfs-persistence = {{ path = "{src}/engine/crates/layerfs-persistence" }}
layerfs-storage = {{ path = "{src}/core/crates/layerfs-storage" }}
"""

DRIVER_MAIN = r"""
use layerfs_content::{FinalizedObject, ObjectRole};
use layerfs_history::HistoryCatalogConfig;
use layerfs_persistence::{PersistenceConfig, SqliteHandles, SqlitePersistenceProfile};
use layerfs_storage::{port::PackPersistence, Storage, StoragePolicy};
use std::path::PathBuf;
use std::time::Instant;

fn payload(seed: u64, len: usize) -> Vec<u8> {
    let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 0x1957;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 24) as u8
        })
        .collect()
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

fn proc_status_mb(field: &str) -> f64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix(field) {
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

fn file_size_kb(path: &std::path::Path) -> f64 {
    std::fs::metadata(path).map(|m| m.len() as f64 / 1000.0).unwrap_or(0.0)
}

fn fnv1a_update(hash: &mut u64, bytes: &[u8]) {
    for &b in bytes {
        *hash ^= u64::from(b);
        *hash = hash.wrapping_mul(0x1000_0000_01b3);
    }
}

fn run_setup(db_path: &PathBuf, count: usize, ids_path: &PathBuf) {
    let history = HistoryCatalogConfig {
        binding_key: b"pack-reads-bench".to_vec(),
        cursor_key: [57; 32],
        incarnation: 1,
    };
    let writer = SqliteHandles::create(
        PersistenceConfig::sqlite(db_path).with_sqlite_profile(SqlitePersistenceProfile::Normal),
        StoragePolicy::frozen_default(),
        &history,
    )
    .unwrap();
    let storage = Storage::new(writer.storage.clone()).unwrap();
    let mut ids = Vec::with_capacity(count);
    for i in 0..count {
        let bytes = payload(1 + i as u64, 4096);
        let obj = FinalizedObject::new(
            ObjectRole::FileState,
            layerfs_content::object::codec::encode_bytes_object(&bytes).unwrap(),
        )
        .unwrap();
        let save = storage.begin_save().unwrap();
        save.accept(obj.clone()).unwrap();
        save.finish().unwrap();
        let mut loc = Vec::new();
        writer.storage.locate(&[obj.id()], &mut loc).unwrap();
        ids.push(loc[0].pack.pack_id);
    }
    drop(storage);
    drop(writer);
    let body: String = ids.iter().map(|id| format!("{id}\n")).collect();
    std::fs::write(ids_path, body).unwrap();
}

fn run_measure(db_path: &PathBuf, ids_path: &PathBuf, rounds: usize) {
    let ids: Vec<i64> = std::fs::read_to_string(ids_path)
        .unwrap()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| l.trim().parse::<i64>().unwrap())
        .collect();
    let reader = SqliteHandles::open_read_only(
        PersistenceConfig::sqlite(db_path).with_sqlite_profile(SqlitePersistenceProfile::Normal),
        b"pack-reads-bench",
        [57; 32],
    )
    .unwrap();

    let disk0 = file_size_kb(db_path);
    let diag_before = reader.diagnostics().unwrap();
    let mut total_packs = 0usize;
    let mut last_out = Vec::with_capacity(ids.len());

    // Pure timed boundary: only the read_packs calls run inside [t0, t1].
    let cpu0 = self_cpu_ms();
    let t0 = Instant::now();
    for _ in 0..rounds {
        last_out.clear();
        reader.storage.read_packs(&ids, &mut last_out).unwrap();
        total_packs += last_out.len();
    }
    let time_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let cpu_ms = (self_cpu_ms() - cpu0).max(0.0);

    // Outside timed loop: diagnostics delta and 64-bit FNV-1a parity over full descriptors + bodies.
    let diag_after = reader.diagnostics().unwrap();
    let per_call_stmts = (diag_after.statements - diag_before.statements) / rounds as u64;
    let per_call_fullscans =
        (diag_after.fullscan_steps - diag_before.fullscan_steps) / rounds as u64;
    let mut digest = 0xcbf2_9ce4_8422_2325_u64;
    for p in &last_out {
        fnv1a_update(&mut digest, &p.info().pack_id.to_le_bytes());
        fnv1a_update(&mut digest, &[p.info().domain as u8]);
        fnv1a_update(&mut digest, &(p.info().length as u64).to_le_bytes());
        fnv1a_update(&mut digest, p.info().key.as_bytes());
        fnv1a_update(&mut digest, p.body());
    }
    drop(last_out);
    let disk1 = file_size_kb(db_path);
    let peak_mb = proc_status_mb("VmHWM:");
    let idle_mb = proc_status_mb("VmRSS:");

    println!(
        "{{\"same\":\"{digest:016x}:{total_packs}\",\"time_ms\":{time_ms:.3},\"cpu_ms\":{cpu_ms:.3},\"peak_memory_mb\":{peak_mb:.3},\"idle_memory_mb\":{idle_mb:.3},\"disk_kb\":{:.3},\"counts\":{{\"store_sqlite_statements\":{per_call_stmts},\"store_sqlite_full_scan_steps\":{per_call_fullscans}}}}}",
        disk1 - disk0
    );
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("setup") if args.len() == 5 => {
            let db_path = PathBuf::from(&args[2]);
            let count: usize = args[3].parse().unwrap();
            let ids_path = PathBuf::from(&args[4]);
            run_setup(&db_path, count, &ids_path);
        }
        Some("measure") if args.len() == 5 => {
            let db_path = PathBuf::from(&args[2]);
            let ids_path = PathBuf::from(&args[3]);
            let rounds: usize = args[4].parse().unwrap();
            run_measure(&db_path, &ids_path, rounds);
        }
        _ => {
            eprintln!("usage: pack-reads-bench setup <db> <count> <ids> | measure <db> <ids> <rounds>");
            std::process::exit(2);
        }
    }
}
"""


def build_driver(src_tree: Path, work_dir: Path, label: str) -> Path:
    proj = work_dir / f"driver-{label}"
    (proj / "src").mkdir(parents=True, exist_ok=True)
    (proj / "Cargo.toml").write_text(DRIVER_CARGO.format(src=str(src_tree.resolve())))
    (proj / "src" / "main.rs").write_text(DRIVER_MAIN)
    lock_src = src_tree / "Cargo.lock"
    if lock_src.exists():
        shutil.copy2(lock_src, proj / "Cargo.lock")
    target = work_dir / f"target-{label}"
    env = {**os.environ, "CARGO_TARGET_DIR": str(target)}
    cmd = ["cargo", "build", "--release", "--offline", "-j", "16", "--manifest-path", str(proj / "Cargo.toml")]
    r = subprocess.run(cmd, env=env, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True)
    if r.returncode != 0:
        raise RuntimeError(f"driver build failed ({r.returncode}):\n{r.stderr}")
    return target / "release" / "pack-reads-bench"


def setup_store(binary: Path, work_dir: Path, name: str, pack_count: int) -> tuple[Path, Path]:
    root = work_dir / f"store-{name}"
    root.mkdir(parents=True, exist_ok=True)
    db = root / "store.sqlite"
    ids = root / "ids.txt"
    subprocess.check_call([str(binary), "setup", str(db), str(pack_count), str(ids)], timeout=LIMIT)
    return db, ids


def measure(binary: Path, db: Path, ids: Path) -> dict:
    out = subprocess.check_output(
        [str(binary), "measure", str(db), str(ids), str(ROUNDS)],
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
    work = Path(tempfile.mkdtemp(prefix="lfs-drv-1957-", dir=base_tmp))
    try:
        bin_main = build_driver(trees[0], work, "main")
        bin_change = bin_main if same_tree else build_driver(trees[1], work, "change")
        binaries = [bin_main, bin_change]
        result, began = {}, time.monotonic()
        for name, size in SIZES.items():
            db, ids = setup_store(bin_main, work, name, size)
            runs = [[], []]
            for pair in range(PAIRS):
                for arm in (0, 1) if pair % 2 == 0 else (1, 0):
                    if time.monotonic() - began > LIMIT:
                        sys.exit(f"stopped: over {LIMIT} seconds")
                    runs[arm].append(measure(binaries[arm], db, ids))
                    if runs[arm][-1]["same"] != runs[0][0]["same"]:
                        sys.exit(f"stopped: {name} gives different results")
            numbers = [k for k in runs[0][0] if k not in ("counts", "same")]
            pairs = {
                k: [[round(a[k], 1) + 0.0, round(b[k], 1) + 0.0] for a, b in zip(*runs)]
                for k in numbers
            }
            first = [arm[0]["counts"] for arm in runs]
            result[name] = {
                ITEMS_KEY: size,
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
        [[f"{name}: {SIZES[name]:,} {ITEM}s"] + [cell(k, *result[name][k]) for k in numbers] for name in order],
    )
    kept = list(result["large"]["counts"].keys())
    table(
        ["Count", "Small", "Large", f"For each {ITEM}"],
        [
            [k]
            + [f"{a:,} → {b:,}" for a, b in (result["small"]["counts"][k], result["large"]["counts"][k])]
            + [" → ".join(f"{n / SIZES['large']:.2f}" for n in result["large"]["counts"][k])]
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
            "store": "sqlite (Normal, monolithic pack layout)",
            "cache_state": f"closed SQLite Normal Store created once per size; fresh read-only process per arm (warm OS page cache; warm SQLite connection page/statement cache across {ROUNDS} repeated read_packs calls)",
            "warnings": ["the machine was busy"] if busy else [],
        },
        **result,
    }
    path.write_text(json.dumps(whole, indent=2) + "\n")


if __name__ == "__main__":
    main(sys.argv[1:])
