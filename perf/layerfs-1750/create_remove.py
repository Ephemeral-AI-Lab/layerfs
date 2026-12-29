#!/usr/bin/env python3
"""Create/mount/unmount/remove phases, lifecycle leftovers, and daemon/worker RSS.

    python3 create_remove.py <main layerfs> <change layerfs> [<main Commit> <change Commit>]

Linux only. Each arm uses a new home and the default namespaces Sandbox runtime.
Three alternating pairs are measured. main-vs-main prints noise and writes nothing.
"""
import contextlib, json, os, platform, re, resource, shutil, signal, subprocess, sys, tempfile, time
from pathlib import Path
from statistics import median

CASE = "create_remove"
GOAL = "time_ms"
SIZES = {"small": 1, "large": 10, "opposite": 1}
ITEM = "cycle"
PAIRS = 3
LIMIT = 120
HERE = Path(__file__).resolve().parent


def output(*command, **options):
    return subprocess.run(command, check=True, text=True, stdout=subprocess.PIPE,
                          timeout=LIMIT, **options).stdout


def processes(home):
    """Only this home's native worker and LayerFS daemon processes."""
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
    raise RuntimeError("Store WAL did not become empty")


def rss(pid):
    text = Path(f"/proc/{pid}/status").read_text()
    idle = int(re.search(r"VmRSS:\s+(\d+)", text)[1]) / 1000
    peak = int(re.search(r"VmHWM:\s+(\d+)", text)[1]) / 1000
    return idle, peak


def daemon_rss(home, sandbox="s"):
    record = json.loads((home / f"sandbox/{sandbox}/daemon/t/record.json").read_text())
    return rss(record["pid"])


def worker_rss(home):
    """The host worker runs in each CLI process, so it retains no idle RSS.

    ru_maxrss is the high-water mark of those direct CLI children. Daemon
    processes are detached and are measured separately above.
    """
    return 0.0, resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss / 1000


def file_stats(folder):
    files = [p for p in folder.rglob("*") if p.is_file()] if folder.exists() else []
    unexpected = [p for p in files if not p.name.endswith(".lock")]
    return len(files), sum(p.stat().st_size for p in files), len(unexpected)


def machine_file_stats(home):
    """Run folders for Sandbox s, excluding the pre-populated image cache."""
    folders = (home / "machine/linux-host/run").glob("layerfs-*-s")
    stats = [file_stats(folder) for folder in folders]
    return tuple(sum(row[column] for row in stats) for column in range(3))


def memory(home):
    daemon_idle, daemon_peak = daemon_rss(home)
    worker_idle, worker_peak = worker_rss(home)
    return daemon_idle, daemon_peak, worker_idle, worker_peak


def measure(build, size):
    root = Path(tempfile.mkdtemp(prefix="lfs-bench-472-", dir=os.environ.get("LAYERFS_BENCH_TMP", "/tmp"))).resolve()
    root.chmod(0o711)  # namespaces commands enter the run folder as another identity
    layerfs_root, data = root / "root", root / "data"
    home = layerfs_root / "home"
    environment = {**os.environ, "LAYERFS_ROOT": str(layerfs_root), "LAYERFS_CALLER": "user_bench"}
    mounted = set()
    sandbox = False

    def layerfs(*words):
        return output(str(build), *words, env=environment)

    def timed(*words):
        started = time.perf_counter()
        layerfs(*words)
        return (time.perf_counter() - started) * 1000

    def mount(name):
        layerfs("workspace", "mount", "t/p", name, "--sandbox", "s", "--name", name)
        mounted.add(name)

    def unmount(name):
        layerfs("workspace", "unmount", f"s:{name}", "--discard")
        mounted.remove(name)

    try:
        layerfs_root.mkdir()
        data.mkdir()
        (data / "seed.txt").write_text("layerfs-project 472\n")
        layerfs("home", "init")
        layerfs("store", "create", "t")
        layerfs("project", "init", "t/p", str(data))
        branches = ("w0", "w1", "w2", "w3") if size == SIZES["large"] else ("w0",)
        for name in branches:
            layerfs("branch", "fork", "t/p", name, "main")
        disk_before = disk_kb(home)
        phases = {name: [] for name in ("create", "mount", "unmount", "remove")}
        for _ in range(size):
            phases["create"].append(timed("sandbox", "create", "s"))
            sandbox = True
            phases["mount"].append(timed("workspace", "mount", "t/p", "w0", "--sandbox", "s", "--name", "w0"))
            mounted.add("w0")
            phases["unmount"].append(timed("workspace", "unmount", "s:w0", "--discard"))
            mounted.remove("w0")
            phases["remove"].append(timed("sandbox", "remove", "s"))
            sandbox = False

        # Memory is sampled only in the large runs; repeating it in all 18 arms
        # would push the frozen 1/10-cycle workload over the 120-second budget.
        one = four = None
        if size == SIZES["large"]:
            layerfs("sandbox", "create", "s")
            sandbox = True
            mount("w0")
            one = memory(home)
            for name in ("w1", "w2", "w3"):
                mount(name)
            four = memory(home)
            for name in tuple(mounted):
                unmount(name)
            layerfs("sandbox", "remove", "s")
            sandbox = False
        after_idle, after_peak = worker_rss(home)

        home_files, home_bytes, home_unexpected = file_stats(home / "sandbox")
        retired = home / "machine/linux-host/sandbox-retired"
        retired_files, retired_bytes, retired_unexpected = file_stats(retired)
        home_files += retired_files
        home_bytes += retired_bytes
        home_unexpected += retired_unexpected
        machine_files, machine_bytes, machine_unexpected = machine_file_stats(home)
        answer = layerfs("file", "read", "t/p", "main", "/seed.txt")
        values = {
            "same": answer,
            "time_ms": sum(sum(samples) for samples in phases.values()),
            "disk_kb": disk_kb(home) - disk_before,
            "worker_after_idle_memory_mb": after_idle, "worker_after_peak_memory_mb": after_peak,
            "home_leftover_files": home_files, "home_leftover_bytes": home_bytes,
            "home_unexpected_files": home_unexpected,
            "machine_leftover_files": machine_files, "machine_leftover_bytes": machine_bytes,
            "machine_unexpected_files": machine_unexpected,
        }
        if one is not None:
            values.update({
                "daemon_1_idle_memory_mb": one[0], "daemon_1_peak_memory_mb": one[1],
                "worker_1_idle_memory_mb": one[2], "worker_1_peak_memory_mb": one[3],
                "daemon_4_idle_memory_mb": four[0], "daemon_4_peak_memory_mb": four[1],
                "worker_4_idle_memory_mb": four[2], "worker_4_peak_memory_mb": four[3],
            })
        for phase, samples in phases.items():
            values[f"{phase}_ms"] = sum(samples)
            values[f"{phase}_per_cycle_ms"] = sum(samples) / size
        return values
    finally:
        for name in tuple(mounted):
            try:
                layerfs("workspace", "unmount", f"s:{name}", "--discard")
            except Exception:
                pass
        if sandbox:
            try:
                layerfs("sandbox", "remove", "s", "--force")
            except Exception:
                pass
        stop_processes(home)
        shutil.rmtree(root, ignore_errors=True)


