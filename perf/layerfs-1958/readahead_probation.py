#!/usr/bin/env python3
"""Mini benchmark for #1958: keep background chunk readahead out of demand LRU.

    python3 perf/layerfs-1958/readahead_probation.py <main's layerfs> <the change's layerfs> [<main's Commit> <the change's Commit>]

Tests mixed hot-demand + background-sequential-scan residency on one Store's
shared 64 MiB `layerfs-daemon` canonical cache (Linux FUSE, SQLite Normal):
- Setup (unmeasured) commits a 32 MiB hot working set (320 x 100 KiB files)
  plus one 80 MiB incompressible sequential file (> 64 MiB daemon cache), and
  primes the 32 MiB hot set in normal LRU via anchor Workspace `w1`.
- Measured step runs R rounds (`small`: 1 round = 80 MiB scan; `large`: 10
  rounds = 800 MiB scan): each round mounts a fresh cold-page-cache Workspace
  to scan `seq_0.bin` (80 MiB, triggering background chunk readahead, timed in
  `scan_time_ms`), unmounts it, then mounts a fresh cold-page-cache Workspace
  to time reading all 320 hot files (`time_ms`) and unmounts it while `w1`
  keeps `layerfs-daemon` alive. Both scan-phase and hot-phase SQLite statement
  counts and `kernel_requests_by_type` are recorded.
- Opposite case (`opposite`: 80 MiB): single-pass cold sequential scan of
  `seq_0.bin` with an empty daemon cache (no hot set), verifying probation and
  probation-bounded steps do not regress pure sequential throughput.
"""
import contextlib
import hashlib
import json
import os
import platform
import random
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from statistics import median

CASE = "readahead_probation"
GOAL = "time_ms"
SIZES = {"small": 80, "large": 800, "opposite": 80}
ITEM = "MiB"
ITEMS_KEY = "mib"

PAIRS = 3
LIMIT = 180
HOT_FILES = 320
HOT_SIZE = 100 * 1024  # 32 MiB hot set (whole-file objects < 128 KiB cutoff)
SEQ_MIB = 80  # > 64 MiB daemon shared CanonicalCache capacity
HERE = Path(__file__).resolve().parent


def find_counts_py():
    p = HERE.parent / "counts.py"
    return p if p.exists() else None


def merge_counts(dst, src):
    for k, v in src.items():
        if isinstance(v, dict):
            sub = dst.setdefault(k, {})
            for sk, sv in v.items():
                if isinstance(sv, (int, float)):
                    sub[sk] = sub.get(sk, 0) + sv
        elif isinstance(v, (int, float)):
            dst[k] = dst.get(k, 0) + v


def output(*command, **options):
    r = subprocess.run(
        command, text=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=LIMIT, **options
    )
    if r.returncode != 0:
        raise RuntimeError(f"cmd {command} exited {r.returncode}\nstdout: {r.stdout}\nstderr: {r.stderr}")
    return r.stdout


def daemons(home):
    found = []
    for path in Path("/proc").glob("[0-9]*/cmdline"):
        try:
            found.append((path.parent.name, path.read_text().replace("\0", " ")))
        except OSError:
            pass
    return [int(pid) for pid, cmd in found if "layerfs-daemon" in cmd and str(home) in cmd]


def stop_daemons(home):
    for sent in (signal.SIGTERM, signal.SIGKILL):
        for pid in daemons(home):
            with contextlib.suppress(ProcessLookupError):
                os.kill(pid, sent)
        for _ in range(100):
            if not daemons(home):
                return
            time.sleep(0.05)


def usage(home):
    cpu = now = peak = 0.0
    for pid in daemons(home):
        fields = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
        cpu += (int(fields[11]) + int(fields[12])) * 1000.0 / os.sysconf("SC_CLK_TCK")
        text = Path(f"/proc/{pid}/status").read_text()
        now += int(re.search(r"VmRSS:\s+(\d+)", text)[1]) / 1e3
        peak += int(re.search(r"VmHWM:\s+(\d+)", text)[1]) / 1e3
    return cpu, now, peak


