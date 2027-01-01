#!/usr/bin/env python3
"""Force-remove 200 MB of uncommitted data and remount after a daemon kill.

    python3 remove_full.py <main layerfs> <change layerfs> [<main Commit> <change Commit>]

Linux only. Each arm uses a new home and the default namespaces Sandbox runtime.
Store bytes are checked before and after both operations. Three pairs alternate
build order; main-vs-main prints noise and writes nothing.
"""
import contextlib, json, os, platform, shutil, signal, sqlite3, subprocess, sys, tempfile, time
from pathlib import Path
from statistics import median

CASE = "remove_full"
GOAL = "time_ms"
PAIRS = 3
LIMIT = 120
MEGABYTES = 200
HERE = Path(__file__).resolve().parent


def output(*command, **options):
    return subprocess.run(command, check=True, text=True, stdout=subprocess.PIPE,
                          timeout=LIMIT, **options).stdout


def processes(home):
    found = []
    for path in Path("/proc").glob("[0-9]*/cmdline"):
        try:
            command = path.read_text().replace("\0", " ")
            environment = path.with_name("environ").read_bytes().replace(b"\0", b"\n")
            names = (str(home), str(home.parent)) if home.name == "home" else (str(home),)
            own = any(name.encode() in environment or name in command for name in names)
            if own and ("layerfs-daemon" in command or "layerfs worker --host" in command):
                found.append(int(path.parent.name))
        except (OSError, ValueError):
            pass
    return found


def stop_processes(home):
    for sent in (signal.SIGTERM, signal.SIGKILL):
        for pid in processes(home):
            with contextlib.suppress(ProcessLookupError):
                os.kill(pid, sent)
        for _ in range(100):
            if not processes(home):
                return
            time.sleep(0.05)


def disk_kb(home):
    store = home / "store/t/store.sqlite"
    side = store.with_name("store.sqlite-wal")
    for _ in range(60):
        if not side.exists() or side.stat().st_size == 0:
            return store.stat().st_size / 1000
        time.sleep(0.05)
    # A force-killed daemon cannot checkpoint its own WAL. With no Sandbox
    # left, do what its clean close would have done before reading disk_kb.
    with sqlite3.connect(store) as database:
        database.execute("PRAGMA wal_checkpoint(TRUNCATE)")
    return store.stat().st_size / 1000


def overlay_bytes(home):
    run = home / "machine/linux-host/run"
    return sum(path.stat().st_size for path in run.glob("*/daemon/t/overlay/*.sqlite"))


def file_stats(folder):
    files = [p for p in folder.rglob("*") if p.is_file()] if folder.exists() else []
    return len(files), sum(p.stat().st_size for p in files)


def machine_file_stats(home):
    """Run folders for Sandbox s, excluding the pre-populated image cache."""
    stats = [file_stats(folder) for folder in (home / "machine/linux-host/run").glob("layerfs-*-s")]
    return sum(row[0] for row in stats), sum(row[1] for row in stats)


def daemon_pid(home):
    record = json.loads((home / "sandbox/s/daemon/t/record.json").read_text())
    return record["pid"]


def measure(build):
    root = Path(tempfile.mkdtemp(prefix="lfs-bench-472-", dir=os.environ.get("LAYERFS_BENCH_TMP", "/tmp"))).resolve()
    root.chmod(0o711)  # namespaces commands enter the run folder as another identity
    layerfs_root, data = root / "root", root / "data"
    home = layerfs_root / "home"
    environment = {**os.environ, "LAYERFS_ROOT": str(layerfs_root), "LAYERFS_CALLER": "user_bench"}
    sandbox = False

    def layerfs(*words):
        return output(str(build), *words, env=environment)

    def timed(*words):
        started = time.perf_counter()
        answer = layerfs(*words)
        return (time.perf_counter() - started) * 1000, answer

    try:
        layerfs_root.mkdir()
        data.mkdir()
        (data / "seed.txt").write_text("committed\n")
        layerfs("home", "init")
        layerfs("store", "create", "t")
        layerfs("project", "init", "t/p", str(data))
        for branch in ("w0", "w1"):
            layerfs("branch", "fork", "t/p", branch, "main")
        store_before = disk_kb(home)
        layerfs("sandbox", "create", "s")
        sandbox = True
        layerfs("workspace", "mount", "t/p", "w0", "--sandbox", "s", "--name", "w0")
        layerfs("workspace", "exec", "s:w0",
                f"dd if=/dev/zero of=big.bin bs=1048576 count={MEGABYTES} 2>/dev/null")
        overlay_before = overlay_bytes(home)
        if overlay_before < MEGABYTES * 1_000_000:
            raise RuntimeError(f"overlay holds only {overlay_before} bytes before removal")
        remove_ms, _ = timed("sandbox", "remove", "s", "--force")
        sandbox = False
        overlay_after = overlay_bytes(home)
        home_files, home_bytes = file_stats(home / "sandbox")
        retired_files, retired_bytes = file_stats(home / "machine/linux-host/sandbox-retired")
        machine_files, machine_bytes = machine_file_stats(home)
        store_after_remove = disk_kb(home)
        if store_after_remove != store_before:
            raise RuntimeError(f"Store changed on removal: {store_before} -> {store_after_remove} KB")

        # Start another daemon, kill that exact recorded process, then time the
        # mount which must replace it. The uncommitted big.bin must not reappear.
        layerfs("sandbox", "create", "s")
        sandbox = True
        layerfs("workspace", "mount", "t/p", "w0", "--sandbox", "s", "--name", "w0")
        pid = daemon_pid(home)
        command = Path(f"/proc/{pid}/cmdline").read_text().replace("\0", " ")
        if "layerfs-daemon" not in command:
            raise RuntimeError(f"recorded pid {pid} is not a LayerFS daemon")
        os.kill(pid, signal.SIGKILL)
        mount_ms, _ = timed("workspace", "mount", "t/p", "w1", "--sandbox", "s", "--name", "w1")
        answer = layerfs("workspace", "exec", "s:w1", "test ! -e big.bin && cat seed.txt")
        layerfs("sandbox", "remove", "s", "--force")
        sandbox = False
        store_after_mount = disk_kb(home)
        if store_after_mount != store_before:
            raise RuntimeError(f"Store changed on remount: {store_before} -> {store_after_mount} KB")
        return {
            "same": answer,
            "time_ms": remove_ms + mount_ms,
            "remove_force_ms": remove_ms,
            "mount_after_kill_ms": mount_ms,
            "overlay_bytes_before": overlay_before,
            "overlay_bytes_after": overlay_after,
            "home_leftover_files": home_files + retired_files,
            "home_leftover_bytes": home_bytes + retired_bytes,
            "machine_leftover_files": machine_files,
            "machine_leftover_bytes": machine_bytes,
            "store_bytes_before": store_before * 1000,
            "store_bytes_after": store_after_mount * 1000,
            "disk_kb": store_after_mount - store_before,
        }
    finally:
        if sandbox:
            try:
                layerfs("sandbox", "remove", "s", "--force")
            except Exception:
                pass
        stop_processes(home)
        shutil.rmtree(root, ignore_errors=True)


