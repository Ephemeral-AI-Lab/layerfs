#!/usr/bin/env python3
"""Linux, local SQLite, no mount. Compare the first glob page under one hidden parent.

python3 glob_page.py MAIN_CLI CHANGE_CLI MAIN_COMMIT CHANGE_COMMIT
Give the same executable twice for noise first. Use a local ext4/xfs/btrfs TMPDIR.
The CLI exits after each call. There is no daemon or idle process to account for.
"""
import ctypes
import json
import mmap
import os
import platform
import shutil
import signal
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from statistics import median

SIZES = {"small": 100, "large": 1000, "opposite": 1000}
LIMIT = 20
PROJECT = "t/p"


def cold(path):
    """Evict a private input or executable. Refuse a sample with resident pages."""
    if not path.stat().st_size:
        return
    with path.open("rb") as file:
        os.fsync(file.fileno())
        os.posix_fadvise(file.fileno(), 0, 0, os.POSIX_FADV_DONTNEED)
        with mmap.mmap(file.fileno(), 0, access=mmap.ACCESS_COPY) as data:
            bits = (ctypes.c_ubyte * ((len(data) + mmap.PAGESIZE - 1) // mmap.PAGESIZE))()
            address = ctypes.addressof(ctypes.c_char.from_buffer(data))
            if ctypes.CDLL(None).mincore(ctypes.c_void_p(address), ctypes.c_size_t(len(data)), bits):
                raise OSError("mincore failed")
            if any(page & 1 for page in bits):
                raise RuntimeError(f"input still resident: {path.name}")


def setup(main, root, size):
    data = root / "data"
    (data / "a").mkdir(parents=True)
    for n in range(2 * LIMIT):
        (data / "a" / f"{n:03}.rs").write_text("visible\n")
    for n in range(size):
        folder = data / "z" / str(n)
        folder.mkdir(parents=True)
        for i in range(10):
            (folder / f"{i}.rs").write_text("hidden\n")
    # A long home selects the direct CLI route before dialing a Unix socket.
    # Measure the entire read in one process, including CLI startup and close.
    home = root / ("direct-" + "x" * 108)
    home.mkdir()
    env = dict(os.environ, LAYERFS_ROOT=str(home), LAYERFS_CALLER="user_bench")

    def call(*args):
        subprocess.run([main, *args], check=True, env=env, stdout=subprocess.DEVNULL, timeout=15)

    call("home", "init")
    call("store", "create", "t")
    call("project", "init", PROJECT, str(data))
    call("project", "hide-path", PROJECT, "/z")
    if any(p.is_socket() for p in home.rglob("*")):
        raise RuntimeError("expected direct calls without a worker")
    wal = home / "home/store/t/store.sqlite-wal"
    if wal.exists() and wal.stat().st_size:
        raise RuntimeError("setup left an open WAL")
    home.rename(root / "seed")
    return home, env


def sample(build, home, env, detail):
    shutil.copytree(home.with_name("seed"), home)
    db = home / "home/store/t/store.sqlite"
    before = db.stat().st_size
    for path in home.rglob("*"):
        if path.is_file():
            cold(path)
    # A live worker may be using the original executable. Give this process
    # its own inode so cache eviction is verifiable and affects no other user.
    private = home.parent / "layerfs"
    shutil.copy(build, private)
    cold(private)
    command = [private, "file", "glob", PROJECT, "main", "*.rs", "--limit", str(LIMIT), "--json"]
    if detail:
        command.append("--detail")
    with tempfile.TemporaryFile() as output:
        start = time.perf_counter_ns()
        with subprocess.Popen(command, env=env, stdout=output) as proc:
            try:
                _, status, usage = os.wait4(proc.pid, 0)
                proc.returncode = os.waitstatus_to_exitcode(status)
            except BaseException:
                proc.kill()
                raise
        elapsed = (time.perf_counter_ns() - start) / 1e6
        if proc.returncode:
            raise RuntimeError(f"glob failed: {proc.returncode}")
        output.seek(0)
        answer = json.load(output)
    metrics = {
        "time_ms": elapsed,
        "cpu_ms": (usage.ru_utime + usage.ru_stime) * 1000,
        "peak_memory_mb": usage.ru_maxrss * 1024 / 1e6,
        "idle_memory_mb": 0,
        "disk_kb": (sum(p.stat().st_size for p in db.parent.glob("store.sqlite*")) - before) / 1000,
    }
    if any(p.is_socket() for p in home.rglob("*")):
        raise RuntimeError("unexpected host worker")
    shutil.rmtree(home)
    return answer, metrics


def case(builds, size, detail):
    runs = [[], []]
    first = None
    with tempfile.TemporaryDirectory() as scratch:
        home, env = setup(builds[0], Path(scratch).resolve(), size)
        for order in [(0, 1), (1, 0), (0, 1)]:
            for arm in order:
                reply, metrics = sample(builds[arm], home, env, detail)
                if first is None:
                    first = reply
                    paths = [item["path"] for item in reply["items"]]
                    if paths != [f"/a/{i:03}.rs" for i in range(LIMIT)] or not reply.get("next_cursor"):
                        raise RuntimeError("wrong first page")
                    if detail and reply.get("skipped_hidden") != 10 * size:
                        raise RuntimeError("wrong hidden count")
                    if not detail and "skipped_hidden" in reply:
                        raise RuntimeError("unexpected count")
                if reply != first:
                    raise RuntimeError("different replies, including cursors")
                runs[arm].append(metrics)
    pairs = {k: [[round(a[k], 3), round(b[k], 3)] for a, b in zip(*runs)] for k in runs[0][0]}
    return {
        "folders": size,
        "detail": detail,
        **{k: list(map(median, zip(*values))) for k, values in pairs.items()},
        "pairs": pairs,
        "counts": {"visible_rows": [LIMIT, LIMIT], "hidden_matches_returned": [first.get("skipped_hidden")] * 2},
    }


def stop(*_):
    raise TimeoutError("whole benchmark exceeded 115 seconds")


def main():
    if sys.platform != "linux" or len(sys.argv) != 5:
        sys.exit(__doc__)
    signal.signal(signal.SIGALRM, stop)
    signal.alarm(115)
    builds = [Path(p).resolve(strict=True) for p in sys.argv[1:3]]
    started = time.monotonic()
    warnings = ["high initial load"] if os.getloadavg()[0] > os.cpu_count() / 2 else []
    rows = {k: case(builds, size, k == "opposite") for k, size in SIZES.items()}
    keys = list(rows["large"]["pairs"])
    print("| case | " + " | ".join(keys) + " |\n| --- |" + " ---: |" * len(keys))
    for label, row in rows.items():
        print(f"| {label} | " + " | ".join(f"{row[k][0]} → {row[k][1]}" for k in keys) + " |")
    print(f"All replies match. {time.monotonic() - started:.2f} s.", *warnings)
    if builds[0].samefile(builds[1]):
        return
    env = {
        "os": platform.system() + " " + platform.release(),
        "cpu": f"{platform.machine()}, {os.cpu_count()} cores",
        "store": "sqlite",
        "warnings": warnings,
    }
    result = {"goal": "time_ms", "env": env, **rows}
    report = {"main": sys.argv[3], "change": sys.argv[4], "cases": {"glob": {"no_mount": result}}}
    Path(__file__).with_name("result.json").write_text(json.dumps(report, indent=2) + "\n")


if __name__ == "__main__":
    main()
