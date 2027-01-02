#!/usr/bin/env python3
"""Compare inline SQLite and PostgreSQL storage_gate_bench b1 before/after #525.

    LAYERFS_TEST_POSTGRES_URL=postgresql://... \\
        python3 perf/layerfs-project-525/inline_contract.py \\
            <main_bin> <change_bin> <main_commit> <change_commit>

Runs 3 alternating pairs for noise (main vs main) and 3 alternating pairs for
main vs change against SQLite and (when LAYERFS_TEST_POSTGRES_URL is set)
PostgreSQL, verifies identical catalog row counts and cold-read bytes across
arms, enforces a 120-second self-stop deadline, and records both sections with
pinned commit SHAs in perf/layerfs-project-525/result.json.
"""

import argparse
import json
import os
import platform
import re
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from statistics import median

HERE = Path(__file__).resolve().parent
WORKLOAD_ENV = {"VERSIONS": "8", "FILES_CHUNKED": "2", "FILES_SMALL": "16"}
PAIRS = 3
DEADLINE_SECONDS = 120.0
FIELDS = [
    "wall_ms",
    "cpu_ms",
    "peak_memory_mb",
    "write_ms",
    "write_statements",
    "write_round_trips",
    "read_ms",
    "read_statements",
    "read_round_trips",
    "catalog_rows",
    "catalog_bytes",
]


def parse_kv(line):
    return dict(re.findall(r"([a-z0-9_]+)=([0-9.eE+-]+)", line))


def maxrss_to_mb(ru_maxrss):
    # macOS/Darwin reports ru_maxrss in bytes; Linux reports KiB.
    if sys.platform == "darwin":
        return ru_maxrss / (1024.0 * 1024.0)
    return ru_maxrss / 1024.0


def remaining_timeout(deadline):
    left = deadline - time.monotonic()
    if left <= 0:
        raise TimeoutError(f"benchmark exceeded {DEADLINE_SECONDS:.0f}s self-stop deadline")
    return left


def run_once(binary, engine, temp_dir, label, pg_url, deadline):
    env = {**os.environ, **WORKLOAD_ENV}
    if engine == "sqlite":
        cmd = [str(binary), "b1", "sqlite", str(temp_dir), label]
    else:
        schema = f"bench525_{label}_{int(time.time() * 1000) % 10_000_000}"
        cmd = [str(binary), "b1", "postgresql", pg_url, schema, label]
    with tempfile.TemporaryFile("w+") as out_f, tempfile.TemporaryFile("w+") as err_f:
        start = time.monotonic()
        proc = subprocess.Popen(cmd, stdout=out_f, stderr=err_f, env=env)
        while True:
            try:
                remaining_timeout(deadline)
            except TimeoutError:
                proc.kill()
                proc.wait()
                raise
            pid, status, after = os.wait4(proc.pid, os.WNOHANG)
            if pid == proc.pid:
                break
            time.sleep(0.05)
        wall_ms = (time.monotonic() - start) * 1000.0
        out_f.seek(0)
        err_f.seek(0)
        stdout = out_f.read()
        stderr = err_f.read()
    if status != 0:
        raise RuntimeError(f"{engine} {label} exited {status}:\n{stdout}\n{stderr}")
    cpu_ms = (after.ru_utime + after.ru_stime) * 1000.0
    peak_mb = maxrss_to_mb(after.ru_maxrss)
    lines = {}
    for line in stdout.splitlines():
        if line.startswith(f"{label} "):
            key = line.split()[1].rstrip(":")
            lines[key] = parse_kv(line)
    write = lines["write"]
    read = lines["cold_read"]
    catalog = lines["catalog"]
    return {
        "wall_ms": round(wall_ms, 2),
        "cpu_ms": round(cpu_ms, 2),
        "peak_memory_mb": round(peak_mb, 2),
        "write_ms": float(write["save_total_ms"]),
        "write_statements": int(write["statements"]),
        "write_round_trips": int(write["round_trips"]),
        "read_ms": float(read["ms"]),
        "read_bytes": int(read["bytes"]),
        "read_statements": int(read["statements"]),
        "read_round_trips": int(read["round_trips"]),
        "catalog_rows": int(catalog["rows"]),
        "catalog_bytes": int(catalog["object_location_bytes"]),
    }


