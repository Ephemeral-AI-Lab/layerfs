#!/usr/bin/env python3
"""Mini benchmark for layerfs-project#412 (SQLite ranged scoped reads).

    python3 perf/layerfs-project-412/sqlite_ranged.py <main_layerfs> <change_layerfs> [<main_commit> <change_commit>]
        [--out perf/layerfs-project-412/result.json]

Runs 3 alternating pairs for 1x8 MB, 4x8 MB, and 8x16 MB (16x total-byte
ladder: 8 MB -> 32 MB -> 128 MB) concurrent cold reads over disjoint
incompressible files on a real FUSE mount (mounted Workspace reader pool #1433).
Note: `project init` writes the fixture inside the same run, so reads are
FUSE-cache-cold and OS-page-cache-warm. With the same build twice, prints noise
and writes no result.json.
"""
import argparse
import concurrent.futures
import contextlib
import hashlib
import json
import os
import platform
import re
import resource
import shutil
import signal
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from statistics import median

CASE = "concurrent_cold_reads_sqlite"
GOAL = "time_ms"
SIZES = {"opposite": (1, 8), "small": (4, 8), "large": (8, 16)}
PAIRS = 3
LIMIT = 120
HERE = Path(__file__).resolve().parent


def make_noise(n: int, seed: int) -> bytes:
    x = (0x9E3779B97F4A7C15 ^ ((seed + 1) * 0xBF58476D1CE4E5B9)) & ((1 << 64) - 1)
    out = bytearray()
    while len(out) < n:
        x ^= (x << 13) & ((1 << 64) - 1)
        x ^= (x >> 7)
        x ^= (x << 17) & ((1 << 64) - 1)
        out.extend(x.to_bytes(8, "little"))
    return bytes(out[:n])


