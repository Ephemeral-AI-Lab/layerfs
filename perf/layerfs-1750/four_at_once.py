#!/usr/bin/env python3
"""Four-way Sandbox and Workspace concurrency, with p50 and p95 phase times.

    python3 four_at_once.py <main layerfs> <change layerfs> [<main Commit> <change Commit>]

Linux only. Each arm uses a new home and the default namespaces Sandbox runtime.
Four calls in a phase start together; each call is timed by its own thread.
Three pairs alternate build order. main-vs-main prints noise and writes nothing.
"""
import contextlib, json, math, os, platform, shutil, signal, subprocess, sys, tempfile, time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from statistics import median

CASE = "four_at_once"
GOAL = "time_ms"
PAIRS = 3
LIMIT = 120
HERE = Path(__file__).resolve().parent
MODES = ("four_sandboxes", "four_workspaces")
PHASES = ("create", "mount", "write", "commit", "unmount", "remove")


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


def percentile(samples, fraction):
    """Nearest-rank percentile; p50 is the ordinary median."""
    if fraction == 0.5:
        return median(samples)
    ordered = sorted(samples)
    return ordered[math.ceil(fraction * len(ordered)) - 1]


def measure(build):
    root = Path(tempfile.mkdtemp(prefix="lfs-bench-472-", dir=os.environ.get("LAYERFS_BENCH_TMP", "/tmp"))).resolve()
    root.chmod(0o711)  # namespaces commands enter the run folder as another identity
    layerfs_root, data = root / "root", root / "data"
    home = layerfs_root / "home"
    environment = {**os.environ, "LAYERFS_ROOT": str(layerfs_root), "LAYERFS_CALLER": "user_bench"}
    sandboxes = set()

    def layerfs(*words):
        return output(str(build), *words, env=environment)

    def concurrent(commands):
        def call(words):
            started = time.perf_counter()
            done = subprocess.run([str(build), *words], env=environment, text=True,
                                  stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=LIMIT)
            took = (time.perf_counter() - started) * 1000
            if done.returncode:
                raise RuntimeError(f"{' '.join(words)}: {done.stderr.strip()}")
            return took
        with ThreadPoolExecutor(max_workers=4) as pool:
            return list(pool.map(call, commands))

    def remove_all():
        for sandbox in tuple(sandboxes):
            try:
                layerfs("sandbox", "remove", sandbox, "--force")
            except Exception:
                pass
        sandboxes.clear()

    try:
        layerfs_root.mkdir()
        data.mkdir()
        (data / "seed.txt").write_text("layerfs-project 472\n")
        layerfs("home", "init")
        layerfs("store", "create", "t")
        layerfs("project", "init", "t/p", str(data))
        branches = [f"w{i}" for i in range(4)]
        for branch in branches:
            layerfs("branch", "fork", "t/p", branch, "main")

        result = {}
        names = [f"s{i}" for i in range(4)]
        sandboxes.update(names)
        samples = {phase: [] for phase in PHASES}
        samples["create"] = concurrent([("sandbox", "create", name) for name in names])
        samples["mount"] = concurrent([
            ("workspace", "mount", "t/p", branch, "--sandbox", name, "--name", branch)
            for name, branch in zip(names, branches)])
        samples["write"] = concurrent([
            ("workspace", "exec", f"{name}:{branch}", f"printf 'payload {i}\\n' > payload.txt")
            for i, (name, branch) in enumerate(zip(names, branches))])
        samples["commit"] = concurrent([
            ("workspace", "commit", f"{name}:{branch}", "-m", "four at once")
            for name, branch in zip(names, branches)])
        samples["unmount"] = concurrent([
            ("workspace", "unmount", f"{name}:{branch}") for name, branch in zip(names, branches)])
        samples["remove"] = concurrent([("sandbox", "remove", name) for name in names])
        sandboxes.clear()
        result["four_sandboxes"] = samples

        sandboxes.add("shared")
        layerfs("sandbox", "create", "shared", "--workspaces", "4")
        samples = {phase: [] for phase in PHASES}
        samples["mount"] = concurrent([
            ("workspace", "mount", "t/p", branch, "--sandbox", "shared", "--name", branch)
            for branch in branches])
        samples["write"] = concurrent([
            ("workspace", "exec", f"shared:{branch}", f"printf 'payload {i}\\n' > payload.txt")
            for i, branch in enumerate(branches)])
        samples["commit"] = concurrent([
            ("workspace", "commit", f"shared:{branch}", "-m", "four at once")
            for branch in branches])
        samples["unmount"] = concurrent([
            ("workspace", "unmount", f"shared:{branch}") for branch in branches])
        layerfs("sandbox", "remove", "shared")
        sandboxes.clear()
        result["four_workspaces"] = samples

        answers = tuple(layerfs("file", "read", "t/p", branch, "/payload.txt")
                        for branch in branches)
        expected = tuple(f"     1\tpayload {i}\n" for i in range(4))
        if answers != expected:
            raise RuntimeError(f"committed data differs: {answers!r}")
        return {mode: {"same": answers,
                       "time_ms": sum(max(values) for values in samples.values() if values),
                       "samples": samples}
                for mode, samples in result.items()}
    finally:
        remove_all()
        stop_processes(home)
        shutil.rmtree(root, ignore_errors=True)


