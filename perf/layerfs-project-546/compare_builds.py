#!/usr/bin/env python3
"""layerfs-project#546: mount, status, exec, commit and unmount on several builds.

    python3 compare_builds.py --case CASE [--sizes 4,16] [--store sqlite|postgres] [--out FILE] LABEL=LAYERFS LABEL=LAYERFS ...

The first build is the base; every other build is compared with it. Give one
build twice (`main=... again=...`) for the noise. `run_in_docker.sh` beside this
file starts it, with PostgreSQL behind the proxy when a case needs it.

    sequence  one caller, one call after the other, beside N-1 other Workspaces
    four      four callers, each with its own Workspace; every call starts together
    held      exec, status and commit while a mount of another Store hangs in the
              same Sandbox (its daemon is stopped for HOLD seconds)
    counts    one traced cycle (strace): the calls' files, connections and
              requests. Not timed, and the load of the machine does not change it.
    pg-trips  one cycle on PostgreSQL: the round trips of each call, not timed

Fixed before the first run: three rounds, the order of the builds turned round
each time; the median of the rounds is reported and every round is kept. One
warm-up cycle is kept apart as `first`. Each run has its own LayerFS home. Runs
stop when two builds answer differently. Linux, root in a privileged container.

`--case proxy` is the PostgreSQL proxy: it delays, and counts round trips. A
round trip is client bytes that follow server bytes on one connection.
"""
import argparse, asyncio, json, os, re, shutil, signal, socket, subprocess, sys, tempfile, threading, time
from pathlib import Path
from statistics import median

ROUNDS = 3
CYCLES = 8  # measured cycles of one run, after the warm-up
FOUR_CYCLES = 6
HOLD = 2.0
NOT_OPENED = "the client has not opened its Store"  # main's answer to commit --expected on PostgreSQL
LIMIT = 60  # seconds for one call
OPS = ("mount", "status", "exec", "status_changed", "commit", "commit_expected", "commit_clean", "exec_by_id", "unmount")
FOUR_OPS = ("mount", "status", "exec", "commit", "unmount")
WRITEBACK = []  # one word with --writeback
CGROUP = Path("/sys/fs/cgroup/cpu.stat")


# ---- the machine -----------------------------------------------------------
def own_cpu_ms():
    """The CPU time of everything in this container: the calls, daemons, Sandboxes."""
    return int(re.search(r"usage_usec (\d+)", CGROUP.read_text())[1]) / 1000


def all_cpu_ms():
    ticks = [int(n) for n in Path("/proc/stat").read_text().split("\n", 1)[0].split()[1:9]]
    return (sum(ticks) - ticks[3] - ticks[4]) * 1000 / os.sysconf("SC_CLK_TCK")


class Load:
    """How busy the machine was during a run, without the run itself."""

    def __enter__(self):
        self.at, self.own, self.all = time.monotonic(), own_cpu_ms(), all_cpu_ms()
        self.first = os.getloadavg()[0]
        return self

    def __exit__(self, *_):
        took = (time.monotonic() - self.at) * 1000
        others = max(0.0, (all_cpu_ms() - self.all) - (own_cpu_ms() - self.own)) / took
        self.seen = {"load_before": round(self.first, 1), "load_after": round(os.getloadavg()[0], 1),
                     "cores_used_by_others": round(others, 2)}


