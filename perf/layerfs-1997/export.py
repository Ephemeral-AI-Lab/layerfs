#!/usr/bin/env python3
"""`project export` of folders nested in each other, from a SQLite Store.

    python3 perf/layerfs-1997/export.py <main's layerfs> <the change's layerfs> [<main's Commit> <the change's Commit>]

On Linux, with two release builds and no mount. Both builds export the same
Commits; the folders, contents, modes and file times must be the same. It uses
a throwaway home on TMPDIR (on a disk: a SQLite Store refuses tmpfs), prints a
table and writes result.json next to itself. With the same build twice it shows
the noise and writes nothing.

An export from a Store on this computer runs in the calling process, so CPU and
memory are that process's own, and no idle memory is left to measure. With
`strace` it also counts the system calls of one more export of each.
"""
import hashlib, json, os, platform, shutil, subprocess, sys, tempfile, time
from pathlib import Path
from statistics import median

# name: folders, and whether each is in the one before; two small files in each
SIZES = {"large": (350, True), "small": (35, True), "opposite": (700, False)}
PAIRS = 3
LIMIT = 120  # seconds for the whole script
HERE = Path(__file__).resolve().parent


def setup(data, folders, nested):
    data.mkdir()
    at = data
    for i in range(folders):
        at = (at if nested else data) / ("d" if nested else f"d{i}")
        at.mkdir()
        for name in "ab":
            (at / name).write_text(f"{i} {name}\n")


def exported(folder):
    tree = hashlib.sha256()
    for path in sorted([folder, *folder.rglob("*")]):
        kept, content = path.lstat(), path.read_bytes() if path.is_file() else b""
        tree.update(repr((str(path.relative_to(folder)), kept.st_mode, kept.st_mtime_ns)).encode() + content)
    return tree.hexdigest()


def measure(build, environment, project, out):
    started = time.perf_counter()
    call = subprocess.Popen([build, "project", "export", project, out], env=environment, stdout=subprocess.DEVNULL)
    peak = 0
    while not (ended := os.wait4(call.pid, os.WNOHANG))[0]:
        for line in Path(f"/proc/{call.pid}/status").read_text().splitlines():
            if line.startswith("VmHWM:"):  # ru_maxrss would count this script's own memory
                peak = max(peak, int(line.split()[1]))
        time.sleep(0.002)
    took, call.returncode = (time.perf_counter() - started) * 1000, os.waitstatus_to_exitcode(ended[1])
    if call.returncode:
        sys.exit(f"stopped: {build} answered {call.returncode} for {project}")
    answer = exported(out)
    shutil.rmtree(out)
    return {
        "same": answer,
        "time_ms": took,
        "cpu_ms": (ended[2].ru_utime + ended[2].ru_stime) * 1000,
        "peak_memory_mb": peak / 1e3,
        "idle_memory_mb": 0.0,
        "disk_kb": 0.0,  # an export only reads the Store
    }


def calls(build, environment, project, out):
    """The system calls of one export, and those that look at a path or open one."""
    log = out.parent / "calls"
    subprocess.run(["strace", "-f", "-c", "-o", log, build, "project", "export", project, out],
                   env=environment, stdout=subprocess.DEVNULL, check=True)
    shutil.rmtree(out)
    rows = [line.split() for line in log.read_text().splitlines()]
    count = {row[-1]: int(row[3]) for row in rows if len(row) > 4 and row[3].isdigit()}
    return {"system_calls": count["total"], "statx": count.get("statx", 0), "openat": count.get("openat", 0)}