def cell(key, main, change):
    percent = f" ({(change - main) / main * 100:+.0f}%)" if main and key.endswith("_ms") else ""
    return f"{main:,.1f} → {change:,.1f}{percent}"


def main(words):
    if len(words) not in (2, 4):
        sys.exit(__doc__)
    if not sys.platform.startswith("linux"):
        sys.exit("this draft measures the default namespaces runtime on Linux")
    builds = [Path(word).resolve() for word in words[:2]]
    busy = os.getloadavg()[0] > os.cpu_count() / 2
    runs = [[], []]
    began = time.monotonic()
    for pair in range(PAIRS):
        for arm in ((0, 1) if pair % 2 == 0 else (1, 0)):
            if time.monotonic() - began > LIMIT:
                sys.exit(f"stopped: over {LIMIT} seconds")
            runs[arm].append(measure(builds[arm]))
            if runs[arm][-1]["same"] != runs[0][0]["same"]:
                sys.exit("stopped: the two builds give different remount results")
    numbers = [key for key in runs[0][0] if key != "same"]
    pairs = {key: [[round(a[key], 1) + 0.0, round(b[key], 1) + 0.0]
                   for a, b in zip(*runs)] for key in numbers}
    result = {key: [median(pair[arm] for pair in pairs[key]) for arm in (0, 1)] for key in numbers}
    result["pairs"] = pairs

    print("| Uncommitted MB | Force remove, ms | Mount after kill, ms | Overlay before, bytes | Overlay left, bytes | Store before/after, bytes |")
    print("| ---: | ---: | ---: | ---: | ---: | ---: |")
    stores = " → ".join(f"{result['store_bytes_before'][a]:.0f}/{result['store_bytes_after'][a]:.0f}" for a in (0, 1))
    print(f"| {MEGABYTES} | {cell('remove_force_ms', *result['remove_force_ms'])} | "
          f"{cell('mount_after_kill_ms', *result['mount_after_kill_ms'])} | "
          f"{cell('overlay_bytes_before', *result['overlay_bytes_before'])} | "
          f"{cell('overlay_bytes_after', *result['overlay_bytes_after'])} | {stores} |")
    print("\n| Leftovers | Home files | Home bytes | Machine files | Machine bytes |")
    print("| --- | ---: | ---: | ---: | ---: |")
    print("| After forced removal | " + " | ".join(cell(key, *result[key]) for key in
          ("home_leftover_files", "home_leftover_bytes", "machine_leftover_files", "machine_leftover_bytes")) + " |")
    print(f"\nSame remount result and unchanged Store on both builds. Took {time.monotonic() - began:.0f} s.")
    if busy:
        print("The machine was busy: say so in the pull request.")
    if builds[0] == builds[1]:
        print("The same build twice: these differences are noise. result.json is not written.")
        return

    path = HERE / "result.json"
    whole = json.loads(path.read_text()) if path.exists() else {"cases": {}}
    version = [json.loads(output(str(build), "--version", "--json"))["commit"] for build in builds]
    whole["main"], whole["change"] = words[2:] or version
    whole["cases"].setdefault(CASE, {})["fuse"] = {
        "goal": GOAL,
        "env": {"os": platform.platform(terse=True),
                "cpu": f"{platform.machine()}, {os.cpu_count()} cores",
                "store": "sqlite", "machine": "linux-host", "runtime": "namespaces",
                "uncommitted_mb": MEGABYTES,
                "warnings": ["the machine was busy"] if busy else []},
        **result,
    }
    path.write_text(json.dumps(whole, indent=2) + "\n")


if __name__ == "__main__":
    main(sys.argv[1:])
