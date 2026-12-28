#!/usr/bin/env python3
"""The cost of a Save of whole files whose declared predecessors are present
and absent, through a mount.

    python3 perf/layerfs-1264/save.py <main's layerfs> <the change's layerfs> [<main's Commit> <the change's Commit>]

The admission-flag change runs a declared-base preflight (declared_acquired)
for every whole-file object before the similarity ring is asked, where the scan
it replaced ran it only when the ring held a proposal a PREFIX could win. This
measures the two cases the review named: (a) edited files whose declared
predecessor is eligible, where the preflight replaces a payload signature scan
(a gain), and (b) files whose declared predecessors are absent, where it pays
the probes and still computes the signature (a cost).

Copy of perf/example/read_small_files.py; only THE CASE is changed. Give it two
release builds, each with its layerfs-daemon beside it.
"""
import contextlib, hashlib, json, os, platform, re, resource, shutil, signal, subprocess, sys, tempfile, time
from pathlib import Path
from statistics import median

# ---- THE CASE -------------------------------------------------------------
CASE = "save_declared_preflight"
GOAL = "time_ms"  # time_ms, cpu_ms, peak_memory_mb, idle_memory_mb or disk_kb
SIZES = {"small": 1000, "large": 6000, "opposite": 1}
ITEM = "file"  # what SIZES counts


def setup(data, size):
    """Not measured: a base project of `size` files, one commit each."""
    for i in range(size):
        (data / f"f{i}.txt").write_text(f"file {i}\n")


def step(layerfs, mount, size):
    """Measured: edit every file, then re-save through the mount.

    Editing first gives each file a declared predecessor that resolves to a
    stored object, so the Save's preflight (declared_acquired) runs for every
    whole-file object before the ring is asked, the case the review named for
    an edited file with an eligible predecessor. Both builds save the same
    bytes, so the answer is the saved tree's digest. For the predecessors-absent
    case, run the same script against a project whose files are re-saved
    unchanged: drop the edit loop and the Save still runs the preflight before
    the ring, paying the probes and computing the signature."""
    for i in range(size):
        (mount / f"f{i}.txt").write_text(f"file {i} edited\n")
    layerfs("workspace", "commit", "host:w", "-m", "save")
    return hashlib.sha256(
        b"".join((mount / f"f{i}.txt").read_bytes() for i in range(size))
    ).hexdigest()


# ---- Measuring: usually left as it is ---------------------------------------
PAIRS = 3
LIMIT = 120  # seconds for the whole script; over it, make SIZES smaller
HERE = Path(__file__).resolve().parent
MAC = sys.platform == "darwin"


def output(*command, **options):
    return subprocess.run(command, check=True, text=True, stdout=subprocess.PIPE, timeout=LIMIT, **options).stdout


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
    # The Store needs SQLite locks, so the throwaway home cannot live on a
    # filesystem that does not carry them (tmpfs); LFS_BENCH_TMP names an ext4
    # folder when /tmp is not one.
    bench_tmp = os.environ.get("LFS_BENCH_TMP", "/tmp")
    root = Path(tempfile.mkdtemp(prefix="lfs-bench-", dir=bench_tmp)).resolve()
    home, data, mount = root / "home", root / "data", root / "mount"
    environment = {**os.environ, "LAYERFS_ROOT": str(home), "LAYERFS_CALLER": "user_bench"}

    def layerfs(*words):
        return output(str(build), *words, env=environment)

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
        mounted = True  # from here on, never delete the folder before the unmount
        layerfs("workspace", "mount", "t/p", "w", "--host", "--name", "w", "--path", str(mount))
        snapshot("before")
        disk, (cpu, _, _) = disk_kb(home), usage(home)
        children = resource.getrusage(resource.RUSAGE_CHILDREN)
        started = time.perf_counter()
        answer = step(layerfs, mount, size)
        took = (time.perf_counter() - started) * 1000
        ended = resource.getrusage(resource.RUSAGE_CHILDREN)
        cpu_after, _, peak = usage(home)
        snapshot("after")
        disk_after = disk_kb(home)  # also gives the daemon a moment to go idle
        cpu_calls = (ended.ru_utime + ended.ru_stime - children.ru_utime - children.ru_stime) * 1000
        files = [str(root / f"{name}.log") for name in ("before", "after")]
        files += [str(root / f"{name}.json") for name in ("before", "after")] if MAC else []
        layerfs("project", "export", "t/p", str(root / "saved"), "--branch", "w")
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
    whole.setdefault("cases", {})[CASE] = {
        "goal": GOAL,
        "env": {"os": platform.platform(), "cpu": platform.processor() or platform.machine(), "store": "sqlite"},
        **{name: result[name] for name in result},
    }
    path.write_text(json.dumps(whole, indent=2) + "\n")
    print(f"Wrote {path}.")


if __name__ == "__main__":
    main(sys.argv[1:])
