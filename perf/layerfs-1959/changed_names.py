#!/usr/bin/env python3
"""Mini benchmark for #1959: batch changed-name kind fallback across sealed generations.

    python3 perf/layerfs-1959/changed_names.py <main_tree> <change_tree> [<main_commit> <change_commit>]

Builds a tiny release Rust driver against each exported LayerFS tree's
`engine/crates/layerfs-overlay` crate (reusing a scratch Cargo target dir),
then runs 3 alternating pairs on throwaway overlay SQLite databases:
- `small`: 512 sealed changed names whose inode rows live in the active generation
- `large`: 5,120 sealed changed names (10x larger) whose inode rows live in active
- `opposite`: 1 changed name without a sealed generation (unsealed fast path)

Reports median wall time, CPU time, peak memory (`VmHWM`), disk added, exact
`DatabaseWork` statement counts (`overlay_capture_statements`,
`overlay_inode_statements`, `overlay_sqlite_statements`, `overlay_full_scan_steps`),
and verifies byte-identical answers across both builds.
"""
import json
import os
import platform
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path
from statistics import median

CASE = "overlay_changed_names_fallback"
GOAL = "time_ms"
SIZES = {"small": 512, "large": 5120, "opposite": 1}
ITEM = "name"
ITEMS_KEY = "names"

PAIRS = 3
LIMIT = 120
HERE = Path(__file__).resolve().parent

DRIVER_RS = r"""
use layerfs_overlay::{
    Binding, Changes, DirectoryEntryChange, Inode, InodeKind, Overlay, ProfileConfig,
    StatementKind, CHANGED_ROWS,
};
use std::env;
use std::path::PathBuf;
use std::time::Instant;

fn bind(parent: u64, name: String, serial: u64) -> DirectoryEntryChange {
    DirectoryEntryChange {
        parent,
        name: name.into_bytes(),
        binding: Binding::Bound {
            serial,
            inherited: false,
        },
    }
}

fn file_inode(serial: u64) -> Inode {
    Inode {
        serial,
        kind: InodeKind::File,
        mode: 0o644,
        mtime_seconds: 1,
        mtime_nanoseconds: 2,
        nlink: 1,
        size: 0,
        inherited_cutoff: 0,
        born: 0,
        entries: 0,
    }
}

fn fnv1a_update(hash: &mut u64, bytes: &[u8]) {
    for &b in bytes {
        *hash ^= u64::from(b);
        *hash = hash.wrapping_mul(0x100000001b3);
    }
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() != 4 {
        eprintln!("usage: driver <db_path> <count> <sealed:0|1>");
        std::process::exit(2);
    }
    let db_path = PathBuf::from(&args[1]);
    let count: usize = args[2].parse().unwrap();
    let sealed: bool = args[3] == "1";

    let db = Overlay::create(&db_path, ProfileConfig::default()).unwrap();
    db.open_workspace([5; 32]).unwrap();
    let source = db.acquire_base_source(1).unwrap();

    // Setup (unmeasured): bind `count` names in gen 1 (respecting COMPOUND_DIRECTORY_ENTRIES=2);
    // if `sealed`, capture gen 1 and write all `count` inode rows in gen 2 so every name's kind
    // lives in the other generation. For unsealed (`opposite`), write both in gen 1.
    for chunk_start in (0..count).step_by(2) {
        let chunk_end = (chunk_start + 2).min(count);
        let entries: Vec<_> = (chunk_start..chunk_end)
            .map(|i| bind(1, format!("f_{i:06}"), 1000 + i as u64))
            .collect();
        let pub_id = db
            .apply(
                source,
                &Changes {
                    directory_entries: entries,
                    ..Changes::default()
                },
            )
            .unwrap();
        db.reply_attempted(pub_id).unwrap();
        if !sealed {
            let inodes: Vec<_> = (chunk_start..chunk_end)
                .map(|i| file_inode(1000 + i as u64))
                .collect();
            let pub_id = db
                .apply(
                    source,
                    &Changes {
                        inodes,
                        ..Changes::default()
                    },
                )
                .unwrap();
            db.reply_attempted(pub_id).unwrap();
        }
    }

    let capture = if sealed {
        let cap = db.capture().unwrap();
        for chunk_start in (0..count).step_by(2) {
            let chunk_end = (chunk_start + 2).min(count);
            let inodes: Vec<_> = (chunk_start..chunk_end)
                .map(|i| file_inode(1000 + i as u64))
                .collect();
            let pub_id = db
                .apply(
                    source,
                    &Changes {
                        inodes,
                        ..Changes::default()
                    },
                )
                .unwrap();
            db.reply_attempted(pub_id).unwrap();
        }
        Some(cap)
    } else {
        None
    };

    let size_before = std::fs::metadata(&db_path).map(|m| m.len()).unwrap_or(0);
    let diag_before = db.diagnostics();
    let t0 = Instant::now();

    // Repeat full scan 50x at every size so measured wall time exceeds the 5 ms floor
    // with crisp signal while keeping runtime under 1 second.
    let repeats = 50usize;
    let mut digest = 0xcbf29ce484222325u64;
    let mut total_seen = 0usize;
    for _ in 0..repeats {
        let mut cursor: Option<(u64, Vec<u8>)> = None;
        let mut seen = 0usize;
        loop {
            let after = cursor.as_ref().map(|(p, n)| (*p, n.as_slice()));
            let page = db.changed_names(after, CHANGED_ROWS).unwrap();
            if page.is_empty() {
                break;
            }
            for (entry, kind, _) in &page {
                seen += 1;
                fnv1a_update(&mut digest, &entry.parent.to_le_bytes());
                fnv1a_update(&mut digest, &entry.name);
                let kbyte = match kind {
                    Some(InodeKind::File) => 1u8,
                    Some(InodeKind::Directory) => 2u8,
                    Some(InodeKind::Symlink) => 3u8,
                    None => 0u8,
                };
                fnv1a_update(&mut digest, &[kbyte]);
            }
            let last = &page.last().unwrap().0;
            cursor = Some((last.parent, last.name.clone()));
        }
        assert_eq!(seen, count);
        total_seen += seen;
    }

    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let work = db.diagnostics().since(&diag_before);
    let size_after = std::fs::metadata(&db_path).map(|m| m.len()).unwrap_or(0);
    if let Some(cap) = capture {
        let _ = db.resolve_failed_capture(cap);
    }

    let capture_stmts = work.statements[StatementKind::Capture as usize].attempts / repeats as u64;
    let inode_stmts = work.statements[StatementKind::Inode as usize].attempts / repeats as u64;
    let total_stmts: u64 = work.statements.iter().map(|s| s.attempts).sum::<u64>() / repeats as u64;
    let full_scans = work.statements.iter().map(|s| s.fullscan_steps).sum::<u64>() / repeats as u64;

    println!(
        "{{\"same\":\"{:016x}:{}\",\"time_ms\":{:.3},\"disk_kb\":{:.3},\"capture_statements\":{},\"inode_statements\":{},\"overlay_sqlite_statements\":{},\"overlay_full_scan_steps\":{}}}",
        digest,
        total_seen,
        elapsed_ms,
        (size_after as f64 - size_before as f64) / 1000.0,
        capture_stmts,
        inode_stmts,
        total_stmts,
        full_scans,
    );
}
"""


