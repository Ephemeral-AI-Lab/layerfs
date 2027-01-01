#!/usr/bin/env python3
"""A large Branch merged into a small one, and a Branch of edits published.

    python3 perf/layerfs-project-527/merge.py <main's layerfs> <the change's layerfs> <PostgreSQL> [<main's Commit> <the change's Commit>]

On Linux, with two release builds and no mount. <PostgreSQL> is
postgresql://<host>:<port>/<database>, an empty throwaway database whose role
`postgres` needs no password. Every reply of it is held for 10 ms while a call
is timed, by a proxy in this script that also counts the round trips.

`merge` merges a Branch that added a file to each of n folders into a Branch
with one other change; `publish` publishes a Branch that edited a file in each
of n folders. Both run once with a few and once with many folders. The opposite
case is on a SQLite Store, where a request costs no round trip: both calls get
a Branch that removed deep folders and wrote them again, so that reading ahead
meets its limits. Each timed call starts with a new worker that has read
nothing.

It uses a throwaway home for each build on TMPDIR, prints a table and writes result.json next
to itself. With the same build twice it shows the noise and writes nothing.
"""
import contextlib, hashlib, json, os, platform, queue, shutil, signal, socket, struct, subprocess, sys, tempfile, threading, time
from pathlib import Path
from statistics import median
from urllib.parse import urlsplit

SIZES = {"small": ("postgresql", 15), "large": ("postgresql", 150), "opposite": ("sqlite", 2048)}
DEPTH = 16  # of the opposite case: n folders in chains of this depth
CASES = ["merge", "publish"]
PAIRS = 3
DELAY = 0.010
LIMIT = 120  # seconds for the whole script
HERE = Path(__file__).resolve().parent


class Link:
    """The way to PostgreSQL: each reply arrives `delay` seconds later."""

    def __init__(self, host, port):
        self.server, self.delay, self.trips, self.lock = (host, port), 0, 0, threading.Lock()
        self.listener = socket.create_server(("127.0.0.1", 0), backlog=64)
        self.port = self.listener.getsockname()[1]
        threading.Thread(target=self.accept, daemon=True).start()

    def accept(self):
        while True:
            client, _ = self.listener.accept()
            server = socket.create_connection(self.server)
            for end in (client, server):
                end.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            answered = [True]
            for ends in ((client, server, True), (server, client, False)):
                threading.Thread(target=self.pump, args=(*ends, answered), daemon=True).start()

    def pump(self, source, target, asks, answered):
        waiting = queue.Queue()
        threading.Thread(target=self.send, args=(target, waiting), daemon=True).start()
        data = b"-"
        while data:
            try:
                data = source.recv(1 << 18)
            except OSError:
                data = b""
            with self.lock:
                if data and asks and answered[0]:  # a request after a reply is a new round trip
                    self.trips += 1
                    answered[0] = False
                elif data and not asks:
                    answered[0] = True
            waiting.put((time.monotonic() + (0 if asks else self.delay), data))

    @staticmethod
    def send(target, waiting):
        with contextlib.suppress(OSError):
            while True:
                at, data = waiting.get()
                time.sleep(max(0, at - time.monotonic()))
                if not data:
                    return target.shutdown(socket.SHUT_WR)
                target.sendall(data)


