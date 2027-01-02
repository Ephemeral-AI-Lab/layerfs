#!/usr/bin/env python3
"""Measure file apply --patch on SQLite and PostgreSQL without a mount.

    python3 perf/layerfs-1979/file_apply.py MAIN CHANGE MAIN_COMMIT CHANGE_COMMIT

Run from the repository root with two release CLIs and their LayerFS Commit
IDs. Use MAIN twice for noise. Docker needs postgres:16. Each fresh CLI
applies the same append to one name per inode on a copy of a closed Store.
Both builds must agree on that input. The duplicate-alias regression belongs
in the correctness tests because the original build produces different files.

Only the measured CLI sees a 10 ms delay on replies from the disposable
PostgreSQL container via the loopback relay. Relay turns include protocol
setup and shutdown and differ from Store round trips. CPU and RSS cover the
CLI alone. Disk measures net Store growth. OS and server caches are uncontrolled.
"""

import json
import os
import platform
import runpy
import secrets
import shutil
import signal
import subprocess
import sys
import tempfile
import time
from contextlib import contextmanager
from pathlib import Path
from statistics import median

CASE, GOAL, PAIRS, LIMIT = "file_apply", "time_ms", 3, 102  # leave time for Docker cleanup
SIZES = {"small": (2, 2), "large": (128, 2), "opposite": (128, 1)}  # inodes, names per inode
RESULT = Path(__file__).resolve().with_name("result.json")
NAMES = {
    "time_ms": "Time, ms",
    "cpu_ms": "CPU, ms",
    "peak_memory_mb": "Peak memory, MB",
    "idle_memory_mb": "Idle memory, MB",
    "disk_kb": "Disk added, KB",
}


class Postgres:
    def __init__(self, container, password):
        self.container, self.password = container, password
        address = subprocess.check_output(["docker", "port", container, "5432/tcp"], text=True)
        link = runpy.run_path("perf/layerfs-project-527/merge.py")["Link"]
        self.link = link("127.0.0.1", int(address.rsplit(":", 1)[1]))
        self.url = f"postgresql://127.0.0.1:{self.link.port}/lfs_case?sslmode=disable"
        self.sql("CREATE EXTENSION pg_stat_statements")

    def sql(self, query):
        cmd = ["docker", "exec", self.container, "psql", "-U", "postgres", "-XAt", "-v", "ON_ERROR_STOP=1", "-c"]
        return subprocess.check_output([*cmd, query], text=True).strip()

    def size_and_calls(self):
        data = self.sql(
            "SELECT pg_database_size(oid), (SELECT coalesce(sum(calls),0) FROM pg_stat_statements WHERE dbid=d.oid AND toplevel)"
            " FROM pg_database d WHERE datname='lfs_case'"
        )
        return map(int, data.split("|"))


@contextmanager
def database():
    password = secrets.token_hex(24)
    cmd = [
        "docker",
        "run",
        "--rm",
        "-d",
        "-p",
        "127.0.0.1::5432",
        "-e",
        "POSTGRES_PASSWORD",
        "postgres:16",
        "-c",
        "shared_preload_libraries=pg_stat_statements",
    ]
    container = subprocess.check_output(cmd, env={**os.environ, "POSTGRES_PASSWORD": password}, text=True).strip()
    try:
        # Wait for the TCP server, not the local setup socket.
        while subprocess.call(["docker", "exec", container, "pg_isready", "-q", "-h", "127.0.0.1", "-U", "postgres"]):
            time.sleep(0.2)
        yield Postgres(container, password)
    finally:
        subprocess.run(["docker", "stop", container], check=True, stdout=subprocess.DEVNULL, timeout=15)


