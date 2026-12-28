#!/usr/bin/env python3
"""Overwrite committed chunked files in 64 KiB writes and save the result.

    python3 perf/layerfs-1727/recognize_writes.py <main's layerfs> <change's layerfs> <main Commit> <change Commit>

Use the same build twice to measure noise without writing result.json.
"""
import contextlib, hashlib, json, os, platform, re, resource, shutil, signal, subprocess, sys, tempfile, time
from pathlib import Path
from random import Random
from statistics import median

# ---- THE CASE -------------------------------------------------------------
CASE = "recognize_writes"
GOAL = "time_ms"
SIZES = {"small": 16, "large": 128, "opposite": 20}
ITEM = "write"
BLOCK = 64 * 1024
# Prepare both streams outside timing. A 4 KiB shift leaves chunks crossing
# writes. The unrelated stream has no matches and stays within the 1 MiB
# unmatched budget, even when it dominates the opposite case.
BASE = Random(1727).randbytes(max(SIZES.values()) * BLOCK)
SHIFTED = bytes(4096) + BASE[:-4096]
MODIFIED = Random(1728).randbytes(16 * BLOCK)


def streams(size):
    changed = 4 if size == SIZES["small"] else 16
    yield "shifted", BASE, SHIFTED, size - changed
    yield "modified", BASE[-len(MODIFIED):], MODIFIED, changed


def setup(data, size):
    for name, original, _, blocks in streams(size):
        (data / name).write_bytes(original[:blocks * BLOCK])


def step(layerfs, mount, size, work_until):
    written = 0
    for name, _, payload, blocks in streams(size):
        remaining(work_until)
        with (mount / name).open("r+b", buffering=0) as file:
            for offset in range(0, blocks * BLOCK, BLOCK):
                remaining(work_until)
                if file.write(payload[offset:offset + BLOCK]) != BLOCK:
                    raise OSError("short write")
                written += BLOCK
    remaining(work_until)
    layerfs("workspace", "commit", "host:w", "-m", "save")
    return written


# ---- Measuring: usually left as it is ---------------------------------------
PAIRS = 3
LIMIT = 120  # seconds for the whole script; over it, make SIZES smaller
CLEANUP_RESERVE = 2.0  # seconds reserved for unmount and daemon shutdown
SHUTDOWN_RESERVE = 1.0  # leave this much of the shared deadline after unmount
DEADLINE_ERROR = f"stopped: {LIMIT} s benchmark deadline reached"
HERE = Path(__file__).resolve().parent
MAC = sys.platform == "darwin"


class _DeadlineExceeded(Exception):
    """Interrupt a blocked open or write while there is still time to unmount."""


def _interrupt_step(signum, frame):
    raise _DeadlineExceeded


def remaining(deadline):
    left = deadline - time.monotonic()
    if left <= 0:
        raise SystemExit(DEADLINE_ERROR)
    return left


def output(deadline, *command, **options):
    try:
        return subprocess.run(
            command, check=True, text=True, stdout=subprocess.PIPE, timeout=remaining(deadline), **options
        ).stdout
    except subprocess.TimeoutExpired as error:
        raise SystemExit(f"stopped: no time left for {command[0]}") from error


def daemons(home, deadline):
    """This home's LayerFS processes; never another home's."""
    if MAC:
        lines = output(deadline, "ps", "-axo", "pid=,command=").splitlines()
        found = [line.split(None, 1) for line in lines]
    else:
        found = []
        for path in Path("/proc").glob("[0-9]*/cmdline"):
            try:
                found.append((path.parent.name, path.read_text().replace("\0", " ")))
            except OSError:
                pass  # it ended meanwhile
    return [int(pid) for pid, command in found if "layerfs-daemon" in command and str(home) in command]


def stop_daemons(home, deadline, pids):
    # Keep the mount's known PIDs for emergency cleanup if even ps times out.
    try:
        pids = daemons(home, deadline)
        for pid in pids:
            with contextlib.suppress(ProcessLookupError):
                os.kill(pid, signal.SIGTERM)
        for _ in range(100):
            if not pids:
                return
            if remaining(deadline) <= 0.25:
                break
            time.sleep(min(0.05, remaining(deadline)))
            pids = daemons(home, deadline)
    finally:
        for pid in pids:
            with contextlib.suppress(ProcessLookupError):
                os.kill(pid, signal.SIGKILL)
    for _ in range(100):
        if not daemons(home, deadline):
            return
        time.sleep(min(0.05, remaining(deadline)))
    raise SystemExit(f"stopped: daemon still running for {home}")