class Home:
    """A throwaway home for one build, with a SQLite Store and the PostgreSQL one."""

    def __init__(self, root, build, link):
        self.root, self.build, self.link = root, build, link
        self.environment = {**os.environ, "LAYERFS_ROOT": f"{root}/home", "LAYERFS_CALLER": "user_bench"}
        self.environment.pop("LAYERFS_LOGS_TAG", None)
        (root / "home").mkdir(parents=True)
        self.run("home", "init")
        self.run("store", "create", "sqlite")
        url = f"postgresql://127.0.0.1:{link.port}{link.database}"
        self.run("store", "connect", "postgresql", url, "--user", "postgres", "--password-stdin", stdin="none\n")

    def run(self, *words, stdin=""):
        """Runs one command: its CPU ms."""
        before = os.times()
        done = subprocess.run([str(self.build), *words], input=stdin, text=True, capture_output=True, env=self.environment)
        if done.returncode:
            sys.exit(f"stopped: {' '.join(words[:3])} ended with {done.returncode}: {done.stderr[-400:]}")
        after = os.times()
        return (after.children_user + after.children_system - before.children_user - before.children_system) * 1000

    def worker(self):
        """The process that listens on this home's socket, if one does. One
        that holds a password hides its environment, so nothing else tells."""
        with socket.socket(socket.AF_UNIX) as asked:
            try:
                asked.connect(f"{self.root}/home/home/machine/linux-host/worker.sock")
            except OSError:
                return None
            return struct.unpack("3i", asked.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))[0]

    def usage(self):
        """CPU ms so far of the worker that runs the Store calls, and its
        highest memory in MB."""
        until = time.monotonic() + 1
        while not (pid := self.worker()):
            if time.monotonic() > until:
                sys.exit("stopped: no worker runs the Store calls")
            time.sleep(0.01)
        fields = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
        status = dict(line.split(":", 1) for line in Path(f"/proc/{pid}/status").read_text().splitlines())
        cpu = (int(fields[11]) + int(fields[12])) * 1000 / os.sysconf("SC_CLK_TCK")
        return cpu, int(status["VmHWM"].split()[0]) / 1e3

    def stop(self):
        pid = self.worker()
        if pid is None:
            return
        os.kill(pid, signal.SIGTERM)
        for _ in range(200):
            if not Path(f"/proc/{pid}").exists():
                return
            time.sleep(0.02)
        sys.exit("stopped: a worker does not end")


def exported(folder, salt):
    """Every file: its name, mode and content without what marks the run."""
    tree = hashlib.sha256()
    for path in sorted(folder.rglob("*")):
        content = path.read_text().replace(salt, "") if path.is_file() else ""
        tree.update(repr((str(path.relative_to(folder)), path.lstat().st_mode, content)).encode())
    return tree.hexdigest()


def measure(home, store, size, run, compare):
    """One run of both calls: their files, if they are to be compared, and numbers."""
    salt, project, result = f"run{run:03} ", f"{store}/p{run}", {}
    data = home.root / f"data{run}"
    if store == "sqlite":
        folders = [f"c{n // DEPTH:03}" + "/d" * (n % DEPTH) for n in range(size)]
    else:
        folders = [f"d{n:04}" for n in range(size)]
    for n, folder in enumerate(folders):
        (data / folder).mkdir(parents=True)
        (data / folder / "old").write_text(f"{salt}{n}\n")
    layerfs = home.run
    layerfs("project", "init", project, str(data))
    for branch, name in (("adds", "new"), ("edits", "old")):
        changes = [
            {"op": "write", "path": f"/{folder}/{name}", "content": f"{salt}{branch} {n}\n"}
            for n, folder in enumerate(folders)
        ]
        if store == "sqlite":  # the same files again, every third with other content
            changes = [{"op": "rm", "path": f"/{folder}", "recursive": True} for folder in folders[::DEPTH]]
            for n, folder in enumerate(folders):
                changes.append({"op": "write", "path": f"/{folder}/old", "content": f"{salt}{n}{branch * (n % 3 == 0)}\n"})
        (home.root / "changes.json").write_text(json.dumps(changes))
        layerfs("branch", "fork", project, branch, "main")
        layerfs("file", "apply", project, branch, "--from", str(home.root / "changes.json"))
    (home.root / "left").write_text("left\n")
    layerfs("branch", "fork", project, "left", "main")
    layerfs("file", "write", project, "left", "/left", "--create", "--from", str(home.root / "left"))
    calls = {
        "merge": ["branch", "merge", project, "left", "adds", "--into", "both"],
        "publish": ["branch", "publish", project, "edits"],
    }
    for case, call in calls.items():
        home.stop()
        layerfs("branch", "get", project, "main")
        (cpu, _), trips = home.usage(), home.link.trips
        home.link.delay = DELAY
        started = time.perf_counter()
        used = layerfs(*call)
        took = (time.perf_counter() - started) * 1000
        home.link.delay = 0
        after, peak = home.usage()
        result[case] = {"time_ms": took, "cpu_ms": after - cpu + used, "peak_memory_mb": peak}
        if store == "postgresql":
            result[case]["pg_round_trips"] = home.link.trips - trips
    trees = []
    for branch in ("both", "main") if compare else ():
        layerfs("project", "export", project, str(home.root / f"out{run}{branch}"), "--branch", branch)
        trees.append(exported(home.root / f"out{run}{branch}", salt))
    home.stop()
    return trees, result