def disk_kb(home):
    store = home / "home" / "store" / "t" / "store.sqlite"
    side = store.with_name("store.sqlite-wal")
    for _ in range(60):
        if not side.exists() or side.stat().st_size == 0:
            break
        time.sleep(0.05)
    return store.stat().st_size / 1000.0


def daemon_log_path(home):
    found = list(home.glob("home/machine/*/run/*/daemon/t/daemon.log"))
    return found[0] if found else None


def read_seq_file(path):
    h = hashlib.blake2b(digest_size=16)
    with open(path, "rb") as f:
        while True:
            buf = f.read(128 * 1024)
            if not buf:
                break
            h.update(buf)
    return h.hexdigest()


def read_hot_set(mount):
    h = hashlib.blake2b(digest_size=16)
    for i in range(HOT_FILES):
        h.update((mount / f"hot_{i:03d}.bin").read_bytes())
    return h.hexdigest()


def prepare_dataset(data_dir):
    data_dir.mkdir(parents=True, exist_ok=True)
    rng = random.Random(1958)
    for i in range(HOT_FILES):
        (data_dir / f"hot_{i:03d}.bin").write_bytes(rng.randbytes(HOT_SIZE))
    (data_dir / "seq_0.bin").write_bytes(rng.randbytes(SEQ_MIB * 1024 * 1024))