def setup(build, root, env, pg, size, names):
    def call(*args, data=b""):
        return subprocess.check_output([build, *args], env=env, input=data)

    source = root / "source"
    source.mkdir()
    preview, expected = [], {}
    with (root / "input.patch").open("w") as patch:
        for i in range(size):
            path = f"file{i:03}"
            before = f"seed {i}\nold\n".encode()
            (source / path).write_bytes(before)
            expected[path] = before + b"new\n"
            if names == 2:
                alias = f"alias{i:03}"
                os.link(source / path, source / alias)
                expected[alias] = expected[path]
            patch.write(f"--- a/{path}\n+++ b/{path}\n@@ -2,1 +2,2 @@\n old\n+new\n")
            preview.append({"path": f"/{path}", "edit": i + 1, "op": "+", "line": 3, "text": "new"})

    call("home", "init")
    if pg:
        pg.sql("CREATE DATABASE lfs_case")
        call("store", "connect", "t", pg.url, "--user", "postgres", "--password-stdin", data=pg.password.encode())
    else:
        call("store", "create", "t")
    call("project", "init", "t/p", source)
    call("branch", "fork", "t/p", "w", "main")
    if any(Path(env["LAYERFS_ROOT"]).rglob("worker.sock")):
        sys.exit("Expected direct calls, found a worker")
    return preview, expected


def measure(build, root, env, pg, preview, expected):
    args = ["file", "apply", "t/p", "w", "--patch", root / "input.patch", "--json"]
    home = Path(env["LAYERFS_ROOT"])
    shutil.copytree(root / "snapshot", home, symlinks=True)
    store = home / "home/store/t/store.sqlite"
    if pg:
        pg.sql("CREATE DATABASE lfs_case TEMPLATE lfs_source")
        before, calls = pg.size_and_calls()
        trips = pg.link.trips
        pg.link.delay = 0.010
    else:
        before = store.stat().st_size
    started = time.perf_counter()
    proc = subprocess.Popen([build, *args], env=env, stdout=subprocess.PIPE)
    try:
        with proc.stdout:
            output = proc.stdout.read()
        _, status, usage = os.wait4(proc.pid, 0)
        elapsed = time.perf_counter() - started
        proc.returncode = os.waitstatus_to_exitcode(status)
    except BaseException:
        proc.kill()
        proc.wait()
        raise
    if proc.returncode:
        sys.exit(f"file apply exited with {proc.returncode}")
    if pg:
        pg.link.delay = 0
        after, total = pg.size_and_calls()
        counts = {"server_calls": total - calls, "relay_turns": pg.link.trips - trips}
        added = after - before
    else:
        counts = {}
        added = store.stat().st_size - before
    answer = json.loads(output)
    if not answer.pop("commit", None) or answer.get("unchanged") or answer.get("merged"):
        sys.exit("Expected one new Commit")
    if answer.get("changed_lines") != preview or answer.get("changed_lines_omitted"):
        sys.exit("Unexpected patch preview")

    saved = root / "saved"
    subprocess.run(
        [build, "project", "export", "t/p", saved, "--branch", "w"], env=env, stdout=subprocess.DEVNULL, check=True
    )
    # Export materializes a separate file per path. Verify the unpatched aliases too.
    files = {str(p.relative_to(saved)): p.read_bytes() for p in saved.rglob("*")}
    if files != expected:
        sys.exit("Expected exactly one append at every exported name")
    modes = {name: (saved / name).lstat().st_mode for name in files}
    shutil.rmtree(saved)
    if any(home.rglob("worker.sock")):
        sys.exit("Expected direct calls, found a worker")
    shutil.rmtree(home)
    if pg:
        pg.sql("DROP DATABASE lfs_case")
    return (answer, modes), {
        "time_ms": elapsed * 1000,
        "cpu_ms": (usage.ru_utime + usage.ru_stime) * 1000,
        "peak_memory_mb": usage.ru_maxrss * (1 if sys.platform == "darwin" else 1024) / 1e6,
        "idle_memory_mb": 0.0,  # local CLI exits, no daemon
        "disk_kb": added / 1000,
        **counts,
    }


