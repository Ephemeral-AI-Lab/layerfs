#!/usr/bin/env python3
"""Case: a three-way Branch merge with merge working notes (small, large, opposite).

    python3 perf/example/read_small_files.py <main's layerfs> <the change's layerfs> [<main's Commit> <the change's Commit>]

Copy it to perf/<repo>-<issue>/<case>.py and change the part marked THE CASE.
Give it two release builds, each with its layerfs-daemon beside it. It uses a
throwaway LayerFS home, prints the table for the pull request and writes
result.json next to itself. With the same build twice it shows the noise of
this machine and writes nothing. The mount is NFS on a Mac and FUSE on Linux.

Measuring-part changes from the example (declared in the PR):
1. cpu_ms on Linux is the script's cgroup v2 `cpu.stat` `usage_usec` delta minus
   the caller Python's own CPU delta (`os.times()` user+system): counts daemon,
   merge worker and CLI CPU at microsecond precision (example `/proc` utime+stime
   ticks are 10 ms and its `merge_workers` read `/proc/fd` so it missed workers).
2. `merge_workers` fd directory fixed from `path.parent.parent / "fd"` to
   `path.parent / "fd"` so memory (`usage`) includes merge workers' RSS too.
"""
import contextlib, hashlib, json, os, platform, re, resource, shutil, signal, subprocess, sys, tempfile, time
from pathlib import Path
from statistics import median

# ---- THE CASE -------------------------------------------------------------
CASE = "branch_merge_notes"
GOAL = "cpu_ms"  # time_ms, cpu_ms, peak_memory_mb, idle_memory_mb or disk_kb
SIZES = {"small": 1000, "large": 4000, "opposite": 1}
ITEM = "file"  # what SIZES counts


def setup(data, size):
    """Not measured: the files the project starts with."""
    for i in range(size):
        (data / f"f{i}.txt").write_text(f"base {i}\n")


def step(layerfs, mount, size):
    """Measured: a three-way Branch merge of `r` into `w` where `w` rewrote `size`
    base files and added `size` files and `r` added `size` files (no conflicts).
    Return the deterministic outcome and fast_forward flag; `measure` also
    compares `saved()` of the merged branch `w`."""
    out = layerfs("branch", "merge", "t/p", "w", "r", "-m", "merge", "--json")
    j = json.loads(out)
    return (j.get("outcome"), bool(j.get("fast_forward", False)))


# ---- Measuring: usually left as it is ---------------------------------------
PAIRS = 3
LIMIT = 120  # seconds for the whole script; over it, make SIZES smaller
HERE = Path(__file__).resolve().parent
MAC = sys.platform == "darwin"


def output(*command, **options):
    return subprocess.run(command, check=True, text=True, stdout=subprocess.PIPE, timeout=min(LIMIT, 115), **options).stdout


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


def merge_workers(home):
    """This home's host worker processes (/proc/self/exe worker --host) by open fds under home."""
    out, hs = [], str(home).encode()
    for path in Path("/proc").glob("[0-9]*/cmdline"):
        try:
            parts = path.read_bytes().split(b"\0")
        except OSError:
            continue
        if len(parts) < 2 or parts[1] != b"worker":
            continue
        try:
            for fd in (path.parent / "fd").iterdir():
                if os.readlink(fd).encode().startswith(hs):
                    out.append(int(path.parent.name))
                    break
        except OSError:
            pass
    return out



def cgroup_cpu_ms():
    """CPU ms consumed by this script's cgroup v2 (Linux only)."""
    rel = Path("/proc/self/cgroup").read_text().strip().splitlines()[0].split(":", 2)[2]
    stat = Path("/sys/fs/cgroup") / rel.lstrip("/") / "cpu.stat"
    for line in stat.read_text().splitlines():
        if line.startswith("usage_usec "):
            return int(line.split()[1]) / 1000.0
    raise RuntimeError("cgroup cpu.stat usage_usec missing")


def self_cpu_ms():
    t = os.times()
    return (t.user + t.system) * 1000.0


def layerfs_cpu_window():
    """Start/end pair: (cgroup CPU ms, caller self CPU ms)."""
    return cgroup_cpu_ms(), self_cpu_ms()