def usage(home, deadline):
    """CPU ms so far, and memory now and at its highest in MB."""
    cpu = now = peak = 0
    for pid in daemons(home, deadline):
        if MAC:
            minutes, seconds = output(deadline, "ps", "-o", "time=", "-p", str(pid)).strip().rsplit(":", 1)
            cpu += (int(minutes) * 60 + float(seconds)) * 1000
            text = output(deadline, "footprint", "-f", "bytes", "-p", str(pid))
            now += int(re.search(r"phys_footprint: (\d+)", text)[1]) / 1e6
            peak += int(re.search(r"phys_footprint_peak: (\d+)", text)[1]) / 1e6
        else:
            fields = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
            cpu += (int(fields[11]) + int(fields[12])) * 1000 / os.sysconf("SC_CLK_TCK")
            text = Path(f"/proc/{pid}/status").read_text()
            now += int(re.search(r"VmRSS:\s+(\d+)", text)[1]) / 1e3
            peak += int(re.search(r"VmHWM:\s+(\d+)", text)[1]) / 1e3
    return cpu, now, peak


def disk_kb(home, deadline):
    """The Store file, once SQLite has moved its side file (-wal) into it."""
    store = home / "home" / "store" / "t" / "store.sqlite"
    side = store.with_name("store.sqlite-wal")
    for _ in range(60):
        remaining(deadline)
        if not side.exists() or side.stat().st_size == 0:
            break
        time.sleep(min(0.05, remaining(deadline)))
    return store.stat().st_size / 1000


def saved(folder):
    """Every saved file: its name, mode and content."""
    tree = hashlib.sha256()
    for path in sorted(folder.rglob("*")):
        content = os.readlink(path).encode() if path.is_symlink() else path.read_bytes() if path.is_file() else b""
        tree.update(repr((str(path.relative_to(folder)), path.lstat().st_mode, len(content))).encode() + content)
    return tree.hexdigest()