def read_sha256(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        while True:
            b = f.read(256 * 1024)
            if not b:
                break
            h.update(b)
    return h.hexdigest()


def output(*cmd, **opts) -> str:
    return subprocess.run(cmd, check=True, text=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=LIMIT, **opts).stdout


def daemons(home: Path) -> list[int]:
    found = []
    for path in Path("/proc").glob("[0-9]*/cmdline"):
        try:
            cmd = path.read_text().replace("\0", " ")
            if "layerfs-daemon" in cmd and str(home) in cmd:
                found.append(int(path.parent.name))
        except OSError:
            pass
    return found


def stop_daemons(home: Path) -> None:
    for sig in (signal.SIGTERM, signal.SIGKILL):
        for pid in daemons(home):
            with contextlib.suppress(ProcessLookupError):
                os.kill(pid, sig)
        for _ in range(100):
            if not daemons(home):
                return
            time.sleep(0.05)


def usage(home: Path) -> tuple[float, float, float, int]:
    cpu = now = peak = 0.0
    threads = 0
    for pid in daemons(home):
        try:
            fields = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
            cpu += (int(fields[11]) + int(fields[12])) * 1000.0 / os.sysconf("SC_CLK_TCK")
            status = Path(f"/proc/{pid}/status").read_text()
            now += int(re.search(r"VmRSS:\s+(\d+)", status)[1]) / 1e3
            peak += int(re.search(r"VmHWM:\s+(\d+)", status)[1]) / 1e3
            threads += int(re.search(r"Threads:\s+(\d+)", status)[1])
        except OSError:
            pass
    return cpu, now, peak, threads


def disk_kb(home: Path) -> float:
    store = home / "home" / "store" / "t" / "store.sqlite"
    side = store.with_name("store.sqlite-wal")
    for _ in range(60):
        if not side.exists() or side.stat().st_size == 0:
            break
        time.sleep(0.05)
    total = store.stat().st_size
    for suffix in ("-wal", "-shm"):
        p = store.with_name(f"store.sqlite{suffix}")
        if p.exists():
            total += p.stat().st_size
    return total / 1e3


def run_once(cli: str, readers: int, file_mb: int) -> dict:
    root = Path(tempfile.mkdtemp(prefix=f"lfs-b412-{readers}-")).resolve()
    home, data, mount = root / "home", root / "data", root / "mount"
    env = {**os.environ, "LAYERFS_ROOT": str(home), "LAYERFS_CALLER": "mini_bench_412"}
    old_path = env.get("PATH", "/usr/bin:/bin")
    env["PATH"] = f"{Path(cli).resolve().parent}:{old_path}"
    mounted = False
    try:
        for folder in (home, data, mount):
            folder.mkdir()
        expected = {}
        for i in range(readers):
            payload = make_noise(file_mb * 1000 * 1000, 500 + i)
            (data / f"blob_{i}.bin").write_bytes(payload)
            expected[f"blob_{i}.bin"] = hashlib.sha256(payload).hexdigest()

        def lfs(*words):
            return output(cli, *words, env=env)

        lfs("home", "init")
        lfs("store", "create", "t")
        lfs("project", "init", "t/p", str(data))
        lfs("branch", "fork", "t/p", "w", "main")
        mounted = True
        lfs("workspace", "mount", "t/p", "w", "--host", "--name", "w", "--path", str(mount))
        lfs("workspace", "commit", "host:w", "-m", "counts", "--detail")
        (root / "before.log").write_text(lfs("sandbox", "log", "host", "--store", "t"))
        disk_pre = disk_kb(home)
        cpu0, _, _, _ = usage(home)
        r0 = resource.getrusage(resource.RUSAGE_CHILDREN)

        targets = [mount / f"blob_{i}.bin" for i in range(readers)]
        t0 = time.perf_counter()
        with concurrent.futures.ThreadPoolExecutor(max_workers=readers) as ex:
            got = list(ex.map(read_sha256, targets))
        wall_ms = (time.perf_counter() - t0) * 1000.0

        r1 = resource.getrusage(resource.RUSAGE_CHILDREN)
        cpu1, _, peak, threads = usage(home)
        lfs("workspace", "commit", "host:w", "-m", "counts", "--detail")
        (root / "after.log").write_text(lfs("sandbox", "log", "host", "--store", "t"))
        for i, digest in enumerate(got):
            if digest != expected[f"blob_{i}.bin"]:
                raise RuntimeError(f"Hash mismatch blob_{i}.bin")
        lfs("workspace", "unmount", "host:w")
        mounted = False
        time.sleep(0.05)
        disk_post = disk_kb(home)
        _, idle, peak_post, _ = usage(home)
        counts_script = HERE.parent / "counts.py"
        counts = {}
        if counts_script.exists():
            counts = json.loads(output(sys.executable, str(counts_script), str(root / "before.log"), str(root / "after.log")))
        return {
            "time_ms": wall_ms,
            "cpu_ms": (cpu1 - cpu0) + (r1.ru_utime + r1.ru_stime - r0.ru_utime - r0.ru_stime) * 1000.0,
            "peak_memory_mb": max(peak, peak_post),
            "idle_memory_mb": idle,
            "disk_kb": disk_post,
            "disk_delta_kb": disk_post - disk_pre,
            "threads": threads,
            "mb_per_s": (readers * file_mb) / (wall_ms / 1000.0),
            "counts": counts,
            "digest": hashlib.sha256("|".join(got).encode()).hexdigest(),
        }
    finally:
        try:
            if mounted:
                output(cli, "workspace", "unmount", "host:w", env=env)
        finally:
            stop_daemons(home)
            shutil.rmtree(root)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("main_cli")
    ap.add_argument("change_cli")
    ap.add_argument("main_commit", nargs="?", default="")
    ap.add_argument("change_commit", nargs="?", default="")
    ap.add_argument("--out", default="")
    args = ap.parse_args()
    noise = Path(args.main_cli).resolve() == Path(args.change_cli).resolve()
    axes = ("time_ms", "cpu_ms", "peak_memory_mb", "idle_memory_mb", "disk_kb", "threads", "mb_per_s")
    bucket = {
        "goal": GOAL,
        "env": {
            "os": platform.system().lower(),
            "cpu": f"{platform.machine()}, {os.cpu_count()} cores",
            "store": "sqlite",
            "warnings": ["FUSE-cache-cold, OS-page-cache-warm (project init writes fixture inside run_once)"],
        },
    }
    for label, (readers, file_mb) in SIZES.items():
        pairs = {k: [] for k in axes}
        count_pairs = []
        for p in range(PAIRS):
            order = [("main", args.main_cli), ("change", args.change_cli)] if p % 2 == 0 else [("change", args.change_cli), ("main", args.main_cli)]
            r = {}
            for lbl, cli in order:
                r[lbl] = run_once(cli, readers, file_mb)
            if r["main"]["digest"] != r["change"]["digest"]:
                raise RuntimeError(f"Output digest mismatch at {label} pair {p}")
            for k in axes:
                pairs[k].append([round(r["main"][k], 2), round(r["change"][k], 2)])
            count_pairs.append([r["main"]["counts"], r["change"]["counts"]])
        entry = {"files": readers, "file_mb": file_mb, "total_mb": readers * file_mb}
        for k in axes:
            entry[k] = [round(median(x[0] for x in pairs[k]), 2), round(median(x[1] for x in pairs[k]), 2)]
        entry["pairs"] = pairs
        keys = sorted(k for k in set(count_pairs[0][0]) | set(count_pairs[0][1]) if isinstance(count_pairs[0][0].get(k, count_pairs[0][1].get(k)), (int, float)))
        entry["counts"] = {k: [median(cp[0].get(k, 0) for cp in count_pairs), median(cp[1].get(k, 0) for cp in count_pairs)] for k in keys}
        if "kernel_requests_by_type" in count_pairs[0][0] or "kernel_requests_by_type" in count_pairs[0][1]:
            ktypes = sorted(set(count_pairs[0][0].get("kernel_requests_by_type", {})) | set(count_pairs[0][1].get("kernel_requests_by_type", {})))
            entry["counts"]["kernel_requests_by_type"] = {
                kt: [median(cp[0].get("kernel_requests_by_type", {}).get(kt, 0) for cp in count_pairs),
                     median(cp[1].get("kernel_requests_by_type", {}).get(kt, 0) for cp in count_pairs)]
                for kt in ktypes
            }
        bucket[label] = entry
        print(label, f"({readers}x{file_mb}MB):", "time=", entry["time_ms"], "cpu=", entry["cpu_ms"], "hwm=", entry["peak_memory_mb"], "idle=", entry["idle_memory_mb"], "disk=", entry["disk_kb"], "thr=", entry["threads"], "counts=", entry["counts"], flush=True)
    if noise:
        print("(noise run: same build twice; wrote no result.json)")
        return
    result = {"main": args.main_commit, "change": args.change_commit, "cases": {CASE: {"fuse": bucket}}}
    out_path = Path(args.out) if args.out else HERE / "result.json"
    out_path.write_text(json.dumps(result, indent=2) + "\n")
    print(f"wrote {out_path}")


if __name__ == "__main__":
    main()