def elapsed_cpu_ms(window):
    c0, s0 = window
    return (cgroup_cpu_ms() - c0) - (self_cpu_ms() - s0)


def usage(home):
    """CPU ms so far, and memory now and at its highest in MB (daemon and merge worker)."""
    cpu = now = peak = 0
    for pid in daemons(home) + merge_workers(home):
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
    """The Store file, once SQLite has moved its side file (-wal) into it."""
    store = home / "home" / "store" / "t" / "store.sqlite"
    side = store.with_name("store.sqlite-wal")
    for _ in range(60):
        if not side.exists() or side.stat().st_size == 0:
            break
        time.sleep(0.05)
    return store.stat().st_size / 1000


def saved(folder):
    """Every saved file: its name, mode and content."""
    tree = hashlib.sha256()
    for path in sorted(folder.rglob("*")):
        content = os.readlink(path).encode() if path.is_symlink() else path.read_bytes() if path.is_file() else b""
        tree.update(repr((str(path.relative_to(folder)), path.lstat().st_mode, len(content))).encode() + content)
    return tree.hexdigest()


def measure(build, size):
    root = Path(tempfile.mkdtemp(prefix="lfs-bench-", dir=os.environ.get("LAYERFS_BENCH_TMP", "/tmp"))).resolve()
    home, data, mount = root / "home", root / "data", root / "mount"
    environment = {**os.environ, "LAYERFS_ROOT": str(home), "LAYERFS_CALLER": "user_bench"}

    def layerfs(*words, **kw):
        return output(str(build), *words, env=environment, **kw)

    def snapshot(name):
        layerfs("workspace", "commit", "host:w", "-m", "counts", "--detail")
        (root / f"{name}.log").write_text(layerfs("sandbox", "log", "host", "--store", "t"))
        if MAC:
            (root / f"{name}.json").write_text(output("nfsstat", "-c", "-f", "JSON"))

    mounted = False
    try:
        for folder in (home, data, mount):
            folder.mkdir()
        setup(data, size)
        layerfs("home", "init")
        layerfs("store", "create", "t")
        layerfs("project", "init", "t/p", str(data))
        layerfs("branch", "fork", "t/p", "w", "main")
        layerfs("branch", "fork", "t/p", "r", "main")
        left_ops = []
        for i in range(size):
            left_ops.append({"op": "write", "path": f"/f{i}.txt", "content": f"left {i}\n"})
            left_ops.append({"op": "write", "path": f"/left/f{i}.txt", "content": f"le {i}\n"})
        right_ops = [{"op": "write", "path": f"/right/f{i}.txt", "content": f"ri {i}\n"} for i in range(size)]
        layerfs("file", "apply", "t/p", "w", "-m", "left", input=json.dumps(left_ops))
        layerfs("file", "apply", "t/p", "r", "-m", "right", input=json.dumps(right_ops))
        mounted = True  # from here on, never delete the folder before the unmount
        layerfs("workspace", "mount", "t/p", "w", "--host", "--name", "w", "--path", str(mount))
        snapshot("before")
        disk, (_, _, _) = disk_kb(home), usage(home)
        win = layerfs_cpu_window()
        started = time.perf_counter()
        answer = step(layerfs, mount, size)
        took = (time.perf_counter() - started) * 1000
        cpu_taken = elapsed_cpu_ms(win)
        _, _, peak = usage(home)
        snapshot("after")
        disk_after = disk_kb(home)  # also gives the daemon a moment to go idle
        files = [str(root / f"{name}.log") for name in ("before", "after")]
        files += [str(root / f"{name}.json") for name in ("before", "after")] if MAC else []
        layerfs("project", "export", "t/p", str(root / "saved"), "--branch", "w")
        return {
            "same": (answer, saved(root / "saved")),
            "time_ms": took,
            "cpu_ms": cpu_taken,
            "peak_memory_mb": peak,
            "idle_memory_mb": usage(home)[1],
            "disk_kb": disk_after - disk,
            "counts": json.loads(output(sys.executable, str(HERE.parent / "counts.py"), *files)),
        }
    finally:
        try:
            if mounted:
                layerfs("workspace", "unmount", "host:w")
                mounted = False
        finally:
            stop_daemons(home)  # the daemon outlives its last mount
            try:
                layerfs("machine", "stop", "linux-host")
            except Exception:
                pass
            stop_daemons(home)
            if mounted:
                print(f"could not unmount {mount}: unmount it, then delete {root}", file=sys.stderr)
            else:
                shutil.rmtree(root)


