#!/usr/bin/env python3
"""Case for layerfs#1568: cold canonical payload read through `project export` (no mount).

    python3 perf/layerfs-1568/export.py <main's layerfs> <the change's layerfs> [<main's Commit> <the change's Commit>]

Copy of perf/example/read_small_files.py structure. Measuring-part changes (declared in PR):
- step is `project export --branch main` (a Store call with no mount, so no daemon exists);
- before each timed step the Store's .sqlite and -wal files are synced, evicted with
  POSIX_FADV_DONTNEED and checked with mincore to have 0 resident pages;
- CPU and peak RSS come from os.wait4 of the one measured CLI process (idle_memory_mb is 0);
- mountless calls log no kernel/PG counts (mini-bench.md Counts); pack/SHA-256 counts are
  reported from the one-sample storage harness in the PR body.
"""
import ctypes, hashlib, json, os, platform, random, shutil, signal, subprocess, sys, tempfile, time
from pathlib import Path
from statistics import median

# ---- THE CASE -------------------------------------------------------------
CASE = "cold_project_export"
GOAL = "time_ms"  # time_ms, cpu_ms, peak_memory_mb, idle_memory_mb or disk_kb
# small: 2 x 8 MiB = 16 MiB; large: 24 x 8 MiB = 192 MiB (12x apart);
# opposite: 96 x 256 KiB = 24 MiB (256 KiB files whose packs straddle files: partial-dense)
SIZES = {"small": 2, "large": 24, "opposite": 96}
ITEM = "unit"  # small/large: 8 MiB files; opposite: 256 KiB files


def noise(length, salt):
    return random.Random(salt).randbytes(length)


def setup(data, size):
    """Not measured: the files the project starts with."""
    if size == SIZES["opposite"]:
        for i in range(size):
            (data / f"s{i:04}.bin").write_bytes(noise(256 * 1024, 9000 + i))
    else:
        for i in range(size):
            (data / f"f{i:04}.bin").write_bytes(noise(8 * 1024 * 1024, 100 + i))


def step(layerfs, mount, size):
    """Measured. layerfs("project", "export", ...) runs the build being measured.
    Return what it wrote (relative paths, sizes, sha256) so both builds must match."""
    layerfs("project", "export", "t/p", str(mount), "--branch", "main")
    entries = []
    total = 0
    for path in sorted(mount.rglob("*")):
        if path.is_file():
            digest = hashlib.sha256(path.read_bytes()).hexdigest()
            entries.append((str(path.relative_to(mount)), path.stat().st_size, digest))
            total += path.stat().st_size
    return (len(entries), total, entries)


# ---- Measuring ------------------------------------------------------------
PAIRS = 3
LIMIT = 120  # seconds for the whole script; over it, make SIZES smaller
HERE = Path(__file__).resolve().parent
LIBC = ctypes.CDLL(None, use_errno=True)


LIBC.mmap.restype = ctypes.c_void_p
LIBC.mmap.argtypes = [ctypes.c_void_p, ctypes.c_size_t, ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_long]
LIBC.munmap.argtypes = [ctypes.c_void_p, ctypes.c_size_t]
LIBC.mincore.argtypes = [ctypes.c_void_p, ctypes.c_size_t, ctypes.c_void_p]