def cell(main, change):
    percent = f" ({(change - main) / main * 100:+.0f}%)" if main else ""
    return f"{main:,} → {change:,}{percent}"


def main(words):
    if len(words) not in (3, 5) or sys.platform != "linux":
        sys.exit(__doc__)
    builds, server = [Path(build).resolve() for build in words[:2]], urlsplit(words[2])
    busy = os.getloadavg()[0] > os.cpu_count() / 4
    cases, began, run = {case: {} for case in CASES}, time.monotonic(), 0
    link = Link(server.hostname, server.port or 5432)
    link.database = server.path
    root = Path(tempfile.mkdtemp(prefix="lfs-bench-")).resolve()
    homes = []
    try:
        homes = [Home(root / name, build, link) for name, build in zip(("first", "second"), builds)]
        for name, (store, size) in SIZES.items():
            runs = [[], []]
            for pair in range(PAIRS):
                for arm in (0, 1) if pair % 2 == 0 else (1, 0):  # take turns going first
                    if time.monotonic() - began > LIMIT:
                        sys.exit(f"stopped: over {LIMIT} seconds; make SIZES smaller")
                    run += 1
                    runs[arm].append(measure(homes[arm], store, size, run, compare=pair == 0))
                if runs[0][0][0] != runs[1][0][0]:
                    sys.exit(f"stopped: {name} gives different results")
            for case in CASES:
                pairs = {
                    key: [[round(a[case][key], 1), round(b[case][key], 1)] for (_, a), (_, b) in zip(*runs)]
                    for key in runs[0][0][1][case]
                }
                medians = {key: [median(pair[arm] for pair in rows) for arm in (0, 1)] for key, rows in pairs.items()}
                cases[case][name] = {"store": store, "folders": size, **medians, "pairs": pairs}
    finally:
        for home in homes:
            home.stop()
        shutil.rmtree(root)

    print("| Case, Store, changed folders | Time, ms | CPU, ms | Peak memory, MB | Round trips |")
    print("| --- | ---: | ---: | ---: | ---: |")
    for case, sizes in cases.items():
        for row in sizes.values():
            keys = ("time_ms", "cpu_ms", "peak_memory_mb", "pg_round_trips")
            numbers = [cell(*row[key]) if key in row else "" for key in keys]
            print(f"| {case}, {row['store']}, {row['folders']:,} | " + " | ".join(numbers) + " |")
    print(f"\nSame files on both builds, compared in the first pair. Took {time.monotonic() - began:.0f} s.")
    if busy:
        print("The machine was busy: say so in the pull request.")
    if builds[0] == builds[1]:
        print("The same build twice: these differences are noise. result.json is not written.")
        return
    version = [
        json.loads(subprocess.check_output([str(build), "--version", "--json"], text=True))["commit"] for build in builds
    ]
    before, after = words[3:] or version
    env = {
        "os": platform.platform(terse=True),
        "cpu": f"{platform.machine()}, {os.cpu_count()} cores",
        "store": f"postgresql, each reply held {DELAY * 1000:.0f} ms; the opposite case sqlite",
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
