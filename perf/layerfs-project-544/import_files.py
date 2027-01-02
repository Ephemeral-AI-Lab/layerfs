#!/usr/bin/env python3
"""How long `project init` takes into a PostgreSQL Store that answers after 10 ms.

    python3 perf/layerfs-project-544/import_files.py <main's layerfs> <the change's layerfs> [<main's Commit> <the change's Commit>]

Needs Docker: PostgreSQL runs in a container of its own, removed at the end. A
small relay in this script holds every message for 5 ms each way and counts the
round trips. `opposite` is the same project as `large` on SQLite, where there is
no round trip to save. The same build twice shows the noise and writes nothing.
"""
import asyncio
import hashlib
import json
import os
import platform
import random
import resource
import secrets
import shutil
import statistics
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

CASE, GOAL, PAIRS, LIMIT = "import_files", "time_ms", 3, 280
SIZES = {"small": 400, "large": 4000, "opposite": 4000}
DELAY_MS = 10
FOLDER = os.environ.get("BENCH_FOLDER", "/tmp")  # on a disk: a Store cannot live in memory
HERE = Path(__file__).resolve().parent
NAMES = {"time_ms": "Time, ms", "cpu_ms": "CPU, ms", "peak_memory_mb": "Peak memory, MB", "disk_kb": "Disk added, KB",
         "pg_round_trips": "Round trips", "pg_kb": "KB from PostgreSQL"}


def output(*words, **more):
    done = subprocess.run(words, capture_output=True, text=True, **more)
    if done.returncode:
        sys.exit(f"{' '.join(words[:4])}: {(done.stderr + done.stdout)[-500:]}")
    return done.stdout


def setup(data, size):
    """Source files of about 16 KB; every fourth is an earlier one with a few lines changed."""
    pick, texts = random.Random(544), []
    words = ["".join(pick.choices("abcdefghijklmnopqrstuvwxyz_", k=pick.randint(3, 11))) for _ in range(20000)]
    for i in range(size):
        if i % 4 == 3:
            lines = list(texts[pick.randrange(len(texts))])
            for _ in range(5):
                lines[pick.randrange(len(lines))] = " ".join(pick.choices(words, k=8))
        else:
            lines = [" ".join(pick.choices(words, k=8)) for _ in range(pick.randint(60, 420))]
        texts.append(lines)
        folder = data / f"d{i // 100:03}"
        folder.mkdir(exist_ok=True)
        (folder / f"f{i}.txt").write_text("\n".join(lines) + "\n")


def files(folder):
    """One value for every path, mode and byte below a folder."""
    all_of_it = hashlib.sha256()
    for path in sorted(path for path in folder.rglob("*") if ".git" not in path.relative_to(folder).parts):
        body = path.read_bytes() if path.is_file() else b""
        all_of_it.update(f"{path.relative_to(folder)} {path.stat().st_mode:o} {len(body)}\n".encode() + body)
    return all_of_it.hexdigest()


class Relay:
    """Passes bytes on after half the delay; a round trip is a request after an answer."""

    def __init__(self, port):
        self.to, self.trips, self.down, self.loop = port, 0, 0, asyncio.new_event_loop()
        self.delay = DELAY_MS / 2000
        ready = threading.Event()
        threading.Thread(target=self.run, args=(ready,), daemon=True).start()
        ready.wait()

    def run(self, ready):
        asyncio.set_event_loop(self.loop)
        server = self.loop.run_until_complete(asyncio.start_server(self.joined, "127.0.0.1", 0))
        self.port = server.sockets[0].getsockname()[1]
        ready.set()
        self.loop.run_forever()

    async def joined(self, reader, writer):
        far_reader, far_writer = await asyncio.open_connection("127.0.0.1", self.to)
        last = ["down"]
        await asyncio.gather(self.pass_on(reader, far_writer, "up", last), self.pass_on(far_reader, writer, "down", last),
                             return_exceptions=True)

    async def pass_on(self, reader, writer, way, last):
        held = asyncio.Queue()

        async def send():
            while (item := await held.get())[1]:
                await asyncio.sleep(max(0, item[0] - self.loop.time()))
                writer.write(item[1])
                await writer.drain()
            writer.close()

        sender = asyncio.create_task(send())
        while data := await reader.read(1 << 18):
            self.trips += way == "up" and last[0] == "down"
            self.down += len(data) if way == "down" else 0
            last[0] = way
            held.put_nowait((self.loop.time() + self.delay, data))
        held.put_nowait((0, b""))
        await sender


class Postgres:
    def __init__(self):
        self.name, self.password = "gh544-bench-" + secrets.token_hex(4), secrets.token_hex(8)
        output("docker", "run", "-d", "--rm", "--name", self.name, "-p", "127.0.0.1::5432", "-e",
               f"POSTGRES_PASSWORD={self.password}", "postgres:17-bookworm")
        self.port = int(output("docker", "port", self.name, "5432").strip().rsplit(":", 1)[1])
        while subprocess.run(["docker", "exec", self.name, "pg_isready", "-q", "-h", "127.0.0.1"], check=False).returncode:
            time.sleep(0.2)

    def sql(self, text, database="postgres"):
        return output("docker", "exec", self.name, "psql", "-U", "postgres", "-Atc", text, database).strip()