def measure(build, size, deadline):
    work_until = deadline - CLEANUP_RESERVE
    remaining(work_until)
    root = Path(tempfile.mkdtemp(prefix="lfs-bench-", dir="/tmp")).resolve()
    home, data, mount = root / "home", root / "data", root / "mount"
    environment = {**os.environ, "LAYERFS_ROOT": str(home)}

    def layerfs(*words, until=work_until):
        caller = environment.get("LAYERFS_CALLER", "user_bench")
        return output(until, str(build), *words[:2], "--caller", caller, *words[2:], env=environment)

    def snapshot(name):
        layerfs("workspace", "commit", "host:w", "-m", "counts", "--detail")
        (root / f"{name}.log").write_text(layerfs("sandbox", "log", "host", "--store", "t"))
        if MAC:
            (root / f"{name}.json").write_text(output(work_until, "nfsstat", "-c", "-f", "JSON"))

    mounted = False
    pids = []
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
        pids = daemons(home, work_until)
        snapshot("before")
        disk, (cpu, _, _) = disk_kb(home, work_until), usage(home, work_until)
        children = resource.getrusage(resource.RUSAGE_CHILDREN)
        previous = signal.signal(signal.SIGALRM, _interrupt_step)
        try:
            signal.setitimer(signal.ITIMER_REAL, max(0.001, work_until - time.monotonic()))
            started = time.perf_counter()
            answer = step(layerfs, mount, size, work_until)
            took = (time.perf_counter() - started) * 1000
        except _DeadlineExceeded:
            raise SystemExit(DEADLINE_ERROR) from None
        finally:
            signal.setitimer(signal.ITIMER_REAL, 0)
            signal.signal(signal.SIGALRM, previous)
        ended = resource.getrusage(resource.RUSAGE_CHILDREN)
        cpu_after, _, peak = usage(home, work_until)
        snapshot("after")
        disk_after = disk_kb(home, work_until)  # also gives the daemon a moment to go idle
        cpu_calls = (ended.ru_utime + ended.ru_stime - children.ru_utime - children.ru_stime) * 1000
        files = [str(root / f"{name}.log") for name in ("before", "after")]
        files += [str(root / f"{name}.json") for name in ("before", "after")] if MAC else []
        layerfs("project", "export", "t/p", str(root / "saved"), "--branch", "w")
        for name, _, payload, blocks in streams(size):
            if (root / "saved" / name).read_bytes() != payload[:blocks * BLOCK]:
                sys.exit(f"stopped: wrong saved bytes for {name}")
        return {
            "same": (answer, saved(root / "saved")),
            "time_ms": took,
            "cpu_ms": cpu_after - cpu + cpu_calls,
            "peak_memory_mb": peak,
            "idle_memory_mb": usage(home, work_until)[1],
            "disk_kb": disk_after - disk,
            "counts": json.loads(output(work_until, sys.executable, str(HERE.parent / "counts.py"), *files)),
        }
    finally:
        try:
            if mounted:
                layerfs("workspace", "unmount", "host:w", "--discard", until=deadline - SHUTDOWN_RESERVE)
                mounted = False
        finally:
            try:
                stop_daemons(home, deadline, pids)  # the daemon outlives its last mount
            finally:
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
    began = time.monotonic()
    deadline = began + LIMIT
    if len(words) != 4 and not (len(words) == 2 and words[0] == words[1]):
        sys.exit(__doc__)
    builds = [Path(build).resolve() for build in words[:2]]
    busy = os.getloadavg()[0] > os.cpu_count() / 2
    result = {}
    for name, size in SIZES.items():
        runs = [[], []]
        for pair in range(PAIRS):
            for arm in (0, 1) if pair % 2 == 0 else (1, 0):  # take turns going first
                remaining(deadline)
                runs[arm].append(measure(builds[arm], size, deadline))
                remaining(deadline)  # includes unmount and daemon shutdown, even on the final arm
                if runs[arm][-1]["same"] != runs[0][0]["same"]:
                    sys.exit(f"stopped: {name} gives different results; a speedup must not change them")
        print(f"{name} saved SHA256: {runs[0][0]['same'][1]}")
        numbers = [key for key in runs[0][0] if key not in ("counts", "same")]
        pairs = {key: [[round(a[key], 1) + 0.0, round(b[key], 1) + 0.0] for a, b in zip(*runs)] for key in numbers}
        first = [arm[0]["counts"] for arm in runs]
        result[name] = {
            f"{ITEM}s": size,
            **{key: [median(pair[arm] for pair in pairs[key]) for arm in (0, 1)] for key in numbers},
            "pairs": pairs,
            "counts": {key: [counts.get(key) for counts in first] for key in {**first[0], **first[1]}},
        }

    remaining(deadline)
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
    remaining(deadline)
    if builds[0] != builds[1]:
        write_result(words, result, busy, deadline)
    # A successful replace commits the result, even if the rename itself took time.
    elapsed = time.monotonic() - began
    print(f"Same results on both builds. Took {elapsed:.0f} s.")
    if busy:
        print("The machine was busy: say so in the pull request.")
    if builds[0] == builds[1]:
        print("The same build twice: these differences are noise. result.json is not written.")


def write_result(words, result, busy, deadline):
    path = HERE / "result.json"
    whole = json.loads(path.read_text()) if path.exists() else {"cases": {}}
    whole["main"], whole["change"] = words[2:]
    mount = "nfs" if MAC else "fuse"
    whole["cases"].setdefault(CASE, {})[mount] = {
        "goal": GOAL,
        "env": {
            "os": platform.platform(terse=True), "cpu": f"{platform.machine()}, {os.cpu_count()} cores",
            "store": "sqlite", "warnings": ["the machine was busy"] if busy else [],
        },
        **result,
    }
    content = json.dumps(whole, indent=2) + "\n"
    remaining(deadline)
    staged = tempfile.NamedTemporaryFile(mode="w", dir=path.parent, prefix=".result-", delete=False)
    try:
        with staged:
            staged.write(content)
        # Include the write and close in the budget before publishing the result.
        if time.monotonic() > deadline:
            raise SystemExit(DEADLINE_ERROR)
        os.replace(staged.name, path)
    except BaseException:
        Path(staged.name).unlink(missing_ok=True)
        raise


if __name__ == "__main__":
    main(sys.argv[1:])
