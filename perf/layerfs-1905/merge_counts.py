"""Compare two release builds on small and truncated branch merge replies.

python3 merge_counts.py MAIN CHANGE MAIN_COMMIT CHANGE_COMMIT
Run on Linux with a local TMPDIR and util-linux fincore. Each sample gets
a new Store. Stop the setup worker and verify cold inputs before merging.
Check the answer and every exported file afterwards.
"""

import hashlib
import json
import os
import platform
import signal
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from statistics import median

SIZES = {"small": 20, "large": 1025, "opposite": 150}
FIELDS = ("time_ms", "cpu_ms", "peak_memory_mb", "idle_memory_mb", "disk_kb")


def measure(build, root, name, size, fixed):
    home = root / "home"
    env = {**os.environ, "LAYERFS_ROOT": str(home), "LAYERFS_CALLER": "user_bench"}

    def call(*args, changes=None, timeout=None):
        return subprocess.check_output(
            [build, *args, "--json"],
            env=env,
            input=json.dumps(changes) if changes else None,
            text=True,
            timeout=timeout,
        )

    call("home", "init")
    try:
        call("store", "create", "t")
        return run(build, root, name, size, env, call, fixed)
    finally:
        call("machine", "stop", "linux-host", timeout=3)


def cold_start(home, store, call):
    # Retire the process that opened the Store during setup, including its
    # SQLite cache. This home and all its input files belong to this sample.
    call("machine", "stop", "linux-host")
    call("machine", "start", "linux-host")
    if any((store.parent / "open").iterdir()):
        sys.exit("INELIGIBLE: the Store is still open")
    files = [p for p in (home / "home").rglob("*") if p.is_file() and p.stat().st_size]
    if store not in files:
        sys.exit("missing Store")
    for path in files:
        with path.open("rb") as stream:
            os.fsync(stream.fileno())
            os.posix_fadvise(stream.fileno(), 0, 0, os.POSIX_FADV_DONTNEED)
    pages = subprocess.check_output(["fincore", "-bnro", "PAGES", *files], text=True).split()
    if len(pages) != len(files) or any(map(int, pages)):
        sys.exit(f"INELIGIBLE: resident pages {pages}")


def worker_pid(home):
    # The fresh worker holds its home lock before it opens the Store.
    lock = (home / "home/machine/linux-host/worker.lock").stat()
    key = f"{os.major(lock.st_dev):02x}:{os.minor(lock.st_dev):02x}:{lock.st_ino}"
    locks = (row.split() for row in Path("/proc/locks").read_text().splitlines())
    (pid,) = (int(row[4]) for row in locks if row[5] == key and row[3] == "WRITE")
    return pid


def worker_usage(pid):
    proc = Path("/proc") / str(pid)
    fields = (proc / "stat").read_text().rsplit(")", 1)[1].split()
    # Linux MAKE_PROCESS_CPUCLOCK(pid, CPUCLOCK_SCHED) aggregates all
    # threads without rounding short merges to /proc/stat ticks.
    cpu = time.clock_gettime_ns((~pid << 3) | 2)
    stats = dict(line.split(":", 1) for line in (proc / "status").read_text().splitlines())
    return (
        (pid, fields[19]),
        cpu,
        int(stats["Threads"]),
        int(stats["VmHWM"].split()[0]),
        int(stats["VmRSS"].split()[0]),
    )


def merge(cmd, out, env):
    # Popen's context manager would wait for a live child on an alarm.
    process = subprocess.Popen(cmd, stdout=out, env=env)
    try:
        _, status, usage = os.wait4(process.pid, 0)
    except BaseException:
        process.kill()
        process.wait(timeout=1)
        raise
    process.returncode = os.waitstatus_to_exitcode(status)
    if process.returncode:
        raise subprocess.CalledProcessError(process.returncode, cmd)
    return usage