def mincore_resident(path, size):
    fd = os.open(path, os.O_RDONLY)
    try:
        addr = LIBC.mmap(None, ctypes.c_size_t(size), 1, 2, fd, 0)
        MAP_FAILED = ctypes.c_void_p(-1).value
        if addr == MAP_FAILED:
            raise OSError(ctypes.get_errno(), "mmap failed")
        try:
            vec = (ctypes.c_ubyte * ((size + 4095) // 4096))()
            if LIBC.mincore(ctypes.c_void_p(addr), ctypes.c_size_t(size), vec) != 0:
                raise OSError(ctypes.get_errno(), "mincore failed")
            return sum(1 for b in vec if b & 1) * 4096
        finally:
            LIBC.munmap(ctypes.c_void_p(addr), ctypes.c_size_t(size))
    finally:
        os.close(fd)


def store_files(home):
    return sorted(p for p in home.rglob("store.sqlite*") if p.is_file())


def daemons(home):
    found = []
    for path in Path("/proc").glob("[0-9]*/cmdline"):
        try:
            text = path.read_text().replace("\0", " ")
        except OSError:
            continue
        if ("layerfs-daemon" in text or "/proc/self/exe worker" in text or " worker --host" in text) and str(home) in text:
            found.append(int(path.parent.name))
    return found


def stop_daemons(home):
    for sig in (signal.SIGTERM, signal.SIGKILL):
        for pid in daemons(home):
            try:
                os.kill(pid, sig)
            except ProcessLookupError:
                pass
        for _ in range(100):
            if not daemons(home):
                return
            time.sleep(0.05)


def measure(build, size):
    root = Path(tempfile.mkdtemp(prefix="lfs-1568-bench-", dir="/tmp")).resolve()
    home, data, dest = root / "home", root / "data", root / "dest"
    environment = {
        **os.environ,
        "LAYERFS_ROOT": str(home),
        "LAYERFS_CALLER": "user_bench",
        "HOME": str(home),
        "TMPDIR": str(root),
    }

    def layerfs(*words):
        p = subprocess.run([str(build), *words], env=environment, stdout=subprocess.PIPE,
                           stderr=subprocess.PIPE, text=True, timeout=30)
        if p.returncode != 0:
            raise RuntimeError(f"layerfs {' '.join(words)} exited {p.returncode}: {p.stderr[-500:]}")
        return p.stdout

    try:
        for folder in (home, data):
            folder.mkdir()
        setup(data, size)
        layerfs("home", "init")
        layerfs("store", "create", "t")
        layerfs("project", "init", "t/p", str(data))

        # untimed preconditioning: sync Store files, evict, verify zero resident pages
        sfiles = store_files(home)
        for p in sfiles:
            fd = os.open(p, os.O_RDONLY)
            try:
                os.fsync(fd)
            finally:
                os.close(fd)
        for p in sfiles:
            if p.stat().st_size:
                fd = os.open(p, os.O_RDONLY)
                try:
                    os.posix_fadvise(fd, 0, 0, os.POSIX_FADV_DONTNEED)
                finally:
                    os.close(fd)
        cold_resident = sum(mincore_resident(p, p.stat().st_size) for p in sfiles if p.stat().st_size)

        disk_before = sum(p.stat().st_size for p in sfiles)
        started = time.perf_counter()
        proc = subprocess.Popen(
            [str(build), "project", "export", "t/p", str(dest), "--branch", "main"],
            env=environment, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        )
        _, status, rusage = os.wait4(proc.pid, 0)
        proc.returncode = os.waitstatus_to_exitcode(status)
        proc.stdout.close()
        proc.stderr.close()
        took_ms = (time.perf_counter() - started) * 1000
        if proc.returncode != 0:
            raise RuntimeError(f"measured export exited {proc.returncode}")
        cpu_ms = (rusage.ru_utime + rusage.ru_stime) * 1000
        peak_mb = rusage.ru_maxrss / 1024.0
        disk_after = sum(p.stat().st_size for p in store_files(home))

        entries = []
        total = 0
        for path in sorted(dest.rglob("*")):
            if path.is_file():
                digest = hashlib.sha256(path.read_bytes()).hexdigest()
                entries.append((str(path.relative_to(dest)), path.stat().st_size, digest))
                total += path.stat().st_size
        answer = (len(entries), total, hashlib.sha256(repr(entries).encode()).hexdigest())
        return {
            "same": answer,
            "time_ms": took_ms,
            "cpu_ms": cpu_ms,
            "peak_memory_mb": peak_mb,
            "idle_memory_mb": 0.0,
            "disk_kb": (disk_after - disk_before) / 1000,
            "cold_resident_bytes": cold_resident,
            "counts": {},
        }
    finally:
        stop_daemons(home)
        if not daemons(home):
            shutil.rmtree(root, ignore_errors=True)


def cell(key, main, change):
    percent = f" ({(change - main) / main * 100:+.1f}%)" if main else ""
    text = f"{main:,.1f} -> {change:,.1f}{percent}"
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

    names = {"time_ms": "Time, ms", "cpu_ms": "CPU, ms", "peak_memory_mb": "Peak RSS, MB",
             "idle_memory_mb": "Idle memory, MB", "disk_kb": "Store delta, KB",
             "cold_resident_bytes": "Cold resident B"}
    order = ["large", "small", "opposite"]
    table([CASE] + [names[key] for key in numbers],
          [[f"{name}: {SIZES[name]:,}" + (" (256 KiB files)" if name == "opposite" else " (8 MiB files)")] +
           [cell(key, *result[name][key]) for key in numbers] for name in order])
    print(f"Same results on both builds. Took {time.monotonic() - began:.0f} s.")
    if busy:
        print("The machine was busy: say so in the pull request.")
    if builds[0] == builds[1]:
        print("The same build twice: these differences are noise. result.json is not written.")
        return

    path = HERE / "result.json"
    whole = json.loads(path.read_text()) if path.exists() else {"cases": {}}
    version = [json.loads(output_version(build))["commit"] for build in builds]
    whole["main"], whole["change"] = words[2:] or version
    whole["cases"].setdefault(CASE, {})["none"] = {
        "goal": GOAL,
        "env": {
            "os": platform.platform(terse=True), "cpu": f"{platform.machine()}, {os.cpu_count()} cores",
            "store": "sqlite (Normal/WAL/NORMAL), mountless project export",
            "cache": "cold: sync + POSIX_FADV_DONTNEED + mincore==0 on store.sqlite and -wal before each step; fresh CLI process per step",
            "warnings": ["the machine was busy"] if busy else [],
        },
        **result,
    }
    path.write_text(json.dumps(whole, indent=2) + "\n")


def output_version(build):
    p = subprocess.run([str(build), "--version", "--json"], check=True, text=True, stdout=subprocess.PIPE, timeout=15)
    return p.stdout


if __name__ == "__main__":
    main(sys.argv[1:])
