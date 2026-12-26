"""Metadata-only Commit with PostgreSQL 10 ms away.

Run in the isolated Linux fixture in README.md. Arguments are two LayerFS
CLI paths and the two source Commits. Each invocation owns the server.
"""

import concurrent.futures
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

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent))
from example import read_small_files as bench

# 1024 distinct edits cross the old 1024-term window at 513 files.
# Rewriting one file instead exercises two different payload roots.
SIZES = {"small": 64, "large": 1024, "opposite": 1}
PAIRS = 3
CASE = "metadata_commit"
HOST = "benchpg"
DATA = Path("/pgdata/base")
SECRET = Path("/run/bench-password")
LIMIT = 112


def command(*words, **options):
    return subprocess.run(words, text=True, check=True, stdout=subprocess.PIPE, timeout=45, **options).stdout


def sql(statement):
    return command(
        "psql", "-XqAtw", "-v", "ON_ERROR_STOP=1", "-h", HOST, "-U", "postgres", "-d", "postgres", "-c", statement
    ).strip()


def cold(oid):
    """Admit only zero target shared buffers and zero resident database pages."""
    if not oid.isdecimal():
        raise ValueError("missing fixture database")
    sql("CHECKPOINT")
    sql(f"SELECT count(pg_buffercache_evict(bufferid)) FROM pg_buffercache WHERE reldatabase={oid}")
    files = sorted(p for p in (DATA / oid).iterdir() if p.is_file() and p.stat().st_size)
    if not files:
        raise ValueError("empty target")
    for path in files:
        with path.open("rb") as stream:
            # CHECKPOINT alone does not finish every setup write (for
            # example pg_internal.init). DONTNEED may leave dirty pages.
            os.fdatasync(stream.fileno())
            os.posix_fadvise(stream.fileno(), 0, 0, os.POSIX_FADV_DONTNEED)
    cached = command("fincore", "--noheadings", "--bytes", "--output", "RES", *files)
    pages = dict(zip(files, map(int, cached.split()), strict=True))
    if any(pages.values()):
        retained = [(f.name, n) for f, n in pages.items() if n]
        sys.exit(f"ineligible: {sum(pages.values())} database bytes resident, first files: {retained[:5]}")
    if sql(f"SELECT count(*) FROM pg_buffercache WHERE reldatabase={oid}") != "0":
        sys.exit("ineligible: shared buffers resident")


def setup(data, size):
    for i in range(size):
        path = data / f"f{i:04}.bin"
        path.write_bytes(i.to_bytes(4, "little") * 1024)
        path.chmod(0o644)


def step(layerfs, mount, size):
    for i in range(size):
        path = mount / f"f{i:04}.bin"
        if size == 1:
            path.write_bytes(b"changed")
        else:
            path.chmod(0o600)
    layerfs("workspace", "commit", "host:w", "-m", "save")


def verify(folder, size):
    if len(list(folder.iterdir())) != size:
        sys.exit("wrong number of files")
    for i in range(size):
        path = folder / f"f{i:04}.bin"
        mode, expected = (0o644, b"changed") if size == 1 else (0o600, i.to_bytes(4, "little") * 1024)
        if path.is_symlink() or path.stat().st_mode & 0o7777 != mode or path.read_bytes() != expected:
            sys.exit(f"wrong file after Commit: {path.name}")
    return bench.saved(folder)


def prepare(build, size):
    root = Path(tempfile.mkdtemp(prefix="lfs-bench-", dir="/tmp")).resolve()
    home, data, mount = root / "home", root / "data", root / "mount"
    environment = {**os.environ, "LAYERFS_ROOT": str(home), "LAYERFS_CALLER": "user_bench"}
    db = "lfs_" + os.urandom(8).hex()

    def layerfs(*words, **options):
        return command(str(build), *words, env=environment, **options)

    try:
        for folder in (home, data, mount):
            folder.mkdir()
        setup(data, size)
        sql(f"CREATE DATABASE {db}")
        oid = sql(f"SELECT oid FROM pg_database WHERE datname='{db}'")
        layerfs("home", "init")
        layerfs(
            "store",
            "connect",
            "t",
            f"postgresql://{HOST}:5432/{db}",
            "--user",
            "postgres",
            "--password-stdin",
            input=SECRET.read_text(),
        )
        layerfs("store", "attach", "t", "--machine", "linux-host")
        layerfs("project", "init", "t/p", str(data))
        layerfs("branch", "fork", "t/p", "w", "main")
        return root, db, oid, layerfs
    except BaseException:
        shutil.rmtree(root)
        raise