def cell(key, main, change):
    percent = f" ({(change - main) / main * 100:+.0f}%)" if main else ""
    text = f"{main:,} → {change:,}{percent}"
    return f"**{text}**" if key == GOAL else text


def table(head, rows):
    print("| " + " | ".join(head) + " |\n| --- |" + " ---: |" * (len(head) - 1))
    for row in rows:
        print("| " + " | ".join(row) + " |")
    print()


def main(words):
    if len(words) not in (2, 4):
        sys.exit(__doc__)
    builds = [Path(build).resolve() for build in words[:2]]
    busy = os.getloadavg()[0] > os.cpu_count() / 2
    result, began = {}, time.monotonic()
    for name, size in SIZES.items():
        runs = [[], []]
        for pair in range(PAIRS):
            for arm in (0, 1) if pair % 2 == 0 else (1, 0):  # take turns going first
                if time.monotonic() - began > LIMIT:
                    sys.exit(f"stopped: over {LIMIT} seconds; make SIZES smaller")
                runs[arm].append(measure(builds[arm], size))
                if runs[arm][-1]["same"] != runs[0][0]["same"]:
                    sys.exit(f"stopped: {name} gives different results; a speedup must not change them")
        numbers = [key for key in runs[0][0] if key not in ("counts", "same")]
        pairs = {key: [[round(a[key], 1) + 0.0, round(b[key], 1) + 0.0] for a, b in zip(*runs)] for key in numbers}
        first = [arm[0]["counts"] for arm in runs]
        result[name] = {
            f"{ITEM}s": size,
            **{key: [median(pair[arm] for pair in pairs[key]) for arm in (0, 1)] for key in numbers},
            "pairs": pairs,
            "counts": {key: [counts.get(key) for counts in first] for key in {**first[0], **first[1]}},
        }

    names = {"time_ms": "Time, ms", "cpu_ms": "CPU, ms", "peak_memory_mb": "Peak memory, MB",
             "idle_memory_mb": "Idle memory, MB", "disk_kb": "Disk added, KB"}
    order = ["large", "small", "opposite"]
    table([CASE] + [names[key] for key in numbers],
          [[f"{name}: {SIZES[name]:,}"] + [cell(key, *result[name][key]) for key in numbers] for name in order])
    kept = [key for key in result["large"]["counts"] if key != "kernel_requests_by_type"
            and any(any(row["counts"].get(key) or [0]) for row in result.values())]
    table(["Count", "Small", "Large", f"For each {ITEM}"],
          [[key] + [f"{a:,} → {b:,}" for a, b in (result["small"]["counts"][key], result["large"]["counts"][key])]
           + [" → ".join(f"{n / SIZES['large']:.1f}" for n in result["large"]["counts"][key])] for key in kept])
    print(f"Same results on both builds. Took {time.monotonic() - began:.0f} s.")
    if busy:
        print("The machine was busy: say so in the pull request.")
    if builds[0] == builds[1]:
        print("The same build twice: these differences are noise. result.json is not written.")
        return

    path = HERE / "result.json"
    whole = json.loads(path.read_text()) if path.exists() else {"cases": {}}
    version = [json.loads(output(str(build), "--version", "--json"))["commit"] for build in builds]
    whole["main"], whole["change"] = words[2:] or version
    mount = "nfs" if MAC else "fuse"
    whole["cases"].setdefault(CASE, {})[mount] = {
        "goal": GOAL,
        "env": {
            "os": platform.platform(terse=True), "cpu": f"{platform.machine()}, {os.cpu_count()} cores",
            "store": "sqlite", "warnings": ["the machine was busy"] if busy else [],
        },
        **result,
    }
    path.write_text(json.dumps(whole, indent=2) + "\n")


if __name__ == "__main__":
    main(sys.argv[1:])
