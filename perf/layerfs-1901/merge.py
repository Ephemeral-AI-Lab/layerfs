#!/usr/bin/env python3
"""Compare two release builds on branch merge, with and without a lost rule unit.

python3 merge.py MAIN CHANGE MAIN_COMMIT CHANGE_COMMIT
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

SIZES = {"small": 1, "large": 1024, "opposite": 1024}
UNTOUCHED = {"small": 4096, "large": 16384, "opposite": 0}
FIELDS = ("time_ms", "cpu_ms", "peak_memory_mb", "idle_memory_mb", "disk_kb")


def measure(build, root, name, size):
    home = root / "home"
    env = {**os.environ, "LAYERFS_ROOT": str(home), "LAYERFS_CALLER": "user_bench"}

    def call(*args, changes=None):
        return subprocess.check_output(
            [build, *args, "--json"], env=env, input=json.dumps(changes) if changes else None, text=True
        )

    call("home", "init")
    call("store", "create", "t")
    try:
        return run(build, root, name, size, env, call)
    finally:
        call("machine", "stop", "linux-host")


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


def worker_usage(store):
    # Only this Store's host worker holds it between the calls.
    (pid,) = (store.parent / "open").iterdir()
    proc = Path("/proc") / str(int(pid.name))
    fields = (proc / "stat").read_text().rsplit(")", 1)[1].split()
    cpu = (int(fields[11]) + int(fields[12])) / os.sysconf("SC_CLK_TCK")
    stats = dict(line.split(":", 1) for line in (proc / "status").read_text().splitlines())
    return cpu, int(stats["VmHWM"].split()[0]), int(stats["VmRSS"].split()[0])


def run(build, root, name, size, env, call):
    def write(path, text):
        return {"op": "write", "path": "/" + path, "content": text}

    home, data, saved = root / "home", root / "data", root / "saved"
    data.mkdir()
    (data / ".lww").write_text("# no base rules\n")
    untouched = {f"old{i}.gen": b"unchanged\n" for i in range(UNTOUCHED[name])}
    for filename, contents in untouched.items():
        (data / filename).write_bytes(contents)
    base = json.loads(call("project", "init", "t/p", data))["commit"]
    units = name != "opposite"
    left = [write(".lww" if units else "left", "*.gen\n")]
    if name == "large":
        left.append(write("local.src", "kept\n"))
    right = [write(".lww", "right.unused\n")] + [write(f"f{i}", f"{i}\n") for i in range(size)]
    for branch, edits in [("l", left), ("r", right)]:
        call("branch", "fork", "t/p", branch, "main")
        call("file", "apply", "t/p", branch, "--unchanged-since", base, changes=edits)

    store = home / "home/store/t/store.sqlite"

    def disk():
        return sum(p.stat().st_size for p in [store, store.with_suffix(".sqlite-wal")] if p.exists())

    cmd = [build, "branch", "merge", "t/p", "l", "r", "--detail", "--json"]
    if units:
        cmd += ["--units", '["/.lww"]']
    cold_start(home, store, call)
    before = disk()
    with tempfile.TemporaryFile() as out:
        start = time.perf_counter()
        with subprocess.Popen(cmd, stdout=out, env=env) as process:
            _, status, usage = os.wait4(process.pid, 0)
            elapsed = time.perf_counter() - start
            process.returncode = os.waitstatus_to_exitcode(status)
            if process.returncode:
                raise subprocess.CalledProcessError(process.returncode, cmd)
        cpu, high, idle = worker_usage(store)
        growth = disk() - before
        out.seek(0)
        answer = json.load(out)

    kept = [(row["unit"], row["kept"]) for row in answer.get("units") or []]
    if answer["outcome"] != "merged" or answer.get("overwritten") or kept != ([("/.lww", "theirs")] if units else []):
        sys.exit(f"unexpected merge: {answer}")
    call("project", "export", "t/p", saved, "--branch", "l")
    expected = untouched | {entry["path"][1:]: entry["content"].encode() for entry in left + right}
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
    total = usage.ru_utime + usage.ru_stime + cpu
    return tree.digest(), [elapsed * 1000, total * 1000, peak, idle * 1024 / 1e6, growth / 1000]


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
        for order in [(0, 1), (1, 0), (0, 1)]:
            for arm in order:
                with tempfile.TemporaryDirectory() as root:
                    tree, metrics = measure(builds[arm], Path(root), name, size)
                trees.add(tree)
                if len(trees) != 1:
                    sys.exit(f"different saved trees for {name}")
                runs[arm].append(metrics)
        pairs = {key: [[round(a[i], 3), round(b[i], 3)] for a, b in zip(*runs)] for i, key in enumerate(FIELDS)}
        medians = {key: [median(values) for values in zip(*rows)] for key, rows in pairs.items()}
        case[name] = {
            "files": size, "unchanged": UNTOUCHED[name],
            **medians, "pairs": pairs, "counts": {"resident_input_pages": [0, 0]},
        }

    print("| Incoming / unchanged | Time ms | CPU ms | Peak MB | Idle MB | Disk KB |")
    print("| --- | ---: | ---: | ---: | ---: | ---: |")
    for name, size in SIZES.items():
        row = [f"{a} → {b}" for a, b in (case[name][key] for key in FIELDS)]
        print(f"| {name} {size} / {case[name]['unchanged']} | " + " | ".join(row) + " |")
    if busy:
        print("The machine was busy.")
    if builds[0] != builds[1]:
        path = Path(__file__).with_name("result.json")
        result = json.loads(path.read_text()) if path.exists() else {"cases": {}}
        result.update(main=base, change=change)
        result["cases"]["merge_rule_unit"] = {"none": case}
        path.write_text(json.dumps(result, indent=2) + "\n")


if __name__ == "__main__":
    signal.signal(signal.SIGALRM, lambda *_: sys.exit("stopped after 120 seconds"))
    signal.alarm(120)
    main(*sys.argv[1:])