# ---- one home of one build -------------------------------------------------
class Home:
    def __init__(self, build, args):
        self.build, self.args = str(build), args
        self.root = Path(tempfile.mkdtemp(prefix="lfs546-", dir=args.tmp)).resolve()
        self.root.chmod(0o711)
        (self.root / "root").mkdir()
        self.environment = {**os.environ, "LAYERFS_ROOT": str(self.root / "root"), "HOME": str(self.root),
                            "LAYERFS_CALLER": "user_bench"}

    def __enter__(self):
        try:
            data = self.root / "data"
            data.mkdir()
            for i in range(20):
                (data / f"f{i}.txt").write_text(f"file {i}\n")
            self.call("home", "init")
            self.call("machine", "start", "linux-host")
            if self.args.store == "postgres":
                proxy("delay 0")
                name = proxy("database")
                self.call("store", "connect", "s1", f"postgresql://{self.args.proxy}:5432/{name}?sslmode=disable",
                          "--user", "postgres", "--password-stdin", stdin="bench\n")
                self.call("store", "attach", "s1", "--machine", "linux-host")
            else:
                self.call("store", "create", "s1", "--machine", "linux-host")
            self.call("project", "init", "s1/p", str(data))
            self.call("sandbox", "create", "box", "--machine", "linux-host", "--workspaces", "200")
            return self
        except BaseException:
            self.__exit__()
            raise

    def __exit__(self, *_):
        if self.args.store == "postgres":
            proxy("delay 0")
        for words in (("sandbox", "remove", "box", "--force"), ("machine", "stop", "linux-host")):
            subprocess.run([self.build, *words], env=self.environment, capture_output=True, timeout=LIMIT)
        for pid in self.daemons():
            os.kill(pid, signal.SIGKILL)
        shutil.rmtree(self.root, ignore_errors=True)

    def call(self, *words, stdin=None, before=()):
        done = subprocess.run([*before, self.build, *words], env=self.environment, input=stdin,
                              capture_output=True, text=True, timeout=LIMIT)
        if done.returncode:
            raise RuntimeError(f"{self.build} {' '.join(words)}: exit {done.returncode}: {done.stderr.strip()[-600:]}")
        return done.stdout

    def fork(self, branch, project="s1/p"):
        self.call("branch", "fork", project, branch, "main")

    def siblings(self, count):
        """`count` other Workspaces in the Sandbox, not measured."""
        if count > 0:
            self.fork("others")
        for i in range(count):
            self.call("workspace", "mount", "s1/p", "others", "--sandbox", "box", "--name", f"other{i}")

    def daemons(self):
        """The daemons of this home: the container has one home at a time."""
        found = []
        for path in Path("/proc").glob("[0-9]*/cmdline"):
            try:
                words = path.read_bytes().split(b"\0")
                if any(word.endswith(b"/bin/layerfs-daemon") for word in words[:8]) and b"--config" in words:
                    found.append(int(path.parent.name))
            except OSError:
                pass
        return found

    def usage(self):
        """Memory, threads and Store files or connections of the daemons."""
        out = {"peak_mb": 0.0, "idle_mb": 0.0, "threads": 0, "store_connections": 0}
        time.sleep(2)  # the memory of an idle daemon, not of a busy one
        for pid in self.daemons():
            text = Path(f"/proc/{pid}/status").read_text()
            for key, field in (("VmHWM", "peak_mb"), ("VmRSS", "idle_mb")):
                out[field] = round(out[field] + int(re.search(rf"{key}:\s+(\d+)", text)[1]) / 1024, 2)
            out["threads"] += int(re.search(r"Threads:\s+(\d+)", text)[1])
            for link in Path(f"/proc/{pid}/fd").iterdir():
                try:
                    out["store_connections"] += os.readlink(link).endswith("/store.sqlite")
                except OSError:
                    pass
        if self.args.store == "postgres":
            out["store_connections"] = json.loads(proxy("stats"))["open"]
        return out


def words_of(op, own, state):
    """The words of one call. `state` carries the Workspace's id and head."""
    place = f"box:{own}"
    return {
        "mount": ("workspace", "mount", "s1/p", own, "--sandbox", "box", "--name", own, "--detail", "--json", *WRITEBACK),
        "status": ("workspace", "status", place, "--detail", "--json"),
        "exec": ("workspace", "exec", place, f"echo {state['n']} > out.txt; cat out.txt f1.txt"),
        "status_changed": ("workspace", "status", place, "--detail", "--json"),
        "commit": ("workspace", "commit", place, "-m", "one file", "--detail", "--json"),
        "commit_expected": ("workspace", "commit", place, "-m", "expected", "--expected", state.get("head") or "", "--detail", "--json"),
        "commit_clean": ("workspace", "commit", place, "-m", "nothing", "--detail", "--json"),
        "exec_by_id": ("workspace", "exec", f"box:{state.get('id')}", "cat out.txt"),
        "unmount": ("workspace", "unmount", place),
    }[op]


