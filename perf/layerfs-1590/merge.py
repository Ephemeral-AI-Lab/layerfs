#!/usr/bin/env python3
"""Linux SQLite branch.merge. Run with MAIN CHANGE MAIN_COMMIT CHANGE_COMMIT.

Time a single CLI merge in a fresh process. Each arm has a new Normal Store.
Evict its closed database and WAL before measuring. Restart the host worker after setup. No mount.
Use MAIN twice first for the noise table. Only a comparison writes result.json.
"""
import ctypes
import json
import mmap
import os
import platform
import signal
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from statistics import median

SIZES = {"small": 100, "large": 1000, "opposite": 100}
COLUMNS = ("time_ms", "cpu_ms", "peak_memory_mb", "idle_memory_mb", "disk_kb")


def cold(path):
    """Require zero resident data pages. A new process also starts with no SQLite page cache."""
    size = path.stat().st_size
    if not size:
        return
    with path.open("r+b") as f:
        os.fsync(f.fileno())
        os.posix_fadvise(f.fileno(), 0, 0, os.POSIX_FADV_DONTNEED)
        with mmap.mmap(f.fileno(), size, access=mmap.ACCESS_COPY) as m:
            vec = (ctypes.c_ubyte * ((size + mmap.PAGESIZE - 1) // mmap.PAGESIZE))()
            start = ctypes.addressof(ctypes.c_char.from_buffer(m))
            if ctypes.CDLL(None).mincore(ctypes.c_void_p(start), ctypes.c_size_t(size), vec):
                raise RuntimeError("mincore failed")
            if any(v & 1 for v in vec):
                raise RuntimeError("database pages still resident")


def worker(root):
    """Match exactly this temporary home, allowing for LayerFS's home suffix."""
    mark = os.fsencode(f"LAYERFS_ROOT={root}/home")
    matches = []
    for process in Path("/proc").glob("[0-9]*"):
        try:
            if (process / "cmdline").read_bytes().split(b"\0")[1:3] == [b"worker", b"--host"]:
                if mark in (process / "environ").read_bytes().split(b"\0"):
                    matches.append(process)
        except (PermissionError, FileNotFoundError, ProcessLookupError):
            continue
    pid, = matches
    return pid


def cpu(pid):
    fields = (pid / "stat").read_text().rsplit(")", 1)[1].split()
    return (int(fields[11]) + int(fields[12])) * 1000 / os.sysconf("SC_CLK_TCK")


def memory(pid, key):
    lines = (pid / "status").read_text().splitlines()
    return next(int(s.split()[1]) for s in lines if s.startswith(key + ":")) * 1024 / 1e6


def measure(binary, root, n, grouped):
    env = dict(os.environ, LAYERFS_ROOT=str(root), LAYERFS_CALLER="user_merge_bench")

    def call(*args, edits=None):
        subprocess.run([binary, *args], env=env, check=True, stdout=subprocess.DEVNULL,
                       input=json.dumps(edits).encode() if edits else None)

    src = root / "input"
    (src / "pkg").mkdir(parents=True)
    files = [f"pkg/f{i}" for i in range(n)]
    for path in files:
        (src / path).write_text("base")
    call("home", "init")
    call("store", "create", "t")
    call("project", "init", "t/p", str(src))
    expected = {}
    for side in ("left", "right"):
        call("branch", "fork", "t/p", side, "main")
        paths = files if grouped else files[int(side == "right")::2]
        writes = {p: f"{side} {p}" for p in paths}
        expected.update(writes)
        call("file", "apply", "t/p", side, edits=[
            {"op": "write", "path": "/" + p, "content": s} for p, s in writes.items()
        ])

    db = root / "home/store/t/store.sqlite"
    wal = db.with_name("store.sqlite-wal")

    def size():
        return db.stat().st_size + (wal.stat().st_size if wal.exists() else 0)

    call("machine", "stop", "linux-host")
    call("machine", "start", "linux-host")
    pid = worker(root)
    before = size()
    cold(db)
    if wal.exists():
        cold(wal)
    args = [binary, "branch", "merge", "t/p", "left", "right", "--into", "joined", "--detail", "--json"]
    if grouped:
        args += ["--units", '["/pkg"]']
    with tempfile.TemporaryFile() as answer:
        cpu_before = cpu(pid)
        start = time.perf_counter()
        with subprocess.Popen(args, env=env, stdout=answer) as proc:
            _, status, usage = os.wait4(proc.pid, 0)
            elapsed = 1000 * (time.perf_counter() - start)
            proc.returncode = os.waitstatus_to_exitcode(status)
            if proc.returncode:
                raise RuntimeError(f"merge exited {proc.returncode}")
        answer.seek(0)
        reply = json.load(answer)
    cpu_ms = cpu(pid) - cpu_before + 1000 * (usage.ru_utime + usage.ru_stime)
    # Sum of per-process peaks is an upper bound, not a simultaneous RSS sample.
    peak = memory(pid, "VmHWM") + usage.ru_maxrss * 1024 / 1e6
    idle = memory(pid, "VmRSS")
    growth = (size() - before) / 1000
    units = [(u["unit"], u["kept"], u["changed_ours"], u["changed_theirs"], u["dropped"], u["cross_links"])
             for u in reply.get("units") or []]
    if (reply["outcome"], reply.get("overwritten"), units) != (
        "merged", [], [("/pkg", "theirs", n, n, n, 0)] if grouped else []
    ):
        raise RuntimeError(f"unexpected merge decisions: {units}")
    saved = root / "saved"
    call("project", "export", "t/p", str(saved), "--branch", "joined")
    if {str(p.relative_to(saved)) for p in saved.rglob("*")} != {"pkg", *files}:
        raise RuntimeError("unexpected output names")
    for name in ["pkg", *files]:
        p = saved / name
        if p.is_symlink() or p.stat().st_mode != (src / name).stat().st_mode:
            raise RuntimeError("type or mode changed")
        if name != "pkg" and p.read_text() != expected[name]:
            raise RuntimeError("wrong file content")
    return dict(time_ms=elapsed, cpu_ms=cpu_ms, peak_memory_mb=peak, idle_memory_mb=idle, disk_kb=growth)


def main(first, second, base, head):
    builds = [Path(first).resolve(), Path(second).resolve()]
    busy = os.getloadavg()[0] > os.cpu_count() / 2
    rows = {}
    for name, count in SIZES.items():
        runs = [[], []]
        for order in ((0, 1), (1, 0), (0, 1)):
            for arm in order:
                with tempfile.TemporaryDirectory(dir="/tmp") as tmp:
                    try:
                        runs[arm].append(measure(builds[arm], Path(tmp), count, name != "opposite"))
                    finally:
                        subprocess.run([builds[arm], "machine", "stop", "linux-host"], check=True,
                                       env=dict(os.environ, LAYERFS_ROOT=tmp, LAYERFS_CALLER="user_merge_bench"),
                                       stdout=subprocess.DEVNULL)
        pairs = {k: [[round(a[k], 3), round(b[k], 3)] for a, b in zip(*runs)] for k in COLUMNS}
        medians = {k: [median(col) for col in zip(*v)] for k, v in pairs.items()}
        rows[name] = dict(files=count, pairs=pairs, counts={}, **medians)
    print("| Case | Time (ms) | CPU (ms) | Peak (MB) | Idle (MB) | DB + WAL growth (kB) |")
    print("| --- | ---: | ---: | ---: | ---: | ---: |")
    for name, row in rows.items():
        print(f"| {name} ({row['files']}) | " + " | ".join(f"{row[k][0]} → {row[k][1]}" for k in COLUMNS) + " |")
        print(f"<!-- {name} pairs {json.dumps(row['pairs'])} -->", file=sys.stderr)
    if builds[0].samefile(builds[1]):
        return
    env = dict(os=platform.system() + " " + platform.release(), cpu=f"{platform.machine()}, {os.cpu_count()} CPUs",
               store="sqlite normal", cache="fresh CLI and worker, DB and WAL evicted and checked with mincore",
               warnings=["busy"] if busy else [])
    case = {"none": dict(goal="time_ms", env=env, **rows)}
    with Path(__file__).with_name("result.json").open("x") as f:
        json.dump(dict(main=base, change=head, cases={"merge_units": case}), f, indent=2)
        f.write("\n")


if __name__ == "__main__":
    signal.alarm(120)
    main(*sys.argv[1:])