def compare(builds, root, pg, size, names):
    # Use the documented direct route on both builds. A long home makes
    # a host worker socket ineligible, so all measured CPU belongs to the CLI.
    home = root / ("direct-" + "x" * 90)
    env = {k: v for k, v in os.environ.items() if not k.startswith("LAYERFS_")}
    env.update(LAYERFS_ROOT=str(home), LAYERFS_CALLER="user_bench")
    fixture = setup(builds[0], root, env, pg, size, names)
    if pg:
        pg.sql("ALTER DATABASE lfs_case RENAME TO lfs_source")
    home.rename(root / "snapshot")
    runs, reference = [[], []], None
    for pair in range(PAIRS):
        for arm in (0, 1) if pair % 2 == 0 else (1, 0):
            same, numbers = measure(builds[arm], root, env, pg, *fixture)
            if reference is None:
                reference = same
            if same != reference:
                sys.exit(f"Different answers or file modes for {size} inodes with {names} names each")
            runs[arm].append(numbers)
    if pg:
        pg.sql("DROP DATABASE lfs_source")
    pairs = {key: [[round(a[key], 3), round(b[key], 3)] for a, b in zip(*runs)] for key in runs[0][0]}
    return {
        "inodes": size,
        "names_per_inode": names,
        **{key: [median(col) for col in zip(*pairs[key])] for key in NAMES},
        "pairs": pairs,
        "counts": {key: rows[0] for key, rows in pairs.items() if key not in NAMES},
    }


def cell(key, main, change):
    percent = f" ({(change - main) / main * 100:+.0f}%)" if main else ""
    text = f"{main:,} → {change:,}{percent}"
    return f"**{text}**" if key == GOAL else text


def timeout(*_):
    raise TimeoutError(f"Stopped after {LIMIT} seconds")


def main(words):
    if len(words) != 4:
        sys.exit(__doc__)
    builds = [Path(path).resolve(strict=True) for path in words[:2]]
    noise = builds[0].samefile(builds[1])
    if not noise and RESULT.exists():
        sys.exit("result.json exists. Run a fresh copy of the script.")
    busy = os.getloadavg()[0] > os.cpu_count() / 2
    signal.signal(signal.SIGALRM, timeout)
    signal.alarm(LIMIT)
    began, cases = time.monotonic(), {}
    with database() as server:
        for kind, pg in [("sqlite", None), ("postgresql", server)]:
            result = {}
            for name, shape in SIZES.items():
                with tempfile.TemporaryDirectory(prefix="lfs-1979-", dir="/tmp") as folder:
                    result[name] = compare(builds, Path(folder).resolve(), pg, *shape)
            env = {
                "os": platform.platform(terse=True),
                "cpu": f"{platform.machine()}, {os.cpu_count()} cores",
                "store": kind,
                "cache": "fresh direct CLI, cloned database, OS and server caches uncontrolled",
                "cache_status": "INCOMPLETE",
                "delay_ms": 10 if pg else 0,
                "warnings": ["the machine was busy"] if busy else [],
            }
            cases[f"{CASE}_{kind}"] = {"none": {"goal": GOAL, "env": env, **result}}
    signal.alarm(0)
    for case in cases.values():
        result = case["none"]
        kind = result["env"]["store"]
        print(f"| file.apply, {kind} | " + " | ".join(NAMES.values()) + " |\n| --- |" + " ---: |" * len(NAMES))
        for name, (size, names) in SIZES.items():
            row = result[name]
            label = f"{name}, {size} inodes × {names} names"
            print(f"| {label} | " + " | ".join(cell(key, *row[key]) for key in NAMES) + " |")
        print()
    print(f"Same previews and exported files. Took {time.monotonic() - began:.1f} s.")
    if busy:
        print("The machine was busy.")
    if noise:
        print(json.dumps(cases))
        print("Same build twice. Noise only, no result written.")
        return
    whole = {"main": words[2], "change": words[3], "cases": cases}
    with RESULT.open("x") as output:
        output.write(json.dumps(whole, indent=2) + "\n")


if __name__ == "__main__":
    main(sys.argv[1:])
