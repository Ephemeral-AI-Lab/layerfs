#!/usr/bin/env python3
"""SQLite and PostgreSQL commit.list, no mount. Run at the repository root.

    python3 perf/layerfs-1840/commit_list.py MAIN CHANGE MAIN_COMMIT CHANGE_COMMIT

Use MAIN twice for noise. The timed step is one CLI call. Each run restores
the same closed Store, so even IDs, dates and cursors must match exactly.
Supply two release CLIs and their LayerFS Commit IDs. Docker needs postgres:16.
The CLI runs on the host. Only its loopback connection to a disposable
PostgreSQL container gets a 10 ms delay, only for the measured call. Relay turns include protocol setup
and shutdown and do not equal Store round trips. PostgreSQL memory and
CPU are excluded. Database growth is the net size change, not bytes written.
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

CASE, GOAL, PAIRS, LIMIT = "commit_list", "time_ms", 3, 102
SIZES = {"small": 2, "large": 20, "opposite": 0}  # writes after taking the cursor
PAGE = ["commit", "list", "t/p", "w", "--limit", "2", "--detail", "--json"]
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
            "SELECT pg_database_size(oid), (SELECT coalesce(sum(calls),0) FROM pg_stat_statements WHERE dbid=d.oid)"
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


def setup(build, root, env, successors, pg):
    def call(*args, data=b""):
        return subprocess.check_output([build, *args], env=env, input=data)

    source = root / "source"
    source.mkdir()
    (source / "item").write_bytes(b"seed\n")
    call("home", "init")
    if pg:
        pg.sql("CREATE DATABASE lfs_case")
        call("store", "connect", "t", pg.url, "--user", "postgres", "--password-stdin", data=pg.password.encode())
    else:
        call("store", "create", "t")
    call("project", "init", "t/p", source)
    call("branch", "fork", "t/p", "base", "main")
    call("file", "write", "t/p", "base", "/item", data=b"base\n")
    call("branch", "fork", "t/p", "w", "base")
    fork = json.loads(call("branch", "get", "t/p", "w", "--json"))["commit"]
    commits, args = [], PAGE
    for i in range(4 + successors):
        if i == 4:
            first = json.loads(call(*PAGE))
            args = PAGE + ["--cursor", first["next_cursor"]]
        written = call("file", "write", "t/p", "w", "/item", "-m", f"write {i}", "--json", data=f"{i}\n".encode())
        commits.append(json.loads(written)["commit"])
    # Page two still ends at the fork after the head moves. The opposite
    # case asks for page one without taking or supplying a cursor.
    expected = commits[1::-1] if successors else commits[3:1:-1]
    if list(Path(env["LAYERFS_ROOT"]).rglob("worker.sock")):
        sys.exit("Expected direct calls, found a worker")
    return args, expected, fork if successors else None


def measure(build, root, env, pg, args, expected, fork):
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
        sys.exit(f"commit list exited with {proc.returncode}")
    if pg:
        pg.link.delay = 0
        after, total = pg.size_and_calls()
        counts = {"server_calls": total - calls, "relay_turns": pg.link.trips - trips}
        added = after - before
    else:
        counts = {}
        added = store.stat().st_size - before
    answer = json.loads(output)
    if (
        [item["commit"] for item in answer["items"]] != expected
        or answer.get("forked_from") != fork
        or bool(answer.get("next_cursor")) != (fork is None)
    ):
        sys.exit("Unexpected page order, cursor or fork point")

    saved = root / "saved"
    subprocess.run(
        [build, "project", "export", "t/p", saved, "--branch", "w"], env=env, stdout=subprocess.DEVNULL, check=True
    )
    files = [
        (str(p.relative_to(saved)), p.lstat().st_mode, p.read_bytes() if p.is_file() else None)
        for p in sorted(saved.rglob("*"))
    ]
    shutil.rmtree(saved)
    if list(home.rglob("worker.sock")):
        sys.exit("Expected direct calls, found a worker")
    shutil.rmtree(home)
    if pg:
        pg.sql("DROP DATABASE lfs_case")
    return (
        (answer, files),
        counts,
        {
            "time_ms": elapsed * 1000,
            "cpu_ms": (usage.ru_utime + usage.ru_stime) * 1000,
            "peak_memory_mb": usage.ru_maxrss * (1 if sys.platform == "darwin" else 1024) / 1e6,
            "idle_memory_mb": 0.0,  # local CLI exits, no daemon
            "disk_kb": added / 1000,
        },
    )


def compare(builds, root, successors, pg):
    # Use the documented direct route on both builds. A long home makes
    # a host worker socket ineligible, so all measured CPU belongs to the CLI.
    home = root / ("direct-" + "x" * 90)
    env = {k: v for k, v in os.environ.items() if not k.startswith("LAYERFS_")}
    env.update(LAYERFS_ROOT=str(home), LAYERFS_CALLER="user_bench")
    fixture = setup(builds[0], root, env, successors, pg)
    if pg:
        pg.sql("ALTER DATABASE lfs_case RENAME TO lfs_source")
    counts = {}
    home.rename(root / "snapshot")
    runs, reference = [[], []], None
    for pair in range(PAIRS):
        for arm in (0, 1) if pair % 2 == 0 else (1, 0):
            same, work, numbers = measure(builds[arm], root, env, pg, *fixture)
            if pair == 0:
                for key, value in work.items():
                    counts.setdefault(key, []).append(value)
            if reference is None:
                reference = same
            if same != reference:
                sys.exit(f"Different answers or saved files with {successors} successors")
            runs[arm].append(numbers)
    if pg:
        pg.sql("DROP DATABASE lfs_source")
    pairs = {key: [[round(a[key], 2), round(b[key], 2)] for a, b in zip(*runs)] for key in NAMES}
    return {
        "successors": successors,
        **{key: [median(col) for col in zip(*values)] for key, values in pairs.items()},
        "pairs": pairs,
        "counts": counts,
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
            for name, size in SIZES.items():
                with tempfile.TemporaryDirectory(prefix="lfs-1840-", dir="/tmp") as folder:
                    result[name] = compare(builds, Path(folder).resolve(), size, pg)
            print(f"| commit.list, {kind} | " + " | ".join(NAMES.values()) + " |\n| --- |" + " ---: |" * len(NAMES))
            for name, row in result.items():
                label = f"{name}, +{SIZES[name]} commits" if SIZES[name] else "opposite, first page"
                print(f"| {label} | " + " | ".join(cell(key, *row[key]) for key in NAMES) + " |")
            env = {
                "os": platform.platform(terse=True),
                "cpu": f"{platform.machine()}, {os.cpu_count()} cores",
                "store": kind,
                "cache": "fresh direct CLI, cloned database, OS and server caches uncontrolled",
                "delay_ms": 10 if pg else 0,
                "warnings": ["the machine was busy"] if busy else [],
            }
            cases[f"{CASE}_{kind}"] = {"none": {"goal": GOAL, "env": env, **result}}
    signal.alarm(0)
    print(f"Same pages and files. Took {time.monotonic() - began:.1f} s.")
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