def run(builds, root):
    environment = {**os.environ, "LAYERFS_ROOT": str(root / "home"), "LAYERFS_CALLER": "user_bench"}
    environment.pop("LAYERFS_LOGS_TAG", None)
    subprocess.run([builds[0], "store", "create", "s"], env=environment, stdout=subprocess.DEVNULL, check=True)
    result = {}
    for name, (folders, nested) in SIZES.items():
        setup(root / name, folders, nested)
        subprocess.run([builds[0], "project", "init", f"s/{name}", root / name], env=environment, stdout=subprocess.DEVNULL, check=True)
        runs = [[], []]
        for pair in range(PAIRS):
            for arm in (0, 1) if pair % 2 == 0 else (1, 0):  # take turns going first
                runs[arm].append(measure(builds[arm], environment, f"s/{name}", root / "out"))
                if runs[arm][-1]["same"] != runs[0][0]["same"]:
                    sys.exit(f"stopped: {name} gives different results; a speedup must not change them")
        numbers = [key for key in runs[0][0] if key != "same"]
        pairs = {key: [[round(a[key], 1), round(b[key], 1)] for a, b in zip(*runs)] for key in numbers}
        counted = [calls(build, environment, f"s/{name}", root / "out") for build in builds] if shutil.which("strace") else [{}, {}]
        result[name] = {
            "folders": folders, "nested": nested, "files": 2 * folders,
            **{key: [round(median(pair[arm] for pair in pairs[key]), 1) for arm in (0, 1)] for key in numbers},
            "pairs": pairs,
            "counts": {key: [one[key] for one in counted] for key in counted[0]},
        }
    return result


def show(result):
    names = {"time_ms": "Time, ms", "cpu_ms": "CPU, ms", "peak_memory_mb": "Peak memory, MB",
             "idle_memory_mb": "Idle memory, MB", "disk_kb": "Disk added, KB"}
    print("| export | " + " | ".join(names.values()) + " |\n| --- |" + " ---: |" * len(names))
    for name, row in result.items():
        cells = []
        for key in names:
            main, change = row[key]
            text = f"{main:,} → {change:,}" + (f" ({(change - main) / main * 100:+.0f}%)" if main else "")
            cells.append(f"**{text}**" if key == "time_ms" else text)
        how = "in each other" if row["nested"] else "side by side"
        print(f"| {name}: {row['folders']:,} folders {how} | " + " | ".join(cells) + " |")
    print("\n| Count | " + " | ".join(result) + " | For each file, large |\n| --- |" + " ---: |" * (len(result) + 1))
    for key in result["large"]["counts"]:
        cells = ["{:,} → {:,}".format(*row["counts"][key]) for row in result.values()]
        cells.append(" → ".join(f"{n / result['large']['files']:.1f}" for n in result["large"]["counts"][key]))
        print(f"| {key} | " + " | ".join(cells) + " |")


def main(words):
    if len(words) not in (2, 4) or sys.platform != "linux":
        sys.exit(__doc__)
    builds, busy, began = [str(Path(build).resolve()) for build in words[:2]], os.getloadavg()[0] > os.cpu_count() / 2, time.monotonic()
    root = Path(tempfile.mkdtemp(prefix="lfs-bench-")).resolve()
    try:
        result = run(builds, root)
    finally:
        shutil.rmtree(root)
    show(result)
    took = time.monotonic() - began
    print(f"\nSame results on both builds. Took {took:.0f} s." + (" The machine was busy." if busy else ""))
    if took > LIMIT:
        sys.exit(f"over {LIMIT} seconds: make SIZES smaller")
    if builds[0] == builds[1]:
        print("The same build twice: these differences are noise. result.json is not written.")
        return
    version = [json.loads(subprocess.run([build, "--version", "--json"], check=True, stdout=subprocess.PIPE).stdout)["commit"] for build in builds]
    commits = words[2:] or version
    whole = {"main": commits[0], "change": commits[1], "cases": {"export": {"none": {
        "goal": "cpu_ms",
        "env": {"os": platform.platform(terse=True), "cpu": f"{platform.machine()}, {os.cpu_count()} cores", "store": "sqlite",
                "warnings": ["the machine was busy"] if busy else []},
        **result,
    }}}}
    (HERE / "result.json").write_text(json.dumps(whole, indent=2) + "\n")


if __name__ == "__main__":
    main(sys.argv[1:])