def build_driver(tree_or_bin, label, work_root):
    p = Path(tree_or_bin).resolve()
    if p.is_file() and os.access(p, os.X_OK):
        return p
    crate_dir = work_root / f"drv_{label}"
    (crate_dir / "src").mkdir(parents=True, exist_ok=True)
    overlay_path = p / "engine" / "crates" / "layerfs-overlay"
    if not overlay_path.is_dir():
        raise RuntimeError(f"not an executable or LayerFS tree: {p}")
    (crate_dir / "Cargo.toml").write_text(
        f'[package]\nname = "bench_changed_names"\nversion = "0.1.0"\nedition = "2021"\n\n'
        f'[dependencies]\nlayerfs-overlay = {{ path = "{overlay_path}" }}\n'
    )
    (crate_dir / "src" / "main.rs").write_text(DRIVER_RS)
    lock_src = p / "Cargo.lock"
    if lock_src.exists():
        shutil.copy2(lock_src, crate_dir / "Cargo.lock")
    target_dir = work_root / f"target_{label}"
    env = {**os.environ, "CARGO_TARGET_DIR": str(target_dir)}
    r = subprocess.run(
        ["cargo", "build", "--release", "--offline", "-j", "16"],
        cwd=str(crate_dir),
        env=env,
        text=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    if r.returncode != 0:
        raise RuntimeError(f"driver build failed ({r.returncode}):\n{r.stderr}\n{r.stdout}")
    return target_dir / "release" / "bench_changed_names"


def run_driver(bin_path, size, sealed):
    base_tmp = "/var/tmp" if Path("/var/tmp").exists() else "/tmp"
    root = Path(tempfile.mkdtemp(prefix="lfs-bench-1959-", dir=base_tmp)).resolve()
    db_path = root / "overlay.sqlite"
    try:
        cmd = [str(bin_path), str(db_path), str(size), "1" if sealed else "0"]
        proc = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        out_chunks, err_chunks = [], []
        peak_kib = [0]
        done = threading.Event()

        def drain(s, t):
            t.append(s.read())

        def sample():
            sp = Path(f"/proc/{proc.pid}/status")
            cp = Path(f"/proc/{proc.pid}/cmdline")
            while not done.is_set():
                try:
                    if "bench_changed_names" in cp.read_text():
                        m = re.search(r"VmHWM:\s+(\d+)\s+kB", sp.read_text())
                        if m:
                            peak_kib[0] = max(peak_kib[0], int(m.group(1)))
                except OSError:
                    break
                time.sleep(0.001)

        t_out = threading.Thread(target=drain, args=(proc.stdout, out_chunks))
        t_err = threading.Thread(target=drain, args=(proc.stderr, err_chunks))
        t_mem = threading.Thread(target=sample) if sys.platform.startswith("linux") else None
        t_out.start()
        t_err.start()
        if t_mem:
            t_mem.start()
        deadline = time.monotonic() + LIMIT
        while True:
            pid, st, ru = os.wait4(proc.pid, os.WNOHANG)
            if pid != 0:
                status, rusage = st, ru
                break
            if time.monotonic() > deadline:
                proc.kill()
                os.wait4(proc.pid, 0)
                done.set()
                raise TimeoutError("driver timed out")
            time.sleep(0.002)
        done.set()
        t_out.join()
        t_err.join()
        if t_mem:
            t_mem.join()
        proc.stdout.close()
        proc.stderr.close()
        code = os.waitstatus_to_exitcode(status)
        out = b"".join(out_chunks).decode("utf-8").strip()
        err = b"".join(err_chunks).decode("utf-8").strip()
        if code != 0:
            raise RuntimeError(f"driver failed ({code}): {err}\n{out}")
        data = json.loads(out)
        cpu_ms = (rusage.ru_utime + rusage.ru_stime) * 1000.0
        peak_mb = peak_kib[0] / 1e3 if peak_kib[0] > 0 else rusage.ru_maxrss / 1e3
        return {
            "same": data["same"],
            "time_ms": data["time_ms"],
            "cpu_ms": cpu_ms,
            "peak_memory_mb": peak_mb,
            "idle_memory_mb": 0.0,
            "disk_kb": data["disk_kb"],
            "counts": {
                "overlay_sqlite_statements": data["overlay_sqlite_statements"],
                "overlay_capture_statements": data["capture_statements"],
                "overlay_inode_statements": data["inode_statements"],
                "overlay_full_scan_steps": data["overlay_full_scan_steps"],
            },
        }
    finally:
        shutil.rmtree(root, ignore_errors=True)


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
    busy = os.getloadavg()[0] > (os.cpu_count() or 1) / 2
    base_tmp = "/var/tmp" if Path("/var/tmp").exists() else "/tmp"
    work_root = Path(tempfile.mkdtemp(prefix="lfs-drv-1959-", dir=base_tmp)).resolve()
    try:
        b0 = build_driver(words[0], "main", work_root)
        b1 = b0 if Path(words[0]).resolve() == Path(words[1]).resolve() else build_driver(words[1], "change", work_root)
        builds = [b0, b1]
        result, began = {}, time.monotonic()
        for name, size in SIZES.items():
            sealed = name != "opposite"
            runs = [[], []]
            for pair in range(PAIRS):
                for arm in (0, 1) if pair % 2 == 0 else (1, 0):
                    if time.monotonic() - began > LIMIT:
                        sys.exit(f"stopped: over {LIMIT} seconds")
                    runs[arm].append(run_driver(builds[arm], size, sealed))
                    if runs[arm][-1]["same"] != runs[0][0]["same"]:
                        sys.exit(f"stopped: {name} gives different results")
            numbers = [k for k in runs[0][0] if k not in ("counts", "same")]
            pairs = {k: [[round(a[k], 1) + 0.0, round(b[k], 1) + 0.0] for a, b in zip(*runs)] for k in numbers}
            first = [arm[0]["counts"] for arm in runs]
            result[name] = {
                ITEMS_KEY: size,
                **{k: [round(median(p[arm] for p in pairs[k]), 1) for arm in (0, 1)] for k in numbers},
                "pairs": pairs,
                "counts": {k: [c.get(k) for c in first] for k in {**first[0], **first[1]}},
            }
    finally:
        shutil.rmtree(work_root, ignore_errors=True)

    names = {
        "time_ms": "Time (50x scan), ms",
        "cpu_ms": "CPU, ms",
        "peak_memory_mb": "Peak memory, MB",
        "idle_memory_mb": "Idle memory, MB",
        "disk_kb": "Disk added, KB",
    }
    order = ["large", "small", "opposite"]
    table(
        [CASE] + [names[k] for k in numbers],
        [[f"{name}: {SIZES[name]:,}"] + [cell(k, *result[name][k]) for k in numbers] for name in order],
    )
    kept = [k for k in result["large"]["counts"] if any(any(r["counts"].get(k) or [0]) for r in result.values())]
    table(
        ["Count (per scan)", "Small", "Large", f"For each {ITEM}"],
        [
            [k]
            + [f"{a:,} → {b:,}" for a, b in (result["small"]["counts"][k], result["large"]["counts"][k])]
            + [" → ".join(f"{n / SIZES['large']:.4f}" for n in result["large"]["counts"][k])]
            for k in kept
        ],
    )
    print(f"Same results on both builds. Took {time.monotonic() - began:.1f} s.")
    if busy:
        print("The machine was busy: say so in the pull request.")
    if Path(words[0]).resolve() == Path(words[1]).resolve():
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
            "store": "overlay sqlite (MEMORY/OFF/EXCLUSIVE; Store SQLite Normal unused)",
            "cache_state": "fresh overlay DB per run; 50 full changed_names scans measured per arm",
            "warnings": ["the machine was busy"] if busy else [],
        },
        **result,
    }
    path.write_text(json.dumps(whole, indent=2) + "\n")


if __name__ == "__main__":
    main(sys.argv[1:])