def measure(build, data_dir, case_name, size_mib):
    rounds = size_mib // SEQ_MIB
    base_tmp = "/var/tmp" if Path("/var/tmp").exists() else "/tmp"
    root = Path(tempfile.mkdtemp(prefix="lfs-bench-1958-", dir=base_tmp)).resolve()
    home = root / "home"
    m1 = root / "m1"
    env = {**os.environ, "LAYERFS_ROOT": str(home), "LAYERFS_CALLER": "user_bench", "LAYERFS_LOGS": "0"}

    def layerfs(*words):
        return output(str(build), *words, env=env)

    def copy_log(dst):
        lp = daemon_log_path(home)
        if lp and lp.exists():
            shutil.copy2(lp, dst)
        else:
            dst.write_text("")

    mounted = []
    try:
        home.mkdir()
        m1.mkdir()
        layerfs("home", "init")
        layerfs("store", "create", "t")
        layerfs("project", "init", "t/p", str(data_dir))
        layerfs("branch", "fork", "t/p", "w1", "main")
        layerfs("workspace", "mount", "t/p", "w1", "--host", "--name", "w1", "--path", str(m1))
        mounted.append(("w1", m1))

        if case_name != "opposite":
            # Warmup (unmeasured): populate daemon's 64 MiB normal LRU with 32 MiB hot set.
            _ = read_hot_set(m1)

        disk0 = disk_kb(home)
        cpu_hot_ms = 0.0
        hot_time_ms = 0.0
        scan_time_ms = 0.0
        digests = []
        counts_acc = {}
        scan_counts_acc = {}
        cpy = find_counts_py()

        if case_name == "opposite":
            layerfs("workspace", "commit", "host:w1", "-m", "before", "--detail")
            copy_log(root / "before.log")
            cpu0, _, _ = usage(home)
            t0 = time.perf_counter()
            digests.append(read_seq_file(m1 / "seq_0.bin"))
            hot_time_ms = (time.perf_counter() - t0) * 1000.0
            scan_time_ms = hot_time_ms
            cpu1, _, peak = usage(home)
            cpu_hot_ms = cpu1 - cpu0
            layerfs("workspace", "commit", "host:w1", "-m", "after", "--detail")
            copy_log(root / "after.log")
            if cpy is not None:
                counts_acc = json.loads(
                    output(sys.executable, str(cpy), str(root / "before.log"), str(root / "after.log"))
                )
        else:
            peak = 0.0
            for r in range(rounds):
                # 1. Cold-page-cache sequential scan of 80 MiB (> 64 MiB daemon cache).
                s_name = f"ws{r}"
                s_path = root / s_name
                s_path.mkdir()
                layerfs("branch", "fork", "t/p", s_name, "main")
                layerfs("workspace", "mount", "t/p", s_name, "--host", "--name", s_name, "--path", str(s_path))
                mounted.append((s_name, s_path))
                layerfs("workspace", "commit", f"host:{s_name}", "-m", "sb", "--detail")
                copy_log(root / f"sb_{r}.log")
                ts0 = time.perf_counter()
                digests.append(read_seq_file(s_path / "seq_0.bin"))
                scan_time_ms += (time.perf_counter() - ts0) * 1000.0
                layerfs("workspace", "commit", f"host:{s_name}", "-m", "sa", "--detail")
                copy_log(root / f"sa_{r}.log")
                if cpy is not None:
                    sc_r = json.loads(
                        output(sys.executable, str(cpy), str(root / f"sb_{r}.log"), str(root / f"sa_{r}.log"))
                    )
                    merge_counts(scan_counts_acc, sc_r)
                layerfs("workspace", "unmount", f"host:{s_name}")
                mounted.remove((s_name, s_path))

                # 2. Cold-page-cache reread of the 32 MiB hot set (measured).
                h_name = f"wh{r}"
                h_path = root / h_name
                h_path.mkdir()
                layerfs("branch", "fork", "t/p", h_name, "main")
                layerfs("workspace", "mount", "t/p", h_name, "--host", "--name", h_name, "--path", str(h_path))
                mounted.append((h_name, h_path))
                layerfs("workspace", "commit", f"host:{h_name}", "-m", "before", "--detail")
                copy_log(root / f"b_{r}.log")
                cpu0, _, _ = usage(home)
                th0 = time.perf_counter()
                digests.append(read_hot_set(h_path))
                hot_time_ms += (time.perf_counter() - th0) * 1000.0
                cpu1, _, pk = usage(home)
                cpu_hot_ms += cpu1 - cpu0
                peak = max(peak, pk)
                layerfs("workspace", "commit", f"host:{h_name}", "-m", "after", "--detail")
                copy_log(root / f"a_{r}.log")
                if cpy is not None:
                    c_r = json.loads(
                        output(sys.executable, str(cpy), str(root / f"b_{r}.log"), str(root / f"a_{r}.log"))
                    )
                    merge_counts(counts_acc, c_r)
                layerfs("workspace", "unmount", f"host:{h_name}")
                mounted.remove((h_name, h_path))

            if scan_counts_acc:
                counts_acc["scan_store_sqlite_statements"] = scan_counts_acc.get("store_sqlite_statements", 0)
                counts_acc["scan_kernel_requests"] = scan_counts_acc.get("kernel_requests", 0)

        disk1 = disk_kb(home)
        _, idle_mb, pk_end = usage(home)
        peak = max(peak, pk_end)

        return {
            "same": hashlib.sha256(",".join(digests).encode()).hexdigest(),
            "time_ms": hot_time_ms,
            "scan_time_ms": scan_time_ms,
            "cpu_ms": cpu_hot_ms,
            "peak_memory_mb": peak,
            "idle_memory_mb": idle_mb,
            "disk_kb": disk1 - disk0,
            "counts": counts_acc,
        }
    finally:
        try:
            for name, mpath in list(reversed(mounted)):
                with contextlib.suppress(Exception):
                    layerfs("workspace", "unmount", f"host:{name}")
                with contextlib.suppress(Exception):
                    subprocess.run(["fusermount3", "-u", str(mpath)], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        finally:
            stop_daemons(home)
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
    builds = [Path(b).resolve() for b in words[:2]]
    busy = os.getloadavg()[0] > (os.cpu_count() or 1) / 2
    base_tmp = "/var/tmp" if Path("/var/tmp").exists() else "/tmp"
    ds_root = Path(tempfile.mkdtemp(prefix="lfs-ds-1958-", dir=base_tmp)).resolve()
    result, began = {}, time.monotonic()
    cache_states = {
        "small": "warm 64 MiB daemon normal LRU (32 MiB hot set); cold FUSE page cache per round",
        "large": "warm 64 MiB daemon normal LRU (32 MiB hot set); cold FUSE page cache per round",
        "opposite": "cold empty 64 MiB daemon cache; cold FUSE page cache (single-pass sequential scan)",
    }
    try:
        prepare_dataset(ds_root / "data")
        for name, size in SIZES.items():
            runs = [[], []]
            for pair in range(PAIRS):
                for arm in (0, 1) if pair % 2 == 0 else (1, 0):
                    if time.monotonic() - began > LIMIT:
                        sys.exit(f"stopped: over {LIMIT} seconds; make SIZES smaller")
                    runs[arm].append(measure(builds[arm], ds_root / "data", name, size))
                    if runs[arm][-1]["same"] != runs[0][0]["same"]:
                        sys.exit(f"stopped: {name} gives different results; a speedup must not change them")
            numbers = [k for k in runs[0][0] if k not in ("counts", "same")]
            pairs = {k: [[round(a[k], 1) + 0.0, round(b[k], 1) + 0.0] for a, b in zip(*runs)] for k in numbers}
            first = [arm[0]["counts"] for arm in runs]
            result[name] = {
                ITEMS_KEY: size,
                "cache_state": cache_states[name],
                **{k: [round(median(p[arm] for p in pairs[k]), 1) for arm in (0, 1)] for k in numbers},
                "pairs": pairs,
                "counts": {k: [c.get(k) for c in first] for k in {**first[0], **first[1]}},
            }
    finally:
        shutil.rmtree(ds_root, ignore_errors=True)

    names = {
        "time_ms": "Hot time, ms",
        "scan_time_ms": "Scan time, ms",
        "cpu_ms": "Hot CPU, ms",
        "peak_memory_mb": "Peak memory, MB",
        "idle_memory_mb": "Idle memory, MB",
        "disk_kb": "Disk added, KB",
    }
    order = ["large", "small", "opposite"]
    table(
        [CASE] + [names[k] for k in numbers],
        [[f"{name}: {SIZES[name]:,} MiB"] + [cell(k, *result[name][k]) for k in numbers] for name in order],
    )
    kept = [
        k
        for k in result["large"]["counts"]
        if k != "kernel_requests_by_type"
        and any(
            isinstance(v, (int, float)) and v
            for r in result.values()
            for v in (r["counts"].get(k) or [])
        )
    ]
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
    if builds[0] == builds[1]:
        print("The same build twice: these differences are noise. result.json is not written.")
        return

    path = HERE / "result.json"
    whole = json.loads(path.read_text()) if path.exists() else {"cases": {}}
    versions = [
        json.loads(subprocess.check_output([str(b), "--version", "--json"], text=True))["commit"]
        for b in builds
    ]
    whole["main"], whole["change"] = words[2:] or versions
    whole["cases"].setdefault(CASE, {})["fuse"] = {
        "goal": GOAL,
        "env": {
            "os": platform.platform(terse=True),
            "cpu": f"{platform.machine()}, {os.cpu_count()} cores",
            "store": "sqlite (Normal)",
            "cache_state": "small/large: warm 64 MiB daemon normal LRU (32 MiB hot set), cold FUSE page cache per round; opposite: cold empty 64 MiB daemon cache + cold FUSE page cache",
            "warnings": ["the machine was busy"] if busy else [],
        },
        **result,
    }
    path.write_text(json.dumps(whole, indent=2) + "\n")


if __name__ == "__main__":
    main(sys.argv[1:])
