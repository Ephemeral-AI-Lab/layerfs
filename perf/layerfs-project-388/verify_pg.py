#!/usr/bin/env python3
"""Mini benchmark for Ephemeral-AI-Lab/layerfs-project#388 (+ #299).

Usage:
  python3 perf/layerfs-project-388/verify_pg.py <main_layerfs> <change_layerfs> <main_commit> <change_commit>

Requires a disposable PostgreSQL 17 server reachable via:
  LAYERFS_BENCH_PG_URL  (e.g. postgresql://127.0.0.1:5432/{db}?sslmode=disable)
  LAYERFS_BENCH_PG_USER (default: postgres)
  LAYERFS_BENCH_PG_PASS (read from env, never logged or saved)

Runs 3 alternating AB/BA/AB pairs per case against pre-seeded `bench_small` (~47 MiB packs)
and `bench_large` (~621 MiB packs, >13x apart) databases with JSON verdict equality checks, and
writes `result.json` beside this script without recording hostnames, user names, paths, or
credentials. Server MD5 floor, raw sequential reads, A/A noise, proxied wire counts, +10 ms RTT,
and SIGINT cancellation in the committed `result.json` are documented in `README.md`.
"""
import json
import os
import shutil
import statistics
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path


def run_cli(binary, home, args):
    env = os.environ.copy()
    env["LAYERFS_ROOT"] = home
    env["LAYERFS_CALLER"] = "perf_388"
    max_rss_kb = 0
    last_rss_kb = 0
    max_threads = 0
    stop = threading.Event()
    t0 = time.perf_counter()
    p = subprocess.Popen([binary] + args, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)

    def poll():
        nonlocal max_rss_kb, last_rss_kb, max_threads
        while not stop.is_set():
            try:
                for line in open(f"/proc/{p.pid}/status"):
                    if line.startswith("VmHWM:"):
                        max_rss_kb = max(max_rss_kb, int(line.split()[1]))
                    elif line.startswith("VmRSS:"):
                        last_rss_kb = int(line.split()[1])
                    elif line.startswith("Threads:"):
                        max_threads = max(max_threads, int(line.split()[1]))
            except OSError:
                pass
            time.sleep(0.01)

    t = threading.Thread(target=poll, daemon=True)
    t.start()
    out_buf, err_buf = [], []
    to = threading.Thread(target=lambda: out_buf.extend(p.stdout), daemon=True)
    te = threading.Thread(target=lambda: err_buf.extend(p.stderr), daemon=True)
    to.start()
    te.start()
    _, status, rusage = os.wait4(p.pid, 0)
    wall_ms = (time.perf_counter() - t0) * 1000.0
    to.join(timeout=5)
    te.join(timeout=5)
    stop.set()
    t.join(timeout=2)
    rc = os.waitstatus_to_exitcode(status)
    assert rc == 0, f"{args} failed (rc={rc}): {''.join(err_buf)}"
    return {
        "parsed": json.loads("".join(out_buf)),
        "time_ms": round(wall_ms, 1),
        "cpu_ms": round((rusage.ru_utime + rusage.ru_stime) * 1000.0, 1),
        "peak_memory_mb": round(max(rusage.ru_maxrss, max_rss_kb) / 1024.0, 1),
        "idle_memory_mb": round(last_rss_kb / 1024.0, 1),
        "threads": max_threads,
    }


def make_home(base, url, user, password, binary):
    home = tempfile.mkdtemp(prefix="lfs-perf-388-", dir=base)
    env = os.environ.copy()
    env["LAYERFS_ROOT"] = home
    env["LAYERFS_CALLER"] = "perf_388"
    p = subprocess.run(
        [binary, "store", "connect", "b388", url, "--user", user, "--password-stdin"],
        input=password + "\n",
        text=True,
        capture_output=True,
        env=env,
    )
    assert p.returncode == 0, p.stderr
    return home


def main():
    if len(sys.argv) != 5:
        print(__doc__)
        sys.exit(2)
    main_bin, cand_bin, main_commit, cand_commit = sys.argv[1:5]
    url_tpl = os.environ["LAYERFS_BENCH_PG_URL"]
    user = os.environ.get("LAYERFS_BENCH_PG_USER", "postgres")
    password = os.environ["LAYERFS_BENCH_PG_PASS"]
    cases = [
        ("store_verify_small", url_tpl.format(db="bench_small"), ["store", "verify", "b388", "--json"]),
        ("project_bld_small", url_tpl.format(db="bench_small"), ["project", "verify", "b388/bld", "--json"]),
        ("project_src_small", url_tpl.format(db="bench_small"), ["project", "verify", "b388/src", "--json"]),
        ("store_verify_large", url_tpl.format(db="bench_large"), ["store", "verify", "b388", "--json"]),
        ("project_big_large", url_tpl.format(db="bench_large"), ["project", "verify", "b388/big", "--json"]),
    ]
    out = {"main": main_commit, "change": cand_commit, "cases": {}}
    with tempfile.TemporaryDirectory(prefix="lfs-perf-388-root-") as base:
        for name, url, args in cases:
            pairs = []
            for i in range(3):
                order = [(0, main_bin), (1, cand_bin)] if i % 2 == 0 else [(1, cand_bin), (0, main_bin)]
                slot = [None, None]
                for idx, binary in order:
                    home = make_home(base, url, user, password, binary)
                    try:
                        slot[idx] = run_cli(binary, home, args)
                    finally:
                        shutil.rmtree(home, ignore_errors=True)
                assert slot[0]["parsed"] == slot[1]["parsed"], f"{name}: verdict mismatch"
                pairs.append([{k: v for k, v in s.items() if k != "parsed"} for s in slot])
            out["cases"][name] = {
                k: [
                    round(statistics.median(p[0][k] for p in pairs), 1),
                    round(statistics.median(p[1][k] for p in pairs), 1),
                ]
                for k in ("time_ms", "cpu_ms", "peak_memory_mb", "idle_memory_mb", "threads")
            }
            out["cases"][name]["pairs"] = pairs
            print(f"{name}: time {out['cases'][name]['time_ms']} ms, cpu {out['cases'][name]['cpu_ms']} ms, rss {out['cases'][name]['peak_memory_mb']} MB")
    if main_bin != cand_bin:
        Path(__file__).with_name("result.json").write_text(json.dumps(out, indent=2) + "\n")


if __name__ == "__main__":
    main()