def answer(op, text, state):
    """What both builds must answer alike: without ids and times."""
    if op.startswith("exec"):
        return text
    if op == "unmount":
        return "ok"
    said = json.loads(text)
    if op == "mount":
        state["id"] = said["id"]
        return [said.get("branch"), said.get("state")]
    if op.startswith("status"):
        return [said.get(key) for key in ("changes", "partial", "branch_moved", "state", "branch", "pending_merge")]
    state["head"] = said["commit"]
    return [said.get("unchanged"), said.get("merged"), said.get("outcome"), said.get("branch")]


# ---- the cases -------------------------------------------------------------
def sequence(home, size, cycles=CYCLES, run=None):
    """One caller. `run(op, words)` answers the text and the numbers of a call."""
    plain = timed(home)
    run = run or plain
    home.siblings(size - 1)
    home.fork("own")
    if home.args.delay:
        proxy(f"delay {home.args.delay}")
    seen, same = {op: [] for op in OPS}, []
    for n in range(cycles + 1):
        state = {"n": n}
        for op in OPS:
            if op == "commit_expected":  # a change for it, not measured
                home.call("workspace", "exec", "box:own", f"echo again {n} > out.txt")
            # the warm-up starts the daemon, which strace would follow for ever
            try:
                text, numbers = (run if n else plain)(op, words_of(op, "own", state))
            except RuntimeError as refused:
                if op != "commit_expected" or NOT_OPENED not in str(refused):
                    raise
                # said in the table; a plain Commit keeps the rest of the cycle alike
                home.call("workspace", "commit", "box:own", "-m", "expected")
                seen[op].append(None)
                continue
            seen[op].append(numbers)
            if op != "commit_expected":
                same.append((op, answer(op, text, state)))
            elif any(answer(op, text, state)[:2]):  # unchanged, or merged
                raise RuntimeError(f"--expected made no plain Commit: {text}")
    if home.args.delay:
        proxy("delay 0")
    same.append(home.call("file", "read", "s1/p", "own", "/out.txt"))
    return seen, same


def timed(home):
    def run(op, words):
        cpu, started = own_cpu_ms(), time.perf_counter()
        text = home.call(*words)
        took = (time.perf_counter() - started) * 1000
        return text, {"ms": took, "cpu_ms": own_cpu_ms() - cpu}
    return run


def case_sequence(home, size):
    seen, same = sequence(home, size)
    numbers = {}
    for op in OPS:
        if None in seen[op]:
            numbers[f"{op} refused"] = seen[op].count(None)
            continue
        numbers[f"{op} ms"] = median(one["ms"] for one in seen[op][1:])
        numbers[f"{op} cpu_ms"] = median(one["cpu_ms"] for one in seen[op][1:])
        numbers[f"{op} first ms"] = seen[op][0]["ms"]
    for unit in ("ms", "cpu_ms"):
        numbers[f"the five calls {unit}"] = sum(numbers[f"{op} {unit}"] for op in FOUR_OPS)
    home.call("workspace", "mount", "s1/p", "own", "--sandbox", "box", "--name", "own")
    return {**numbers, **home.usage()}, same