def cell(main, change):
    percent = f" ({(change - main) / main * 100:+.0f}%)" if main else ""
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
            if any(runs[arm][-1][mode]["same"] != runs[0][0][mode]["same"] for mode in MODES):
                sys.exit("stopped: the two builds saved different data")

    result = {}
    for mode in MODES:
        keys = [f"{phase}_{suffix}_ms" for phase in PHASES for suffix in ("p50", "p95")
                if any(runs[0][0][mode]["samples"][phase])] + ["time_ms"]
        pairs = {}
        for key in keys:
            rows = []
            for a, b in zip(*runs):
                def value(run):
                    if key == "time_ms":
                        return run[mode]["time_ms"]
                    phase, suffix, _ = key.rsplit("_", 2)
                    return percentile(run[mode]["samples"][phase], 0.5 if suffix == "p50" else 0.95)
                rows.append([round(value(a), 1) + 0.0, round(value(b), 1) + 0.0])
            pairs[key] = rows
        entry = {key: [median(pair[arm] for pair in pairs[key]) for arm in (0, 1)] for key in keys}
        # Percentiles of all 12 individual calls, rather than only three pair summaries.
        for phase in PHASES:
            samples = [[sample for run in runs[arm] for sample in run[mode]["samples"][phase]]
                       for arm in (0, 1)]
            if samples[0]:
                entry[f"{phase}_p50_ms"] = [percentile(values, 0.5) for values in samples]
                entry[f"{phase}_p95_ms"] = [percentile(values, 0.95) for values in samples]
        entry["pairs"] = pairs
        entry["samples_ms"] = [[{phase: run[mode]["samples"][phase] for phase in PHASES}
                                for run in runs[arm]] for arm in (0, 1)]
        result[mode] = entry

    print("| Case | Phase | p50, ms | p95, ms |")
    print("| --- | --- | ---: | ---: |")
    for mode in MODES:
        for phase in PHASES:
            key = f"{phase}_p50_ms"
            if key in result[mode]:
                print(f"| {mode} | {phase} | {cell(*result[mode][key])} | "
                      f"{cell(*result[mode][phase + '_p95_ms'])} |")
    print(f"\nSame committed data on both builds. Took {time.monotonic() - began:.0f} s.")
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
                "concurrency": 4, "percentile_samples_per_build": 12,
                "warnings": ["the machine was busy"] if busy else []},
        **result,
    }
    path.write_text(json.dumps(whole, indent=2) + "\n")


if __name__ == "__main__":
    main(sys.argv[1:])