def run(build, root, name, size, env, call, fixed):
    def write(path, text):
        return {"op": "write", "path": "/" + path, "content": text}

    home, data, saved = root / "home", root / "data", root / "saved"
    data.mkdir()
    units = name == "opposite"
    files = [f"f{i:04}.gen" for i in range(size)]
    if not units:
        (data / ".lww").write_text("*.gen\n")
    for file in files:
        (data / file).write_text("base\n")
    base = json.loads(call("project", "init", "t/p", data))["commit"]
    for branch in ("l", "r"):
        call("branch", "fork", "t/p", branch, "main")
        edits = [write(file, branch + "\n") for file in files]
        call("file", "apply", "t/p", branch, "--unchanged-since", base, changes=edits)

    store = home / "home/store/t/store.sqlite"

    def disk():
        return sum(p.stat().st_size for p in [store, store.with_suffix(".sqlite-wal")] if p.exists())

    cmd = [build, "branch", "merge", "t/p", "l", "r", "--detail", "--json"]
    if units:
        cmd += ["--units", json.dumps(["/" + file for file in files])]
    cold_start(home, store, call)
    before = disk()
    worker, cpu_start, threads_start, _, _ = worker_usage(worker_pid(home))
    with tempfile.TemporaryFile() as out:
        start = time.perf_counter()
        usage = merge(cmd, out, env)
        elapsed = time.perf_counter() - start
        growth = disk() - before
        (owner,) = (store.parent / "open").iterdir()
        after, cpu_end, threads_end, high, idle = worker_usage(int(owner.name))
        if after != worker or cpu_end < cpu_start:
            sys.exit("INELIGIBLE: the worker changed")
        cpu = (cpu_end - cpu_start) / 1e9
        reply_bytes = out.tell()
        out.seek(0)
        answer = json.load(out)

    # Accept an already fixed main or the old byte-limited prefix. All
    # paths in a case are the same length. The candidate must be exact.
    prefix = ["/" + file for file in files[:20]]
    exact = size if size > 20 else None
    valid = {exact}
    if not fixed:
        cost = len(prefix[0].encode()) + (192 if units else 96 + len(b"*.gen"))
        received = min(size, 16384 // cost)
        if received < size:
            valid.add(received)
    total = answer["units_count" if units else "overwritten_count"]
    kept = [(row["unit"], row["kept"]) for row in answer["units"]]
    record = json.loads(call("commit", "get", "t/p", answer["commit"], "--detail"))
    if (
        answer["outcome"] != "merged"
        or answer["overwritten"] != ([] if units else prefix)
        or kept != ([(p, "theirs") for p in prefix] if units else [])
        or total not in valid
        or answer["overwritten_count" if units else "units_count"] is not None
        or record["overwritten"] != answer["overwritten"]
        or record["overwritten_count"] != (None if units else exact)
    ):
        sys.exit(f"unexpected merge: {answer}")
    call("project", "export", "t/p", saved, "--branch", "l")
    expected = dict.fromkeys(files, b"r\n")
    if not units:
        expected[".lww"] = b"*.gen\n"
    tree = hashlib.sha256()
    for file in sorted(saved.iterdir()):
        content = file.read_bytes()
        if expected.pop(file.name) != content:
            sys.exit(f"wrong content in {file.name}")
        tree.update(repr((file.name, file.stat().st_mode, len(content))).encode() + content)
    if expected:
        sys.exit("missing saved file")
    # Sum of the CLI and worker high-water marks, excluding the stopped setup worker.
    peak = (usage.ru_maxrss + high) * 1024 / 1e6
    counts = {
        "resident_input_pages": 0,
        "worker_threads_before": threads_start,
        "worker_threads_after": threads_end,
        "cli_reply_bytes": reply_bytes,
        "cli_rows_sent": len(answer["units"]) + len(answer["overwritten"]),
        "reported_total": total,
    }
    seconds = usage.ru_utime + usage.ru_stime + cpu
    return tree.digest(), [elapsed * 1000, seconds * 1000, peak, idle * 1024 / 1e6, growth / 1000], counts


def main(main_build, change_build, base, change):
    if sys.platform != "linux":
        sys.exit("worker counters need Linux")
    builds = [Path(build).resolve() for build in (main_build, change_build)]
    busy = os.getloadavg()[0] > os.cpu_count() / 2
    case = {
        "goal": "time_ms",
        "env": {
            "os": platform.platform(terse=True),
            "cpu": f"{platform.machine()}, {os.cpu_count()} cores",
            "store": "sqlite",
            "cache": "Fresh Store, setup worker stopped, DONTNEED and fincore zero resident input pages per arm",
            "warnings": ["the machine was busy"] if busy else [],
        },
    }
    for name, size in SIZES.items():
        runs = [[], []]
        trees = set()
        counts = {}
        for order in [(0, 1), (1, 0), (0, 1)]:
            for arm in order:
                with tempfile.TemporaryDirectory() as root:
                    fixed = arm == 1 and builds[0] != builds[1]
                    tree, metrics, counters = measure(builds[arm], Path(root), name, size, fixed)
                trees.add(tree)
                if len(trees) != 1:
                    sys.exit(f"different saved trees for {name}")
                if not runs[arm]:
                    for key, value in counters.items():
                        counts.setdefault(key, []).append(value)
                runs[arm].append(metrics)
        pairs = {key: [[round(a[i], 3), round(b[i], 3)] for a, b in zip(*runs)] for i, key in enumerate(FIELDS)}
        medians = {key: [median(values) for values in zip(*rows)] for key, rows in pairs.items()}
        case[name] = {
            "files": size,
            **medians,
            "pairs": pairs,
            "counts": counts,
        }

    print("| Decisions | Time ms | CPU ms | Peak MB | Idle MB | Disk KB |")
    print("| --- | ---: | ---: | ---: | ---: | ---: |")
    for name, size in SIZES.items():
        row = [f"{a} → {b}" for a, b in (case[name][key] for key in FIELDS)]
        print(f"| {name} {size} | " + " | ".join(row) + " |")
    if busy:
        print("The machine was busy.")
    if builds[0] != builds[1]:
        path = Path(__file__).with_name("result.json")
        result = json.loads(path.read_text()) if path.exists() else {"cases": {}}
        result.update(main=base, change=change)
        result["cases"]["merge_counts"] = {"none": case}
        path.write_text(json.dumps(result, indent=2) + "\n")


if __name__ == "__main__":
    # One deadline across all pairs, with time left to reap and stop.
    signal.signal(signal.SIGALRM, lambda *_: sys.exit("benchmark deadline reached"))
    signal.alarm(115)
    main(*sys.argv[1:])