def case_four(home, size):
    home.siblings(size - 4)
    owns = [f"own{i}" for i in range(4)]
    for own in owns:
        home.fork(own)
    if home.args.delay:
        proxy(f"delay {home.args.delay}")
    gate = threading.Barrier(4)
    calls = [[] for _ in owns]  # of one caller: (cycle, op, start, end)
    same, failed = [[] for _ in owns], []

    def caller(i):
        try:
            for n in range(FOUR_CYCLES + 1):
                state = {"n": n}
                for op in FOUR_OPS:
                    words = words_of(op, owns[i], state)
                    gate.wait(LIMIT)
                    started = time.perf_counter()
                    text = home.call(*words)
                    calls[i].append((n, op, started, time.perf_counter()))
                    same[i].append((op, answer(op, text, state)))
        except BaseException as error:
            failed.append(error)
            gate.abort()

    cpu = own_cpu_ms()
    threads = [threading.Thread(target=caller, args=(i,)) for i in range(4)]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join()
    if failed:
        raise next((e for e in failed if not isinstance(e, threading.BrokenBarrierError)), failed[0])
    cpu = own_cpu_ms() - cpu
    if home.args.delay:
        proxy("delay 0")
    numbers = {}
    for op in FOUR_OPS:
        times = sorted((end - start) * 1000 for one in calls for n, name, start, end in one if name == op and n)
        numbers[f"{op} ms"] = median(times)
        numbers[f"{op} worst ms"] = times[-1]
        walls = []
        for n in range(1, FOUR_CYCLES + 1):
            four = [one for each in calls for one in each if one[0] == n and one[1] == op]
            walls.append((max(one[3] for one in four) - min(one[2] for one in four)) * 1000)
        numbers[f"{op} all four ms"] = median(walls)
    numbers["the five calls, all four done ms"] = sum(numbers[f"{op} all four ms"] for op in FOUR_OPS)
    numbers["cpu_ms of one cycle"] = cpu / (FOUR_CYCLES + 1)
    for own in owns:
        home.call("workspace", "mount", "s1/p", own, "--sandbox", "box", "--name", own)
    return {**numbers, **home.usage()}, same


