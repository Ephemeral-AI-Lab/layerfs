"""Cold project.stats with one hidden alias per file, Linux, no mount.

Compare the correct 256-root fix (aa6137e6bd) with 1,024 (49ce00fd05).
On the same main, apply the respective stats.rs changes and append case.rs
to engine/crates/layerfs-store-service/tests/read_round_trips/level_chunks.rs
on two measurement branches. Build each with cargo test --locked --release
-p layerfs-store-service --test read_round_trips --no-run. Pass the two test
executables and LayerFS revisions. Use a scratch ext4 TMPDIR. For PostgreSQL
use an isolated LAYERFS_TEST_POSTGRES_URL and psql. Add latency externally.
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

PG = os.environ.get("LAYERFS_TEST_POSTGRES_URL")
BACKEND = "postgresql" if PG else "sqlite"


def sample(pid, root):
    if PG:
        disk = int(subprocess.check_output([
            "psql", "-XAt", "-d", PG, "-c", "select pg_database_size(current_database())"
        ]))
    else:
        disk = sum(f.stat().st_blocks * 512 for f in root.rglob("*") if f.is_file())
    fields = {}
    for line in Path(f"/proc/{pid}/status").read_text().splitlines():
        key, _, value = line.partition(":")
        if key in ("VmRSS", "VmHWM", "Threads"):
            fields[key] = int(value.split()[0])
    # Linux process CPU clock for the test executable, including its threads.
    cpu = time.clock_gettime_ns((~pid << 3) | 2)
    return fields, cpu, disk


def run(exe, size):
    with tempfile.TemporaryDirectory() as folder:
        env = dict(os.environ, TMPDIR=folder, LAYERFS_ROOT=folder + "/home", STATS_LINKS=str(size))
        cmd = [exe, "--exact", "level_chunks::measure_hidden_lengths", "--ignored", "--nocapture"]
        with subprocess.Popen(cmd, env=env, text=True, stdin=subprocess.PIPE,
                              stdout=subprocess.PIPE) as child:
            samples = []
            signalled = False
            result = None
            try:
                for line in child.stdout:
                    if line.strip() == "SAMPLE":
                        # Optionally signal an external PostgreSQL delay proxy.
                        flag = Path("latency")
                        if PG and samples and signalled:
                            flag.unlink(missing_ok=True)
                        samples.append(sample(child.pid, Path(folder)))
                        if PG and len(samples) == 1:
                            flag.touch(exist_ok=False)
                            signalled = True
                        child.stdin.write("\n")
                        child.stdin.flush()
                    elif line.startswith("HIDDEN_LENGTHS "):
                        result = line.split(maxsplit=2)
                if child.wait() or result is None:
                    raise RuntimeError("the fixture or its visible count and byte checks failed")
            finally:
                if signalled and len(samples) == 1:
                    flag.unlink(missing_ok=True)
                if child.poll() is None:
                    child.kill()
    (before, cpu, disk), (after, end, used) = samples
    _, elapsed, work = result
    counts = json.loads(work)
    return dict(time_ms=int(elapsed) / 1e6, cpu_ms=(end - cpu) / 1e6,
                peak_memory_mb=after["VmHWM"] / 1024, idle_memory_mb=before["VmRSS"] / 1024,
                threads=max(before["Threads"], after["Threads"]), disk_kb=(used - disk) / 1024,
                statements=counts["statements"], round_trips=counts["round_trips"])


def main(first, second, base, revision):
    goal = "round_trips" if PG else "statements"
    case = dict(goal=goal, env=dict(os=platform.system(), cpu=platform.machine(),
                                    store=BACKEND, warnings=[]))
    for name, size in [("small", 495), ("large", 4950), ("opposite", 1)]:
        pairs = {}
        for reverse in (False, True, False):
            row = [run(exe, size) for exe in ([second, first] if reverse else [first, second])]
            if reverse:
                row.reverse()
            for key in row[0]:
                pairs.setdefault(key, []).append([item[key] for item in row])
        summary = {key: list(map(statistics.median, zip(*values))) for key, values in pairs.items()}
        counts = {key: summary.pop(key) for key in ("statements", "round_trips")}
        case[name] = dict(files=size, counts=counts, pairs=pairs, **summary)
    for key in ("small", "large", "opposite"):
        print(key, case[key]["counts"], case[key]["time_ms"])
    if base != revision:
        path = Path("result.json")
        data = json.loads(path.read_text()) if path.exists() else dict(main=base, change=revision, cases={})
        if (data["main"], data["change"]) != (base, revision):
            raise ValueError("different revisions in result.json")
        data["cases"].setdefault("hidden_links", {})[BACKEND] = case
        path.write_text(json.dumps(data, indent=2) + "\n")


if __name__ == "__main__":
    signal.signal(signal.SIGALRM, lambda *_: sys.exit("benchmark timeout"))
    signal.alarm(120)
    main(*sys.argv[1:])