def cell(key, main, change):
    percent = f" ({(change - main) / main * 100:+.0f}%)" if main else ""
    return f"{main:,.1f} → {change:,.1f}{percent}"


def main(words):
    if len(words) not in (2, 4):
        sys.exit(__doc__)
    if not sys.platform.startswith("linux"):
        sys.exit("this draft measures the default namespaces runtime on Linux")
    builds = [Path(word).resolve() for word in words[:2]]
    busy = os.getloadavg()[0] > os.cpu_count() / 2
    result, began = {}, time.monotonic()
    for name, size in SIZES.items():
        runs = [[], []]
        for pair in range(PAIRS):
            for arm in ((0, 1) if pair % 2 == 0 else (1, 0)):
                if time.monotonic() - began > LIMIT:
                    sys.exit(f"stopped: over {LIMIT} seconds; make SIZES smaller")
                runs[arm].append(measure(builds[arm], size))
                if runs[arm][-1]["same"] != runs[0][0]["same"]:
                    sys.exit(f"stopped: {name} gives different answers on the two builds")
        numbers = [key for key in runs[0][0] if key != "same"]
        pairs = {key: [[round(a[key], 1) + 0.0, round(b[key], 1) + 0.0]
                       for a, b in zip(*runs)] for key in numbers}
        result[name] = {
            f"{ITEM}s": size,
            **{key: [median(pair[arm] for pair in pairs[key]) for arm in (0, 1)] for key in numbers},
            "pairs": pairs,
        }

    order = ["large", "small", "opposite"]
    phase_keys = ["create_ms", "mount_ms", "unmount_ms", "remove_ms"]
    print("| Cycles | Create, ms | First mount, ms | Unmount, ms | Remove, ms |")
    print("| --- | ---: | ---: | ---: | ---: |")
    for name in order:
        print(f"| {name}: {SIZES[name]} | " + " | ".join(cell(key, *result[name][key]) for key in phase_keys) + " |")
    print("\n| Cycles | Home files/bytes | Home non-lock files | Machine files/bytes | Machine non-lock files |")
    print("| --- | ---: | ---: | ---: | ---: | ---: |")
    for name in order:
        row = result[name]
        hf = " → ".join(f"{row['home_leftover_files'][a]:.0f}/{row['home_leftover_bytes'][a]:.0f}" for a in (0, 1))
        mf = " → ".join(f"{row['machine_leftover_files'][a]:.0f}/{row['machine_leftover_bytes'][a]:.0f}" for a in (0, 1))
        print(f"| {name}: {SIZES[name]} | {hf} | {cell('home_unexpected_files', *row['home_unexpected_files'])} | {mf} | {cell('machine_unexpected_files', *row['machine_unexpected_files'])} |")
    print("\n| RSS, MB | Daemon idle | Daemon peak | Worker idle | Worker peak |")
    print("| --- | ---: | ---: | ---: | ---: |")
    large = result["large"]
    for label, prefix in (("1 Workspace", "1"), ("4 Workspaces", "4")):
        keys = [f"daemon_{prefix}_idle_memory_mb", f"daemon_{prefix}_peak_memory_mb",
                f"worker_{prefix}_idle_memory_mb", f"worker_{prefix}_peak_memory_mb"]
        print(f"| {label} | " + " | ".join(cell(key, *large[key]) for key in keys) + " |")
    print("| Worker after cycles | — | — | " +
          cell("worker_after_idle_memory_mb", *large["worker_after_idle_memory_mb"]) + " | " +
          cell("worker_after_peak_memory_mb", *large["worker_after_peak_memory_mb"]) + " |")
    print(f"\nSame answers on both builds. Took {time.monotonic() - began:.0f} s.")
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
                "warnings": ["the machine was busy"] if busy else []},
        **result,
    }
    path.write_text(json.dumps(whole, indent=2) + "\n")


if __name__ == "__main__":
    main(sys.argv[1:])