def measure_engine(left_bin, right_bin, engine, pg_url, pairs, tag, deadline):
    pair_rows = []
    with tempfile.TemporaryDirectory(prefix=f"lfs525-{engine}-{tag}-") as tmp:
        tmp_path = Path(tmp)
        for idx in range(pairs):
            order = (
                ("left", left_bin),
                ("right", right_bin),
            ) if idx % 2 == 0 else (
                ("right", right_bin),
                ("left", left_bin),
            )
            results = {}
            for arm, binary in order:
                results[arm] = run_once(
                    binary, engine, tmp_path, f"{tag}_{arm}{idx}", pg_url, deadline
                )
            for field in ("read_bytes", "catalog_rows"):
                if results["left"][field] != results["right"][field]:
                    raise RuntimeError(
                        f"{engine} {tag} pair {idx} mismatch on {field}: "
                        f"{results['left'][field]} vs {results['right'][field]}"
                    )
            pair_rows.append((results["left"], results["right"]))
    summary = {
        "goal": "wall_ms",
        "env": {
            "os": platform.platform(),
            "cpu": f"{platform.machine()}, {os.cpu_count()} cores",
            "store": engine,
            "workload": {k: int(v) for k, v in WORKLOAD_ENV.items()},
        },
        "pairs": {},
    }
    for field in FIELDS:
        vals = [[m[field], c[field]] for m, c in pair_rows]
        summary["pairs"][field] = vals
        summary[field] = [
            round(median(v[0] for v in vals), 2),
            round(median(v[1] for v in vals), 2),
        ]
    return summary


def print_table(label, cases):
    print(f"\n=== {label} ===")
    for engine, data in cases.items():
        print(f"[{engine}]")
        for field in (
            "wall_ms",
            "cpu_ms",
            "peak_memory_mb",
            "write_ms",
            "write_statements",
            "write_round_trips",
            "read_ms",
            "read_statements",
            "read_round_trips",
            "catalog_rows",
        ):
            m, c = data[field]
            print(f"  {field:20s}: left={m:<10} right={c:<10}")


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("main_bin")
    parser.add_argument("change_bin")
    parser.add_argument("main_commit")
    parser.add_argument("change_commit")
    parser.add_argument("--pairs", type=int, default=PAIRS)
    parser.add_argument("--noise-only", action="store_true")
    parser.add_argument("--output", default=str(HERE / "result.json"))
    args = parser.parse_args()

    pg_url = os.environ.get("LAYERFS_TEST_POSTGRES_URL")
    engines = ["sqlite"] + (["postgresql"] if pg_url else [])
    deadline = time.monotonic() + DEADLINE_SECONDS

    noise = {}
    for engine in engines:
        noise[engine] = measure_engine(
            args.main_bin, args.main_bin, engine, pg_url, args.pairs, "noise", deadline
        )
    print_table("noise (main vs main)", noise)
    if args.noise_only:
        return

    main_vs_change = {}
    for engine in engines:
        main_vs_change[engine] = measure_engine(
            args.main_bin,
            args.change_bin,
            engine,
            pg_url,
            args.pairs,
            "cmp",
            deadline,
        )
    print_table("main vs change", main_vs_change)

    out = {
        "main": args.main_commit,
        "change": args.change_commit,
        "cases": {
            "storage_gate_bench_b1": {
                "noise": noise,
                "main_vs_change": main_vs_change,
            }
        },
    }
    Path(args.output).write_text(json.dumps(out, indent=2) + "\n")


if __name__ == "__main__":
    main()
