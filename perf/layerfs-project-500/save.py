#!/usr/bin/env python3
"""What follows a finished Save in Init, a Commit and a Branch merge.

    python3 perf/layerfs-project-500/save.py <main's layerfs> <the change's layerfs> [<main's Commit> <the change's Commit>]

On Linux, with two release builds and no mount: Init of a tree of folders, one
Commit that adds a file to each folder, and five merges of that Commit into a
Branch that changed something else, each as a new Branch. The sizes are the
numbers of changed folders: a few, as many as a merge keeps in memory, and one
more. It uses a throwaway home on TMPDIR, prints a table and writes result.json
next to itself. With the same build twice it shows the noise and writes nothing.

The merge's time is that of its five merges together. Peak memory is the highest
the process had since it started: a Commit and a merge share one, so the merge's
number can be one the Commit reached. Nothing here measures the member map that
waves in flight share: only a PostgreSQL Store has waves in flight.
"""
import contextlib, hashlib, json, os, platform, shutil, signal, sqlite3, subprocess, sys, tempfile, time
from pathlib import Path
from statistics import median

SIZES = {"small": 100, "at_the_limit": 4096, "past_the_limit": 4097}
CASES = ["init", "commit", "merge"]
MERGES = 5
PAIRS = 3
LIMIT = 120  # seconds for the whole script
HERE = Path(__file__).resolve().parent


def workers(home):
    """This home's LayerFS processes; never another home's."""
    mine = f"LAYERFS_ROOT={home}/home".encode()
    for path in Path("/proc").glob("[0-9]*"):
        with contextlib.suppress(OSError):
            if b"\0worker\0" in (path / "cmdline").read_bytes():
                if mine in (path / "environ").read_bytes().split(b"\0"):
                    yield int(path.name)


def usage(home):
    """CPU ms so far of the worker that runs the Store calls, and its highest
    memory in MB."""
    cpu = peak = 0
    for pid in workers(home):  # Init runs in its own process, before there is one
        fields = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
        status = dict(line.split(":", 1) for line in Path(f"/proc/{pid}/status").read_text().splitlines())
        cpu += (int(fields[11]) + int(fields[12])) * 1000 / os.sysconf("SC_CLK_TCK")
        peak += int(status["VmHWM"].split()[0]) / 1e3
    return cpu, peak


def exported(folder):
    """Every file: its name, mode and content."""
    tree = hashlib.sha256()
    for path in sorted(folder.rglob("*")):
        content = path.read_bytes() if path.is_file() else b""
        tree.update(repr((str(path.relative_to(folder)), path.lstat().st_mode, content)).encode())
    return tree.hexdigest()


def stored(store):
    """The logical sizes and every name hint, block by block, and the size of
    the database in KB."""
    with contextlib.closing(sqlite3.connect(store)) as sql:
        sizes = sql.execute('SELECT group_concat(logical) FROM (SELECT logical FROM "commit" ORDER BY logical)')
        sizes = sizes.fetchone()[0]
        hints = hashlib.sha256()
        for row in sql.execute("SELECT grp, seq, body FROM binding_hint_block ORDER BY grp, seq"):
            hints.update(repr(row).encode())
        pages = sql.execute("PRAGMA page_count").fetchone()[0] * sql.execute("PRAGMA page_size").fetchone()[0]
    return (sizes, hints.hexdigest()), pages / 1e3