def case_held(home, size):
    """A mount of Store s2 hangs in the Sandbox, because the daemon of s2 is stopped."""
    home.siblings(size - 1)
    home.fork("own")
    home.call("workspace", "mount", "s1/p", "own", "--sandbox", "box", "--name", "own")
    first = home.daemons()
    home.call("store", "create", "s2", "--machine", "linux-host")
    home.call("project", "init", "s2/p", str(home.root / "data"))
    home.fork("own", "s2/p")
    home.call("workspace", "mount", "s2/p", "own", "--sandbox", "box", "--name", "keeps")
    other = [pid for pid in home.daemons() if pid not in first]
    if len(other) != 1:
        raise RuntimeError(f"expected one daemon of the second Store, found {other}")
    numbers, same = {}, []
    todo = ("exec", "exec", "exec", "status", "commit")
    waited = dict.fromkeys(todo, 0)
    for op in ("exec", "status", "commit"):
        started = time.perf_counter()
        home.call(*words_of(op, "own", {"n": 0}))
        numbers[f"{op} alone ms"] = (time.perf_counter() - started) * 1000
    seen = {}
    for n, op in enumerate(todo, 1):
        state = {"n": n}
        os.kill(other[0], signal.SIGSTOP)
        release = threading.Timer(HOLD, os.kill, (other[0], signal.SIGCONT))
        release.start()
        try:
            mount = subprocess.Popen([home.build, "workspace", "mount", "s2/p", "own", "--sandbox", "box", "--name", "late"],
                                     env=home.environment, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
            time.sleep(0.4)
            if mount.poll() is not None:
                raise RuntimeError("the mount was not held up")
            started = time.perf_counter()
            text = home.call(*words_of(op, "own", state))
            seen.setdefault(op, []).append((time.perf_counter() - started) * 1000)
            waited[op] += not release.is_alive()  # it ended only after the mount went on
        finally:
            release.join()
        said = mount.communicate(timeout=LIMIT)[0]
        if mount.returncode:
            raise RuntimeError(f"the held mount failed: {said}")
        same.append((op, answer(op, text, state)))
        home.call("workspace", "unmount", "box:late")
    for op, values in seen.items():
        numbers[f"{op} while a mount hangs {HOLD:.0f} s ms"] = median(values)
        numbers[f"{op}: waited for the hung mount, of {len(values)}"] = waited[op]
    return numbers, same


TRACED = "trace=openat,connect,sendto,sendmsg,write,writev,recvfrom,recvmsg,read,readv,fsync,fdatasync,execve"


def traced(home):
    """Runs a call under strace and counts what it did."""
    def run(op, words):
        out = home.root / "trace"
        out.write_text("")
        text = home.call(*words, before=("strace", "-f", "-yy", "-qq", "-s", "0", "-o", str(out), "-e", TRACED))
        counts = dict.fromkeys(("workspace records read", "other records read", "Store files opened", "files opened", "programs started",
                                "fsyncs", "daemon connections", "daemon requests", "PostgreSQL connections", "PostgreSQL round trips"), 0)
        last = {}
        for line in out.read_text(errors="replace").splitlines():
            call = re.match(r"\d+\s+(?:<\.\.\. )?(\w+)", line)
            if not call:
                continue
            name = call[1]
            good = " = -1 " not in line
            if name == "openat" and good:
                path = re.search(r'"([^"]*)"', line)
                file = re.search(r"= \d+<([^>]*)>", line)
                path = file[1] if file else path[1] if path else ""
                counts["files opened"] += 1
                if re.search(r"/workspace/[0-9a-f]{16,}\.json$", path):
                    counts["workspace records read"] += "O_DIRECTORY" not in line
                elif path.endswith(".json"):
                    counts["other records read"] += 1
                counts["Store files opened"] += path.endswith("/store.sqlite")
            elif name == "execve":
                counts["programs started"] += good
            elif name in ("fsync", "fdatasync"):
                counts["fsyncs"] += 1
            elif name == "connect" and "sin_port" in line:
                port = re.search(r"sin_port=htons\((\d+)\)", line)[1]
                counts["PostgreSQL connections" if port == "5432" else "daemon connections"] += 1
            elif tcp := re.search(r"<TCP:\[([^\]]*)\]>", line):
                way = "down" if name.startswith(("re",)) else "up"
                if way == "down" and re.search(r"= (0|-1 .*)$", line):
                    continue
                if way == "up" and last.get(tcp[1]) != "up":
                    counts["PostgreSQL round trips" if tcp[1].endswith(":5432") else "daemon requests"] += 1
                last[tcp[1]] = way
        return text, counts
    return run


def case_counts(home, size):
    seen, same = sequence(home, size, cycles=1, run=traced(home))
    return {f"{op}: {name}": n for op in OPS for name, n in (seen[op][1] or {"refused": 1}).items()}, same


def case_pg_trips(home, size):
    def run(op, words):
        before = json.loads(proxy("stats"))
        text = home.call(*words)
        time.sleep(0.15)  # what a call leaves to the daemon still belongs to it
        after = json.loads(proxy("stats"))
        own = {link: n for link, n in after["links"].items() if link not in before["links"]}
        return text, {"own": sum(own.values()), "daemon": after["trips"] - before["trips"] - sum(own.values()),
                      **{key: after[key] - before[key] for key in ("login", "connections", "down_kb")}}
    started = json.loads(proxy("stats"))
    time.sleep(1)
    idle = json.loads(proxy("stats"))["trips"] - started["trips"]
    seen, same = sequence(home, size, cycles=5, run=run)
    names = {"own": "round trips of the call itself", "daemon": "round trips of the daemon meanwhile", "login": "more for logins",
             "connections": "new connections", "down_kb": "KB from PostgreSQL"}
    numbers = {"round trips of an idle second": idle}
    for op in OPS:
        if None in seen[op]:
            numbers[f"{op}: refused"] = seen[op].count(None)
            continue
        for key, name in names.items():
            numbers[f"{op}: {name}"] = round(median(one[key] for one in seen[op][1:]), 1)
    return numbers, same


CASES = {"sequence": case_sequence, "four": case_four, "held": case_held, "counts": case_counts, "pg-trips": case_pg_trips}


# ---- PostgreSQL behind a delay ---------------------------------------------
PROXY = None


def proxy(words):
    with socket.create_connection((PROXY, 9000), timeout=10) as line:
        line.sendall(words.encode() + b"\n")
        return line.makefile().readline().strip()


def serve_proxy(server):
    """5432: to PostgreSQL, delayed. 9000: `delay <ms of a round trip>`, `stats`, `database`."""
    state = {"delay": 0.0, "used": 0}
    stats = {"trips": 0, "login": 0, "connections": 0, "open": 0, "down_kb": 0.0, "links": {}}

    async def pump(reader, writer, way, link):
        queue, loop = asyncio.Queue(), asyncio.get_running_loop()

        async def late():
            while (item := await queue.get()) is not None:
                if (wait := item[0] - loop.time()) > 0:
                    await asyncio.sleep(wait)
                writer.write(item[1])
                await writer.drain()
            writer.close()

        task = asyncio.create_task(late())
        try:
            while data := await reader.read(1 << 18):
                if way == "up" and link["last"] != "up":
                    stats["trips" if link["ready"] else "login"] += 1
                    stats["links"][link["name"]] += link["ready"]
                if way == "down":
                    stats["down_kb"] += len(data) / 1000
                    link["ready"] = link["ready"] or b"Z\0\0\0\5" in data
                link["last"] = way
                queue.put_nowait((loop.time() + state["delay"] / 2000, data))
        except OSError:
            pass
        queue.put_nowait(None)
        await task

    async def client(reader, writer):
        stats["connections"] += 1
        stats["open"] += 1
        try:
            to = await asyncio.open_connection(server, 5432)
            link = {"last": None, "ready": False, "name": str(stats["connections"])}
            stats["links"][link["name"]] = 0
            await asyncio.gather(pump(reader, to[1], "up", link), pump(to[0], writer, "down", link), return_exceptions=True)
        finally:
            stats["open"] -= 1

    async def control(reader, writer):
        words = (await reader.readline()).decode().split()
        if words[0] == "delay":
            state["delay"] = float(words[1])
            said = "ok"
        elif words[0] == "database":  # run_in_docker.sh made bench_0, bench_1, ...
            said = f"bench_{state['used']}"
            state["used"] += 1
        else:
            said = json.dumps(stats)
        writer.write(said.encode() + b"\n")
        await writer.drain()
        writer.close()

    async def main():
        servers = [await asyncio.start_server(client, "0.0.0.0", 5432), await asyncio.start_server(control, "0.0.0.0", 9000)]
        await asyncio.gather(*(one.serve_forever() for one in servers))

    asyncio.run(main())


# ---- the table -------------------------------------------------------------
def table(title, builds, runs):
    base = builds[0][0]
    print(f"\n### {title}\n")
    print("| | " + " | ".join(label for label, _ in builds) + " | each round, " + " / ".join(label for label, _ in builds) + " |")
    print("| --- |" + " ---: |" * len(builds) + " --- |")
    for key in dict.fromkeys(key for label, _ in builds for key in runs[label][0]):
        values = {label: [round(run.get(key, 0), 2) for run in runs[label]] for label, _ in builds}
        if not any(any(v) for v in values.values()):
            continue
        middle = {label: median(v) for label, v in values.items()}
        cells = []
        for label, _ in builds:
            text = f"{middle[label]:g}"
            if label != base and middle[base]:
                text += f" ({(middle[label] / middle[base] - 1) * 100:+.0f}%)"
            cells.append(text)
        rounds = "; ".join(" / ".join(f"{values[label][i]:g}" for label, _ in builds) for i in range(len(values[base])))
        print(f"| {key} | " + " | ".join(cells) + f" | {rounds} |")


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--case", required=True, choices=[*CASES, "proxy"])
    parser.add_argument("--sizes", default="4,16")
    parser.add_argument("--store", default="sqlite", choices=["sqlite", "postgres"])
    parser.add_argument("--delay", type=float, default=0, help="ms added to each PostgreSQL round trip")
    parser.add_argument("--proxy", default="", help="the address of `--case proxy`")
    parser.add_argument("--writeback", action="store_true", help="mount the measured Workspace with --writeback")
    parser.add_argument("--no-times", action="store_true", help="for a busy machine: leave every time out, keep CPU, memory and counts")
    parser.add_argument("--tmp", default="/tmp")
    parser.add_argument("--out", default="", help="a new file for every number, as JSON")
    parser.add_argument("builds", nargs="+", metavar="LABEL=LAYERFS")
    args = parser.parse_args()
    if args.case == "proxy":
        return serve_proxy(args.builds[0])
    global PROXY
    PROXY = args.proxy
    WRITEBACK.extend(["--writeback"] * args.writeback)
    if (args.store == "postgres") != bool(args.proxy) or (args.case == "pg-trips" and not args.proxy):
        parser.error("PostgreSQL needs --store postgres and --proxy, and SQLite neither")
    if args.out and Path(args.out).exists():
        parser.error(f"{args.out} is there: a run never replaces another")
    builds = [tuple(one.split("=", 1)) for one in args.builds]
    if len({label for label, _ in builds}) != len(builds):
        parser.error("two builds have one label")
    versions = {}
    for label, path in builds:
        said = json.loads(subprocess.run([path, "--version", "--json"], check=True, capture_output=True, text=True).stdout)
        versions[label] = said["commit"]
    rounds = 1 if args.case in ("counts", "pg-trips") else ROUNDS
    result = {"times": "NOT RUN: the machine was busy" if args.no_times else "measured", "case": args.case, "writeback": args.writeback, "store": args.store, "delay_ms": args.delay, "commits": versions,
              "cpus": sorted(os.sched_getaffinity(0)), "sizes": {}}
    began = time.monotonic()
    for size in (int(n) for n in args.sizes.split(",")):
        runs, loads, same = {label: [] for label, _ in builds}, [], None
        for n in range(rounds):
            for label, path in builds if n % 2 == 0 else builds[::-1]:
                with Home(path, args) as home:
                    with Load() as load:
                        numbers, answers = CASES[args.case](home, size)
                if args.no_times:
                    numbers = {key: n for key, n in numbers.items() if not key.endswith(" ms")}
                runs[label].append(numbers)
                loads.append({"round": n, "build": label, **load.seen})
                answers = json.loads(json.dumps(answers))
                if same is None:
                    same = answers
                if answers != same:
                    differ = [(a, b) for a, b in zip(same, answers) if a != b][:3]
                    sys.exit(f"stopped: {label} answers differently from {builds[0][0]}: {differ}")
        result["sizes"][size] = {"runs": runs, "load": loads}
        table(f"{args.case}, {args.store}{f' +{args.delay:g} ms' if args.delay else ''}, {size} Workspaces", builds, runs)
        others = [one["cores_used_by_others"] for one in loads]
        print(f"\nSame answers. Cores used by other work: median {median(others):g}, most {max(others):g}; "
              f"load average {min(one['load_before'] for one in loads):g} to {max(one['load_after'] for one in loads):g}.", flush=True)
    result["took_s"] = round(time.monotonic() - began)
    if args.out:
        Path(args.out).write_text(json.dumps(result, indent=1) + "\n")
    if args.no_times:
        print("\nTimes: NOT RUN, the machine was busy.")
    print(f"\nTook {result['took_s']} s. " + ", ".join(f"{label} is {commit}" for label, commit in versions.items()))


if __name__ == "__main__":
    main()
