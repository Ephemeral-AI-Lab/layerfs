"""Workspace Commit with a peer deletion or an identical independent addition.

    python3 perf/layerfs-1749/workspace_merge.py MAIN CHANGE [BASE_COMMIT TASK_COMMIT]

Use a fresh TMPDIR on a supported filesystem. Each sample keeps its own
Store and logs there. Run first with MAIN as both builds to show noise.
Time and CPU cover one Commit. Cumulative daemon counts include the local
writes made since the preflight Commit. The Store starts at the peer head.
The harness follows perf/example/read_small_files.py.
"""

import contextlib
import hashlib
import json
import os
import platform
import re
import resource
import signal
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from statistics import median

SIZES = {"small": 100, "large": 1000, "opposite": 0}
ITEM = "file"
GOAL = "time_ms"


def setup(data, case, size):
    """A pre-existing directory for the peer and for our own writes."""
    bulk = data / "bulk"
    bulk.mkdir()
    if case == "peer_deletion":
        for i in range(size):
            (bulk / f"f{i}.txt").write_text(f"file {i}\n")


def prepare(layerfs, mount, case, size):
    """Make the local work and the competing Commit outside the timer."""
    (mount / "mine").write_text("mine")
    if size == 0:
        return
    if case == "peer_deletion":
        layerfs("file", "rm", "t/p", "w", "/bulk", "--recursive")
        return
    changes = []
    for i in range(size):
        name, body = f"bulk/f{i}.txt", f"file {i}\n"
        (mount / name).write_text(body)
        changes.append({"op": "write", "path": "/" + name, "content": body})
    layerfs("file", "apply", "t/p", "w", data=json.dumps(changes))


def step(layerfs, size):
    """Time just the CLI Commit. The zero-file control has no competing writer."""
    reply = json.loads(layerfs("workspace", "commit", "host:w", "-m", "counts", "--json", "--detail"))
    answer = (reply["outcome"], bool(reply.get("merged")))
    if answer != ("committed", size > 0):
        raise RuntimeError(f"unexpected Commit outcome {answer}")
    return answer, reply["commit"]


# ---- Measuring: usually left as it is ---------------------------------------
PAIRS = 3
LIMIT = 120  # seconds for the whole script; over it, make SIZES smaller
HERE = Path(__file__).resolve().parent
MAC = sys.platform == "darwin"


def output(*command, **options):
    remaining = LIMIT - (time.monotonic() - started)
    if remaining <= 0:
        raise TimeoutError("benchmark exceeded the time limit")
    return subprocess.run(command, check=True, text=True, stdout=subprocess.PIPE, timeout=remaining, **options).stdout


def daemons(home):
    """This home's LayerFS processes; never another home's."""
    if MAC:
        lines = output("ps", "-axo", "pid=,command=").splitlines()
        found = [line.split(None, 1) for line in lines]
    else:
        found = []
        for path in Path("/proc").glob("[0-9]*/cmdline"):
            try:
                found.append((path.parent.name, path.read_text().replace("\0", " ")))
            except OSError:
                pass  # it ended meanwhile
    return [int(pid) for pid, command in found if "layerfs-daemon" in command and str(home) in command]


def stop_daemons(home):
    for sent in (signal.SIGTERM, signal.SIGKILL):
        for pid in daemons(home):
            with contextlib.suppress(ProcessLookupError):
                os.kill(pid, sent)
        for _ in range(100):  # five seconds
            if not daemons(home):
                return
            time.sleep(0.05)


def usage(home):
    """CPU ms so far, and memory now and at its highest in MB."""
    cpu = now = peak = 0
    for pid in daemons(home):
        if MAC:
            minutes, seconds = output("ps", "-o", "time=", "-p", str(pid)).strip().rsplit(":", 1)
            cpu += (int(minutes) * 60 + float(seconds)) * 1000
            text = output("footprint", "-f", "bytes", "-p", str(pid))
            now += int(re.search(r"phys_footprint: (\d+)", text)[1]) / 1e6
            peak += int(re.search(r"phys_footprint_peak: (\d+)", text)[1]) / 1e6
        else:
            fields = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
            cpu += (int(fields[11]) + int(fields[12])) * 1000 / os.sysconf("SC_CLK_TCK")
            text = Path(f"/proc/{pid}/status").read_text()
            now += int(re.search(r"VmRSS:\s+(\d+)", text)[1]) / 1e3
            peak += int(re.search(r"VmHWM:\s+(\d+)", text)[1]) / 1e3
    return cpu, now, peak