def measure(build, size):
    root = Path(tempfile.mkdtemp(prefix="lfs-bench-")).resolve()
    home, data = root / "home", root / "data"
    environment = {**os.environ, "LAYERFS_ROOT": str(home), "LAYERFS_CALLER": "user_bench"}
    environment.pop("LAYERFS_LOGS_TAG", None)
    result = {}

    def layerfs(*words):
        """Runs one command: its CPU ms and its highest memory in MB."""
        command = subprocess.Popen([str(build), *words], stdout=subprocess.DEVNULL, env=environment)
        _, status, used = os.wait4(command.pid, 0)
        command.returncode = os.waitstatus_to_exitcode(status)
        if command.returncode:
            sys.exit(f"stopped: {' '.join(words)} ended with {command.returncode}")
        return (used.ru_utime + used.ru_stime) * 1000, used.ru_maxrss / 1e3

    def timed(case, *calls):
        cpu, _ = usage(home)
        started = time.perf_counter()
        used = [layerfs(*call) for call in calls]
        took = (time.perf_counter() - started) * 1000
        after, peak = usage(home)
        cpu = after - cpu + sum(cpu for cpu, _ in used)
        peak = max(peak, *(peak for _, peak in used))
        result[case] = {"time_ms": took, "cpu_ms": cpu, "peak_memory_mb": peak}

    try:
        for n in range(size):
            (data / f"d{n:04}").mkdir(parents=True)
            (data / f"d{n:04}" / "old").write_text(f"{n}\n")
        home.mkdir()
        layerfs("home", "init")
        layerfs("store", "create", "t")
        changes = [{"op": "write", "path": f"/d{n:04}/new", "content": f"new {n}\n"} for n in range(size)]
        (root / "right.json").write_text(json.dumps(changes))
        (root / "left").write_text("left\n")
        timed("init", ["project", "init", "t/p", str(data)])
        for branch in ("left", "right"):
            layerfs("branch", "fork", "t/p", branch, "main")
        layerfs("file", "write", "t/p", "left", "/left", "--create", "--from", str(root / "left"))
        timed("commit", ["file", "apply", "t/p", "right", "--from", str(root / "right.json")])
        timed("merge", *(["branch", "merge", "t/p", "left", "right", "--into", f"m{n}"] for n in range(MERGES)))
        layerfs("project", "export", "t/p", str(root / "saved"), "--branch", "m0")
        same, disk = stored(home / "home" / "store" / "t" / "store.sqlite")
        result["merge"]["store_kb"] = disk
        return (exported(root / "saved"), same), result
    finally:
        for pid in workers(home):
            with contextlib.suppress(ProcessLookupError):
                os.kill(pid, signal.SIGTERM)
        for _ in range(100):
            if not list(workers(home)):
                break
            time.sleep(0.02)
        shutil.rmtree(root)


def cell(main, change):
    percent = f" ({(change - main) / main * 100:+.0f}%)" if main else ""
    return f"{main:,} → {change:,}{percent}"


def main(words):
    if len(words) not in (2, 4) or sys.platform != "linux":
        sys.exit(__doc__)
    builds = [Path(build).resolve() for build in words[:2]]
    busy = os.getloadavg()[0] > os.cpu_count() / 4
    cases, began = {case: {} for case in CASES}, time.monotonic()
    for name, size in SIZES.items():
        runs = [[], []]
        for pair in range(PAIRS):
            for arm in (0, 1) if pair % 2 == 0 else (1, 0):  # take turns going first
                if time.monotonic() - began > LIMIT:
                    sys.exit(f"stopped: over {LIMIT} seconds; make SIZES smaller")
                runs[arm].append(measure(builds[arm], size))
                if runs[arm][-1][0] != runs[0][0][0]:
                    sys.exit(f"stopped: {name} gives different results")
        for case in CASES:
            pairs = {
                key: [[round(a[case][key], 1), round(b[case][key], 1)] for (_, a), (_, b) in zip(*runs)]
                for key in runs[0][0][1][case]
            }
            medians = {key: [median(pair[arm] for pair in rows) for arm in (0, 1)] for key, rows in pairs.items()}
            cases[case][name] = {"folders": size, **medians, "pairs": pairs}

    print("| Case, changed folders | Time, ms | CPU, ms | Peak memory, MB | Store at the end, KB |")
    print("| --- | ---: | ---: | ---: | ---: |")
    for case, sizes in cases.items():
        for row in sizes.values():
            keys = ("time_ms", "cpu_ms", "peak_memory_mb", "store_kb")
            numbers = [cell(*row[key]) if key in row else "" for key in keys]
            print(f"| {case}, {row['folders']:,} | " + " | ".join(numbers) + " |")
    print(f"\nSame files, sizes and name hints on both builds. Took {time.monotonic() - began:.0f} s.")
    if busy:
        print("The machine was busy: say so in the pull request.")
    if builds[0] == builds[1]:
        print("The same build twice: these differences are noise. result.json is not written.")
        return
    version = [
        json.loads(subprocess.check_output([str(build), "--version", "--json"], text=True))["commit"] for build in builds
    ]
    before, after = words[2:] or version
    env = {
        "os": platform.platform(terse=True),
        "cpu": f"{platform.machine()}, {os.cpu_count()} cores",
        "store": "sqlite",
        "warnings": ["the machine was busy"] if busy else [],
    }
    result = {
        "main": before,
        "change": after,
        "cases": {case: {"no_mount": {"goal": "time_ms", "env": env, **sizes}} for case, sizes in cases.items()},
    }
    (HERE / "result.json").write_text(json.dumps(result, indent=2) + "\n")


if __name__ == "__main__":
    main(sys.argv[1:])
