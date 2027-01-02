"""Linux, cold SQLite Store and object cache per sample. OS cache uncontrolled.
Append case.rs to engine/crates/layerfs-store-service/tests/read_round_trips/level_chunks.rs
on main and the change. Build both with cargo test --locked --release
-p layerfs-store-service --test read_round_trips --no-run. Pass the two test
executables and corresponding LayerFS revisions to this script. Use an empty
working directory and scratch TMPDIR. Fixture construction is outside timing.
"""
import json
import os
import platform
import signal
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path


def sample(pid, root):
    disk = sum(f.stat().st_blocks * 512 for f in root.rglob("*") if f.is_file())
    status = {}
    for line in Path(f"/proc/{pid}/status").read_text().splitlines():
        name, _, value = line.partition(":")
        if name in ("VmRSS", "VmHWM", "Threads"):
            status[name] = int(value.split()[0])
    return status, time.clock_gettime_ns((~pid << 3) | 2), disk


def run(exe, size, files, deep):
    with tempfile.TemporaryDirectory() as folder:
        env = dict(os.environ, TMPDIR=folder, LAYERFS_ROOT=folder + "/home", MARKERS=str(size))
        env.pop("FILES_ONLY", None)
        env.pop("DEEP", None)
        if deep:
            env["DEEP"] = "1"
        if files:
            env["FILES_ONLY"] = "1"
        cmd = [exe, "--exact", "level_chunks::measure_walked", "--ignored", "--nocapture"]
        with subprocess.Popen(cmd, env=env, text=True, stdin=subprocess.PIPE,
                              stdout=subprocess.PIPE) as child:
            samples = []
            result = None
            try:
                for line in child.stdout:
                    if line.strip() == "SAMPLE":
                        samples.append(sample(child.pid, Path(folder)))
                        child.stdin.write("\n")
                        child.stdin.flush()
                    elif line.startswith("GLOB "):
                        result = line.split(maxsplit=2)
                if child.wait() or result is None:
                    raise RuntimeError("fixture or glob parity check failed")
            finally:
                if child.poll() is None:
                    child.kill()
                    child.wait()
    (before, cpu, disk), (after, end, used) = samples
    _, elapsed, work = result
    counts = json.loads(work)
    return dict(time_ms=int(elapsed) / 1e6, cpu_ms=(end - cpu) / 1e6,
                peak_memory_mb=after["VmHWM"] / 1024, idle_memory_mb=before["VmRSS"] / 1024,
                retained_mb=after["VmRSS"] / 1024, threads=max(before["Threads"], after["Threads"]),
                disk_kb=(used - disk) / 1024, statements=counts["statements"],
                returned_bytes=counts["returned_bytes"])


def main(first, second, base, revision):
    case = dict(goal="time_ms", env=dict(os=platform.system(), cpu=platform.machine(),
                store="sqlite", warnings=["Peak RSS includes setup. Threads sampled at call boundaries."]))
    for name, size in [("deep", 32), ("small", 200), ("large", 4500), ("opposite", 1000)]:
        pairs = {}
        files = name == "opposite"
        deep = name == "deep"
        for reverse in (False, True, False):
            order = (second, first) if reverse else (first, second)
            row = [run(exe, size, files, deep) for exe in order]
            if reverse:
                row.reverse()
            for key in row[0]:
                pairs.setdefault(key, []).append([item[key] for item in row])
            print(name, pairs["time_ms"][-1], flush=True)
        summary = {key: list(map(statistics.median, zip(*values))) for key, values in pairs.items()}
        counts = {key: summary.pop(key) for key in ("statements", "returned_bytes")}
        case[name] = dict(directories=1 if deep else (0 if files else size),
                          removed=size if files or deep else 2 * size,
                          counts=counts, pairs=pairs, **summary)
    if base == revision:
        return
    data = dict(main=base, change=revision, cases=dict(walked=dict(sqlite=case)))
    Path("result.json").write_text(json.dumps(data, indent=2) + "\n")


if __name__ == "__main__":
    signal.signal(signal.SIGALRM, lambda *_: sys.exit("benchmark timeout"))
    signal.alarm(120)
    main(*sys.argv[1:])