def disk_kb(home):
    """The Store file and any remaining WAL after the same checkpoint wait."""
    store = home / "home" / "store" / "t" / "store.sqlite"
    side = store.with_name("store.sqlite-wal")
    for _ in range(60):
        if not side.exists() or side.stat().st_size == 0:
            break
        time.sleep(0.05)
    wal = 0
    with contextlib.suppress(FileNotFoundError):
        wal = side.stat().st_size
    return (store.stat().st_size + wal) / 1000


def saved(folder):
    """Every saved file: its name, mode and content."""
    tree = hashlib.sha256()
    for path in sorted(folder.rglob("*")):
        content = os.readlink(path).encode() if path.is_symlink() else path.read_bytes() if path.is_file() else b""
        tree.update(repr((str(path.relative_to(folder)), path.lstat().st_mode, len(content))).encode() + content)
    return tree.hexdigest()


def measure(build, case, size):
    root = Path(tempfile.mkdtemp(prefix="lfs-bench-")).resolve()
    home, data, mount = root / "home", root / "data", root / "mount"
    environment = {**os.environ, "LAYERFS_ROOT": str(home), "LAYERFS_CALLER": "user_bench"}

    def layerfs(*words, data=None):
        return output(str(build), *words, env=environment, input=data)

    def snapshot(name):
        if name == "before":
            layerfs("workspace", "commit", "host:w", "-m", "counts", "--detail")
        (root / f"{name}.log").write_text(layerfs("sandbox", "log", "host", "--store", "t"))
        if MAC:
            (root / f"{name}.json").write_text(output("nfsstat", "-c", "-f", "JSON"))

    mounted = False
    try:
        for folder in (home, data, mount):
            folder.mkdir()
        setup(data, case, size)
        layerfs("home", "init")
        layerfs("store", "create", "t")
        layerfs("project", "init", "t/p", str(data))
        layerfs("branch", "fork", "t/p", "w", "main")
        mounted = True  # from here on, never delete the folder before the unmount
        layerfs("workspace", "mount", "t/p", "w", "--host", "--name", "w", "--path", str(mount))
        snapshot("before")
        prepare(layerfs, mount, case, size)
        disk, (cpu, _, _) = disk_kb(home), usage(home)
        children = resource.getrusage(resource.RUSAGE_CHILDREN)
        started = time.perf_counter()
        answer, commit = step(layerfs, size)
        took = (time.perf_counter() - started) * 1000
        ended = resource.getrusage(resource.RUSAGE_CHILDREN)
        cpu_after, _, peak = usage(home)
        snapshot("after")
        disk_after = disk_kb(home)  # also gives the daemon a moment to go idle
        cpu_calls = (ended.ru_utime + ended.ru_stime - children.ru_utime - children.ru_stime) * 1000
        files = [str(root / f"{name}.log") for name in ("before", "after")]
        files += [str(root / f"{name}.json") for name in ("before", "after")] if MAC else []
        layerfs("project", "export", "t/p", str(root / "saved"), "--branch", "w", "--at", commit)
        return {
            "same": (answer, saved(root / "saved")),
            "time_ms": took,
            "cpu_ms": cpu_after - cpu + cpu_calls,
            "peak_memory_mb": peak,
            "idle_memory_mb": usage(home)[1],
            "disk_kb": disk_after - disk,
            "counts": json.loads(output(sys.executable, str(HERE.parent / "counts.py"), *files)),
        }
    finally:
        try:
            if mounted:
                layerfs("workspace", "unmount", "host:w", "--discard")
                mounted = False
        finally:
            stop_daemons(home)  # the daemon outlives its last mount
            if mounted:
                print(f"could not unmount {mount}: unmount it, then delete {root}", file=sys.stderr)
            else:
                print("Sample", root, flush=True)


def cell(key, main, change):
    percent = f" ({(change - main) / main * 100:+.0f}%)" if main else ""
    text = f"{main:,} → {change:,}{percent}"
    return f"**{text}**" if key == GOAL else text


def table(head, rows):
    print("| " + " | ".join(head) + " |\n| --- |" + " ---: |" * (len(head) - 1))
    for row in rows:
        print("| " + " | ".join(row) + " |")
    print()