def measure(build, data, postgres, relay):
    root = Path(tempfile.mkdtemp(prefix="lfs-bench-", dir=FOLDER)).resolve()
    environment = {**os.environ, "LAYERFS_ROOT": str(root), "LAYERFS_CALLER": "user_bench"}

    def layerfs(*words, **more):
        return output(str(build), *words, env=environment, **more)

    base = "t" + secrets.token_hex(4)
    try:
        if postgres:
            postgres.sql(f"create database {base}")
            layerfs("store", "connect", "t", f"postgresql://127.0.0.1:{relay.port}/{base}", "--user", "postgres",
                    "--password-stdin", input=postgres.password)
            postgres.sql("checkpoint")
        else:
            layerfs("home", "init")
            layerfs("store", "create", "t")
        relay.delay = DELAY_MS / 2000
        trips, down, started = relay.trips, relay.down, time.perf_counter()
        call = subprocess.Popen([str(build), "project", "init", "t/p", str(data)], env=environment,
                                stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
        said = call.stdout.read()
        _, status, used = os.wait4(call.pid, 0)
        took = (time.perf_counter() - started) * 1000
        if status:
            sys.exit("project init failed: " + said[-500:])
        found = {"time_ms": took, "cpu_ms": (used.ru_utime + used.ru_stime) * 1000,
                 "peak_memory_mb": used.ru_maxrss / (1e6 if sys.platform == "darwin" else 1e3)}
        if postgres:
            found |= {"pg_round_trips": relay.trips - trips, "pg_kb": (relay.down - down) / 1000,
                      "disk_kb": int(postgres.sql("select pg_database_size(current_database())", base)) / 1000}
        else:
            found["disk_kb"] = sum(path.stat().st_size for path in root.rglob("store.sqlite*")) / 1000
        relay.delay = 0  # the check is not measured
        layerfs("project", "export", "t/p", str(root / "back"))
        found["same"] = files(root / "back")
        return found
    finally:
        if postgres:
            subprocess.run([str(build), "store", "disconnect", "t"], env=environment, capture_output=True, check=False)
            postgres.sql(f"drop database if exists {base} with (force)")
        shutil.rmtree(root, ignore_errors=True)


def cell(key, main, change):
    text = f"{main:,} → {change:,}" + (f" ({(change - main) / main * 100:+.0f}%)" if main else "")
    return f"**{text}**" if key == GOAL else text


def own_peak():
    """This process's peak, in MB: on Linux the peak of whatever it starts is never read below it."""
    return resource.getrusage(resource.RUSAGE_SELF).ru_maxrss / (1e6 if sys.platform == "darwin" else 1e3)


def main(words):
    if words[:1] == ["data"]:  # in a process of its own: it needs much memory
        return setup(Path(words[1]), int(words[2]))
    if len(words) not in (2, 4):
        sys.exit(__doc__)
    builds, busy = [Path(build).resolve() for build in words[:2]], os.getloadavg()[0] > os.cpu_count() / 2
    result, began, postgres = {}, time.monotonic(), Postgres()
    trees = Path(tempfile.mkdtemp(prefix="lfs-data-", dir=FOLDER))
    try:
        relay = Relay(postgres.port)
        for name, size in SIZES.items():
            data, runs = trees / str(size), [[], []]
            if not data.exists():
                data.mkdir()
                output(sys.executable, __file__, "data", str(data), str(size))
            for pair in range(PAIRS):
                for arm in (0, 1) if pair % 2 == 0 else (1, 0):  # take turns going first
                    if time.monotonic() - began > LIMIT:
                        sys.exit(f"stopped: over {LIMIT} seconds; make SIZES smaller")
                    runs[arm].append(measure(builds[arm], data, postgres if name != "opposite" else None, relay))
                    if runs[arm][-1]["same"] != files(data):
                        sys.exit(f"stopped: {name}: what was saved is not what was imported")
            pairs = {key: [[round(a[key], 1), round(b[key], 1)] for a, b in zip(*runs)] for key in NAMES if key in runs[0][0]}
            result[name] = {"files": size, **{key: [round(statistics.median(p[arm] for p in rows), 1) for arm in (0, 1)]
                                              for key, rows in pairs.items()}, "pairs": pairs}
    finally:
        subprocess.run(["docker", "rm", "-f", "-v", postgres.name], capture_output=True, check=False)
        shutil.rmtree(trees, ignore_errors=True)
    lowest = min(min(pair) for row in result.values() for pair in row["pairs"]["peak_memory_mb"])
    if sys.platform != "darwin" and own_peak() > 0.9 * lowest:
        sys.exit(f"stopped: this script itself needed {own_peak():.0f} MB, which hides the peaks")
    print(f"| {CASE} | " + " | ".join(NAMES.values()) + " |\n| --- |" + " ---: |" * len(NAMES))
    for name, title in (("large", "PostgreSQL, 10 ms"), ("small", "PostgreSQL, 10 ms"), ("opposite", "SQLite")):
        row = result[name]
        print(f"| {name}: {row['files']:,} files, {title} | " + " | ".join(cell(k, *row[k]) if k in row else "-" for k in NAMES) + " |")
    print(f"\nSame results on both builds. Took {time.monotonic() - began:.0f} s." + (" The machine was busy." if busy else ""))
    if builds[0] == builds[1]:
        print("The same build twice: these differences are noise. result.json is not written.")
        return
    version = [json.loads(output(str(build), "--version", "--json"))["commit"] for build in builds]
    commits = words[2:] or version
    path = HERE / "result.json"
    others = json.loads(path.read_text())["cases"] if path.exists() else {}
    report = {"main": commits[0], "change": commits[1], "cases": others | {CASE: {"main": commits[0], "change": commits[1], "none": {
        "goal": GOAL, "env": {"os": platform.platform(terse=True), "cpu": f"{platform.machine()}, {os.cpu_count()} cores",
                              "store": f"postgresql 17 in Docker, {DELAY_MS} ms added; opposite: sqlite",
                              "warnings": ["the machine was busy"] if busy else []}, **result}}}}
    path.write_text(json.dumps(report, indent=2) + "\n")


if __name__ == "__main__":
    main(sys.argv[1:])
