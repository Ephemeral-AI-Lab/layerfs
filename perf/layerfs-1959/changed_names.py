#!/usr/bin/env python3
"""Mini benchmark for #1959: batch changed-name kind fallback across sealed generations.

    python3 perf/layerfs-1959/changed_names.py <main_tree> <change_tree> [<main_commit> <change_commit>]

Builds a tiny release Rust driver against each mounted LayerFS tree's
`engine/crates/layerfs-overlay` crate (reusing a scratch Cargo target dir),
then runs 3 alternating pairs on throwaway overlay SQLite databases:
- `small`: 512 sealed changed names whose inode rows live in the active generation
- `large`: 5,120 sealed changed names (10x larger) whose inode rows live in active
- untouched and mixed: two disjoint windows of untouched bindings or half removals
- `opposite`: 1 changed name without a sealed generation (unsealed fast path)

Times one fresh database build and 50 scans together. Reports median wall time,
whole-process CPU time, peak memory (`VmHWM`), disk added, exact
`DatabaseWork` statement counts (`overlay_capture_statements`,
`overlay_inode_statements`, `overlay_sqlite_statements`, `overlay_full_scan_steps`),
and compares the complete ordered answers in a separate instrumented scan.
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
SIZES = {"small": 512, "large": 5120, "opposite": 1, "untouched": 10240, "mixed": 10240}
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

fn scan(db: &Overlay, mut visit: impl FnMut(&layerfs_overlay::ChangedName)) -> usize {
    let mut cursor: Option<(u64, Vec<u8>)> = None;
    let mut seen = 0;
    loop {
        let after = cursor.as_ref().map(|(p, n)| (*p, n.as_slice()));
        let page = db.changed_names(after, CHANGED_ROWS).unwrap();
        let Some(last) = page.last() else { return seen };
        for row in &page {
            visit(row);
        }
        seen += page.len();
        cursor = Some((last.0.parent, last.0.name.clone()));
    }
}

fn main() {
    use std::io::Write;
    let args: Vec<String> = env::args().collect();
    let db_path = PathBuf::from(&args[1]);
    let count: usize = args[2].parse().unwrap();
    let case = args[3].as_str();
    let split = matches!(case, "untouched" | "mixed");
    // Charge the whole workload, including the writes supplying its pages.
    let t0 = Instant::now();
    let db = Overlay::create(&db_path, ProfileConfig::default()).unwrap();
    db.measure(false);
    db.open_workspace([5; 32]).unwrap();
    let source = db.acquire_base_source(1).unwrap();
    let apply = |changes| {
        let id = db.apply(source, &changes).unwrap();
        db.reply_attempted(id).unwrap();
    };
    let mut capture = None;
    for start in (0..count).step_by(2) {
        // The active bindings sort first. The lower window repeatedly
        // reads bindings outside the returned page.
        if split && start == count / 2 {
            capture = Some(db.capture().unwrap());
        }
        let prefix = if capture.is_some() { 'a' } else { 'f' };
        let entries = (start..(start + 2).min(count))
            .map(|i| {
                let mut entry = bind(1, format!("{prefix}_{i:06}"), 1000 + i as u64);
                if case == "mixed" && i % 2 == 1 {
                    entry.binding = Binding::Removed { inherited: true };
                }
                entry
            })
            .collect();
        apply(Changes { directory_entries: entries, ..Changes::default() });
    }
    if !split {
        if case != "opposite" {
            capture = Some(db.capture().unwrap());
        }
        for start in (0..count).step_by(2) {
            let inodes = (start..(start + 2).min(count))
                .map(|i| file_inode(1000 + i as u64))
                .collect();
            apply(Changes { inodes, ..Changes::default() });
        }
    }

    if args.len() == 4 {
        for _ in 0..50 {
            assert_eq!(scan(&db, |_| {}), count);
        }
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let size = std::fs::metadata(&db_path).unwrap().len();
        println!(r#"{{"time_ms":{:.3},"disk_kb":{:.3}}}"#, elapsed_ms, size as f64 / 1000.0);
        return;
    }

    // A separate process checks all results and counts a single scan.
    db.measure(true);
    let before = db.diagnostics();
    let mut answers = std::io::BufWriter::new(std::fs::File::create(&args[4]).unwrap());
    assert_eq!(scan(&db, |row| writeln!(answers, "{row:?}").unwrap()), count);
    answers.flush().unwrap();
    let work = db.diagnostics().since(&before);
    if let Some(cap) = capture {
        db.resolve_failed_capture(cap).unwrap();
    }
    let total = work.total();
    println!(
        r#"{{"capture_statements":{},"inode_statements":{},"overlay_sqlite_statements":{},"overlay_full_scan_steps":{},"vm_steps":{}}}"#,
        work.statements[StatementKind::Capture as usize].attempts,
        work.statements[StatementKind::Inode as usize].attempts,
        total.attempts,
        total.fullscan_steps,
        total.vm_steps,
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


def run_driver(bin_path, size, case):
    base_tmp = "/var/tmp" if Path("/var/tmp").exists() else "/tmp"
    root = Path(tempfile.mkdtemp(prefix="lfs-bench-1959-", dir=base_tmp)).resolve()
    db_path = root / "overlay.sqlite"
    try:
        answers = root / "answers"
        cmd = [str(bin_path), str(db_path), str(size), case]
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
        check = subprocess.run(
            [str(bin_path), str(root / "check.sqlite"), str(size), case, str(answers)],
            check=True, capture_output=True, timeout=LIMIT,
        )
        counts = json.loads(check.stdout)
        cpu_ms = (rusage.ru_utime + rusage.ru_stime) * 1000.0
        peak_mb = peak_kib[0] / 1e3 if peak_kib[0] > 0 else rusage.ru_maxrss / 1e3
        return {
            "same": answers.read_bytes(),
            "time_ms": data["time_ms"],
            "cpu_ms": cpu_ms,
            "peak_memory_mb": peak_mb,
            "disk_kb": data["disk_kb"],
            "counts": {
                "overlay_sqlite_statements": counts["overlay_sqlite_statements"],
                "overlay_capture_statements": counts["capture_statements"],
                "overlay_inode_statements": counts["inode_statements"],
                "overlay_vm_steps": counts["vm_steps"],
                "overlay_full_scan_steps": counts["overlay_full_scan_steps"],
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
            runs = [[], []]
            expected = None
            for pair in range(PAIRS):
                for arm in (0, 1) if pair % 2 == 0 else (1, 0):
                    if time.monotonic() - began > LIMIT:
                        sys.exit(f"stopped: over {LIMIT} seconds")
                    runs[arm].append(run_driver(builds[arm], size, name))
                    answers = runs[arm][-1].pop("same")
                    if expected is None:
                        expected = answers
                    if answers != expected:
                        sys.exit(f"stopped: {name} gives different results")
            numbers = [k for k in runs[0][0] if k != "counts"]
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
        "time_ms": "Time (create + populate + 50 scans), ms",
        "cpu_ms": "CPU, ms",
        "peak_memory_mb": "Peak memory, MB",
        "disk_kb": "Disk added, KB",
    }
    order = list(SIZES)
    table(
        [CASE] + [names[k] for k in numbers],
        [[f"{name}: {SIZES[name]:,}"] + [cell(k, *result[name][k]) for k in numbers] for name in order],
    )
    kept = [k for k in result["large"]["counts"] if any(any(r["counts"].get(k) or [0]) for r in result.values())]
    table(
        ["Count (per scan)", *order],
        [
            [k] + [" → ".join(f"{n:,}" for n in result[name]["counts"][k]) for name in order]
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
            "cache_state": "fresh process and database per arm; time includes creation, population and 50 full scans; counts and verification in another process",
            "warnings": ["the machine was busy"] if busy else [],
        },
        **result,
    }
    path.write_text(json.dumps(whole, indent=2) + "\n")


if __name__ == "__main__":
    main(sys.argv[1:])