def compare(words, case, began, whole):
    if len(words) not in (2, 4):
        sys.exit(__doc__)
    builds = [Path(build).resolve() for build in words[:2]]
    busy = os.getloadavg()[0] > os.cpu_count() / 2
    result = {}
    for name, size in SIZES.items():
        runs = [[], []]
        for pair in range(PAIRS):
            for arm in (0, 1) if pair % 2 == 0 else (1, 0):  # take turns going first
                if time.monotonic() - began > LIMIT:
                    sys.exit(f"stopped: over {LIMIT} seconds; make SIZES smaller")
                runs[arm].append(measure(builds[arm], case, size))
                if runs[arm][-1]["same"] != runs[0][0]["same"]:
                    sys.exit(f"stopped: {name} gives different results; the two builds must agree")
        numbers = [key for key in runs[0][0] if key not in ("counts", "same")]
        pairs = {key: [[round(a[key], 1) + 0.0, round(b[key], 1) + 0.0] for a, b in zip(*runs)] for key in numbers}
        first = [arm[0]["counts"] for arm in runs]
        result[name] = {
            f"{ITEM}s": size,
            **{key: [median(pair[arm] for pair in pairs[key]) for arm in (0, 1)] for key in numbers},
            "pairs": pairs,
            "counts": {key: [counts.get(key) for counts in first] for key in {**first[0], **first[1]}},
        }

    for name, row in result.items():
        print(case, name, "pairs", json.dumps(row["pairs"], sort_keys=True))
    names = {
        "time_ms": "Time, ms",
        "cpu_ms": "CPU, ms",
        "peak_memory_mb": "Peak memory, MB",
        "idle_memory_mb": "Idle memory, MB",
        "disk_kb": "Disk added, KB",
    }
    order = ["large", "small", "opposite"]
    table(
        [case] + [names[key] for key in numbers],
        [[f"{name}: {SIZES[name]:,}"] + [cell(key, *result[name][key]) for key in numbers] for name in order],
    )
    kept = [
        key
        for key in result["large"]["counts"]
        if key != "kernel_requests_by_type" and any(any(row["counts"].get(key) or [0]) for row in result.values())
    ]
    table(
        ["Count", "Small", "Large", f"For each {ITEM}"],
        [
            [key]
            + [f"{a:,} → {b:,}" for a, b in (result["small"]["counts"][key], result["large"]["counts"][key])]
            + [" → ".join(f"{n / SIZES['large']:.1f}" for n in result["large"]["counts"][key])]
            for key in kept
        ],
    )
    print(f"Same results on both builds. Took {time.monotonic() - began:.0f} s.")
    if busy:
        print("The machine was busy: say so in the pull request.")
    if builds[0] == builds[1]:
        print("The same build twice: these differences are noise. result.json is not written.")
        return

    version = [json.loads(output(str(build), "--version", "--json"))["commit"] for build in builds]
    whole["main"], whole["change"] = words[2:] or version
    mount = "nfs" if MAC else "fuse"
    whole["cases"].setdefault(case, {})[mount] = {
        "goal": GOAL,
        "counts_scope": "Local preparation writes and one measured Commit",
        "env": {
            "os": platform.platform(terse=True),
            "cpu": f"{platform.machine()}, {os.cpu_count()} cores",
            "store": "sqlite",
            "disk_scope": "Store file plus remaining WAL",
            "cache": "New Store per arm, same setup, no OS cache eviction",
            "timing": "One traced CLI Commit with --detail",
            "warnings": ["the machine was busy"] if busy else [],
        },
        **result,
    }


def deadline(signum, frame):
    raise TimeoutError("benchmark exceeded its measurement budget")


if __name__ == "__main__":
    # Match file.apply's creation mode regardless of the caller's umask.
    os.umask(0o022)
    started = time.monotonic()
    signal.signal(signal.SIGALRM, deadline)
    signal.alarm(LIMIT - 10)  # ten seconds for unmount and daemon shutdown
    report = {"cases": {}}
    for scenario in ("peer_deletion", "equal_additions"):
        compare(sys.argv[1:], scenario, started, report)
    if report["cases"]:
        (HERE / "result.json").write_text(json.dumps(report, indent=2) + "\n")
    signal.alarm(0)