def measure(prepared, size):
    root, db, oid, layerfs = prepared
    home, mount = root / "home", root / "mount"

    def snapshot(name):
        layerfs("workspace", "commit", "host:w", "-m", "counts", "--detail")
        p = root / f"{name}.log"
        p.write_text(layerfs("sandbox", "log", "host", "--store", "t"))
        return p

    mounted = False
    try:
        disk = int(sql(f"SELECT pg_database_size('{db}')"))
        cold(oid)
        children = resource.getrusage(resource.RUSAGE_CHILDREN)
        start = time.perf_counter()
        layerfs("workspace", "mount", "t/p", "w", "--host", "--name", "w", "--path", str(mount))
        mounted = True
        before = snapshot("before")
        editing = time.perf_counter()
        step(layerfs, mount, size)
        end = time.perf_counter()
        ended = resource.getrusage(resource.RUSAGE_CHILDREN)
        cpu, _, peak = bench.usage(home)
        after = snapshot("after")
        disk_after = int(sql(f"SELECT pg_database_size('{db}')"))
        idle = bench.usage(home)[1]
        counts = json.loads(command(sys.executable, HERE.parent / "counts.py", before, after))
        if not counts.get("pg_round_trips") or not counts.get("kernel_requests"):
            sys.exit("missing PostgreSQL or FUSE counts")
        return {
            "time_ms": (end - start) * 1000,
            "step_ms": (end - editing) * 1000,
            "cpu_ms": cpu + (ended.ru_utime + ended.ru_stime - children.ru_utime - children.ru_stime) * 1000,
            "peak_memory_mb": peak,
            "idle_memory_mb": idle,
            "disk_kb": (disk_after - disk) / 1000,
            "counts": counts,
        }
    finally:
        try:
            if mounted:
                layerfs("workspace", "unmount", "host:w", "--discard")
                mounted = False
        finally:
            bench.stop_daemons(home)
            if not mounted and (mount.is_mount() or bench.daemons(home)):
                sys.exit("failed to detach the temporary home")


def proof(fixture, size):
    root, _, _, layerfs = fixture
    layerfs("project", "export", "t/p", str(root / "saved"), "--branch", "w")
    return verify(root / "saved", size)


def compare(builds, size):
    runs = [[], []]
    # Set up six separate databases and client homes for this shape. Join
    # every setup job before the first cache check. Never overlap timings.
    order = [i for pair in range(PAIRS) for i in ((0, 1) if pair % 2 == 0 else (1, 0))]
    jobs = []
    try:
        with concurrent.futures.ThreadPoolExecutor(max_workers=3) as pool:
            for arm in order:
                jobs.append(pool.submit(prepare, builds[arm], size))
            ready = [job.result() for job in jobs]
            for arm, fixture in zip(order, ready, strict=True):
                sample = measure(fixture, size)
                runs[arm].append(sample)
                print(size, len(runs[arm]), arm, round(sample["time_ms"], 2), flush=True)

            # Export the immutable results after all timed work and unmounts.
            # Use the same setup pool. No verification overlaps a measurement.
            hashes = list(pool.map(lambda item: proof(item, size), ready))
            if len(set(hashes)) != 1:
                sys.exit("saved data differs")
    finally:
        for job in jobs:
            if not job.cancelled() and job.exception() is None:
                root = job.result()[0]
                if (root / "mount").is_mount() or bench.daemons(root / "home"):
                    print(f"Inspect the temporary home at {root}", file=sys.stderr)
                else:
                    shutil.rmtree(root)
    keys = [key for key in runs[0][0] if key != "counts"]
    pairs = {key: [[round(a[key], 2), round(b[key], 2)] for a, b in zip(*runs)] for key in keys}
    first, second = runs[0][0]["counts"], runs[1][0]["counts"]
    return {
        "files": size,
        **{key: [median(pair[i] for pair in values) for i in (0, 1)] for key, values in pairs.items()},
        "pairs": pairs,
        "counts": {key: [first.get(key), second.get(key)] for key in {**first, **second}},
        "saved_sha256": hashes[0],
    }


def main():
    if len(sys.argv) != 5 or not all(re.fullmatch("[0-9a-f]{66}", v) for v in sys.argv[3:]):
        sys.exit("expected two CLI paths followed by the two LayerFS source Commits")
    if os.getuid() == 0 or not sys.platform.startswith("linux") or not SECRET.is_file():
        sys.exit("use the non-root Linux fixture")
    builds = [Path(p).resolve() for p in sys.argv[1:3]]
    noise = builds[0] == builds[1]
    path = HERE / "result.json"
    if not noise and path.exists():
        sys.exit("result.json exists, use a fresh copy for a review")
    if sql("SHOW server_version_num") != "170012":
        sys.exit("use the paired PostgreSQL version")
    busy = os.getloadavg()[0] > os.cpu_count() / 2
    started = time.monotonic()
    result = {name: compare(builds, size) for name, size in SIZES.items()}
    headers = ["time_ms", "step_ms", "cpu_ms", "peak_memory_mb", "idle_memory_mb", "disk_kb"]
    bench.table(
        [CASE, *headers], [[name, *[bench.cell(key, *row[key]) for key in headers]] for name, row in result.items()]
    )
    for name, row in result.items():
        print(name, "pairs", row["pairs"]["time_ms"], "trips", row["counts"]["pg_round_trips"])
    print(f"Same exported bytes and modes. Took {time.monotonic() - started:.1f} s.")
    if busy:
        print("Busy at admission")
    if noise:
        print("Main against itself. No result.json written.")
        return
    env = {
        "os": f"Linux {platform.release()}",
        "cpu": f"{platform.machine()}, {os.cpu_count()} logical processors",
        "store": "PostgreSQL 17.12, local, 10 ms added to server egress",
        "cache": "fresh database, zero shared buffers and file pages before mount",
        "warnings": ["busy at admission"] if busy else [],
    }
    results = {
        "main": sys.argv[3],
        "change": sys.argv[4],
        "cases": {CASE: {"fuse": {"goal": "time_ms", "env": env, **result}}},
    }
    with path.open("x") as out:
        json.dump(results, out, indent=2, sort_keys=True)
        out.write("\n")


if __name__ == "__main__":

    def stop(_signal, _frame):
        raise TimeoutError("mini benchmark exceeded its wall limit")

    signal.signal(signal.SIGALRM, stop)
    signal.alarm(LIMIT)
    main()
