#!/usr/bin/env python3
"""Lane contention on a PostgreSQL Store: Commits beside another home that keeps taking the lane.

    python3 perf/layerfs-project-471/lane_contention.py <main's layerfs> <the change's layerfs> [<main's Commit> <the change's Commit>]

A copy of perf/example/read_small_files.py; THE CASE and what a Store on a
server needs are new. Two homes, each with a Workspace of its own on its own
Branch, Commit a new file of 256 KiB of their own a round, both at a time,
each in the Workspace's folder (so the two never write one digest row).
Beside them (not in `opposite`) a third home keeps taking the Store's lane
on a project of its own in the same Store: a `file write`, a
`branch publish` and four `branch fork`s, again and again. In `opposite`
there is no such home, and the two daemons take turns: no Commit meets
another on the lane. `time_ms` is the sum of the rounds. One round of each
runs first and is not measured.

Besides the example's numbers it keeps the p50 and p95 ms of the Commits'
calls and the p95 of the holder's, and asks PostgreSQL after every round
trip which sessions wait for the lane (for its row, or for the Store's
advisory key that a holder of the row keeps exclusive and a Commit takes
shared): `commit_lane_waits` and `holder_lane_waits` count them, one to each
stretch of a session's waiting.

Give it two release builds, each with its layerfs-daemon beside it, the
address and login of a throwaway PostgreSQL server in LAYERFS_PERF_PG_URL
(postgresql://user:password@host:port/postgres; a new database is made for
every run) and `psql` on the PATH. It uses throwaway LayerFS homes, prints
the table for the pull request and writes result.json next to itself. With
the same build twice it shows the noise of this machine and writes nothing.
The mount is FUSE on Linux and NFS on a Mac.
"""
import contextlib, ctypes, hashlib, json, os, platform, re, shutil, signal, subprocess, sys, tempfile, threading, time
from pathlib import Path
from statistics import median
from urllib.parse import unquote, urlsplit

# ---- THE CASE -------------------------------------------------------------
CASE = "lane_contention"
GOAL = "time_ms"  # time_ms, cpu_ms, peak_memory_mb, idle_memory_mb or disk_kb
SIZES = {"small": 3, "large": 30, "opposite": 10}
ITEM = "commit"  # what SIZES counts: one Commit on each of two daemons, a round
FILE_BYTES = 256 * 1024  # above the small-file threshold, so a Commit records a digest too
HOLDER_PAUSE = 0.01  # seconds between two calls of the home that holds the lane


def setup(data):
    """Not measured: the files the project starts with."""
    (data / "seed.txt").write_text("seed\n")


def content(*seed):
    """The file of one Commit: bytes that belong to `seed` alone, made the same every time."""
    return hashlib.shake_256(repr(seed).encode()).digest(FILE_BYTES)


def commit(home, body, round_):
    """Measured: one Commit of a new file in the Workspace's own folder, through the mount. Returns its wall ms."""
    (home.root / "mount" / home.name / f"f{round_}.bin").write_bytes(body)
    answer, ms = home("workspace", "commit", f"host:{home.name}", "-m", f"round {round_}", "--json")
    home.measured_head = json.loads(answer).get("commit")
    if not home.measured_head:
        raise RuntimeError(f"the Commit of round {round_} published nothing: {answer[:200]}")
    return ms


def hold(home, round_, taken):
    """Measured: one turn of the third home at the lane, `HOLDER_PAUSE` between
    two calls; `taken` gets each call's wall ms."""
    project = f"{STORE}/{OTHER}"
    _, ms = home("file", "write", project, "h", f"/held-{round_}.txt", "-m", f"held {round_}", stdin=f"held {round_}\n")
    taken.append(ms)
    time.sleep(HOLDER_PAUSE)
    taken.append(home("branch", "publish", project, "h")[1])
    for fork in range(4):
        time.sleep(HOLDER_PAUSE)
        taken.append(home("branch", "fork", project, f"held-{round_}-{fork}")[1])


# ---- Measuring: the example's, grown for a Store on a server -----------------
PAIRS = 3
LIMIT = 300  # seconds for the whole script; over it, make SIZES smaller
HERE = Path(__file__).resolve().parent
MAC = sys.platform == "darwin"
STORE, PROJECT, OTHER = "t", "p", "q"
WORKSPACES = ("w0", "w1")
HOLDER = "layerfs-perf-lane-holder"  # the application_name of the holder's Store: its sessions from the daemons'
HOST = "macos-host" if MAC else "linux-host"
# A session waits for the lane when it waits for a lock and either holds a tuple lock on the lane row and no other
# (waiting for the row, or for what the row's holder goes on to take: the Store's advisory key, the barrier), or waits
# for that advisory key, which a Commit takes shared and a holder of the row exclusive.
LANE_WAITS = """
SELECT a.pid, coalesce(a.application_name, ''), (extract(epoch from clock_timestamp())*1000)::bigint
FROM pg_stat_activity a
WHERE a.datname = current_database() AND a.pid <> pg_backend_pid() AND a.wait_event_type = 'Lock'
  AND ((SELECT count(*) FROM pg_locks t WHERE t.pid = a.pid AND t.locktype = 'tuple') = 1
       AND EXISTS (SELECT 1 FROM pg_locks l WHERE l.pid = a.pid AND l.locktype = 'tuple'
                   AND l.relation = '{schema}.store_lane'::regclass)
       OR EXISTS (SELECT 1 FROM pg_locks l WHERE l.pid = a.pid AND l.locktype = 'advisory' AND NOT l.granted
                  AND l.objsubid = 2 AND l.classid = {key_class} AND l.objid = {key}))
UNION ALL SELECT 0, 'end', 0;
"""
SERVER, DATABASE = None, None
SERIAL = iter(range(10_000))
if not MAC:
    # The daemons and host workers of the homes outlive their calls. As a child subreaper this process adopts them, so
    # a run can tell its own from every other LayerFS process of this computer and stop them.
    libc = ctypes.CDLL(None, use_errno=True)
    libc.prctl.argtypes = [ctypes.c_int, ctypes.c_ulong, ctypes.c_ulong, ctypes.c_ulong, ctypes.c_ulong]
    libc.prctl(36, 1, 0, 0, 0)  # PR_SET_CHILD_SUBREAPER


class Refused(Exception):
    pass


def redact(text):
    """No address, login or folder of this computer in what is printed."""
    for secret in (SERVER.password, SERVER.host, f"{SERVER.user}@"):
        if secret:
            text = text.replace(secret, "<server>")
    return re.sub(r"\S*/lfs-[^/\s]*", "<home>", text)


def output(*command, environment=None):
    """One command's stdout; a refusal names nothing of this computer."""
    try:
        return subprocess.run(command, check=True, text=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                              timeout=LIMIT, env=environment).stdout
    except subprocess.CalledProcessError as error:
        raise Refused(redact(error.stderr.strip()[-400:])) from None


def percentile(values, fraction):
    """The value at `fraction` of `values` (nearest rank), None when there are none."""
    if not values:
        return None
    ordered = sorted(values)
    return ordered[min(len(ordered) - 1, int(round(fraction * (len(ordered) - 1))))]


def together(*calls):
    """Runs calls that need nothing from each other at once; the first failure is raised."""
    failures = []

    def run(call):
        try:
            call()
        except BaseException as error:
            failures.append(error)

    threads = [threading.Thread(target=run, args=(call,)) for call in calls]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join()
    if failures:
        raise failures[0]


class Server:
    """The throwaway PostgreSQL server LAYERFS_PERF_PG_URL names, reached through psql."""

    def __init__(self):
        url = urlsplit(os.environ.get("LAYERFS_PERF_PG_URL", ""))
        self.user, self.password = unquote(url.username or ""), unquote(url.password or "")
        if not url.hostname or not self.user or not shutil.which("psql"):
            sys.exit(__doc__ + "\nSet LAYERFS_PERF_PG_URL: the address and login of a throwaway PostgreSQL server, "
                                "postgresql://user:password@host:port/postgres, with psql on the PATH.")
        self.host, self.port, self.query = url.hostname, url.port or 5432, url.query
        self.admin = url.path.strip("/") or "postgres"
        self.environment = {**os.environ, "PGPASSWORD": self.password} if self.password else None

    def url(self, database, extra=""):
        """The server's address of a database: what `store connect` takes, no login in it."""
        host = f"[{self.host}]" if ":" in self.host else self.host
        query = "&".join(part for part in (self.query, extra) if part)
        return f"postgresql://{host}:{self.port}/{database}" + f"?{query}" * bool(query)

    def psql(self, database, *options):
        """A psql command on one of the server's databases, signed in as the URL's user."""
        return ["psql", "-U", self.user, "-X", self.url(database), *options]

    def sql(self, database, statement):
        """The lines one statement answers, through a psql of its own."""
        options = ("-A", "-t", "-q", "-v", "ON_ERROR_STOP=1", "-c", statement)
        return output(*self.psql(database, *options), environment=self.environment).splitlines()

    def connect(self, home, application=""):
        """Connects a home to the Store on the database of this run."""
        extra = f"application_name={application}" if application else ""
        home("store", "connect", STORE, self.url(DATABASE, extra), "--user", self.user,
             *(["--password-stdin"] if self.password else []), stdin=self.password + "\n" if self.password else None)

    def round_trip(self):
        """The median ms of one statement's round trips through one psql session left open."""
        options = ("-A", "-t", "-q", "-v", "ON_ERROR_STOP=1")
        process = subprocess.Popen(self.psql(self.admin, *options), stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                   stderr=subprocess.DEVNULL, text=True, bufsize=1, env=self.environment)
        trips = []
        for _ in range(30):
            began = time.perf_counter()
            process.stdin.write("SELECT 'end';\n")
            process.stdin.flush()
            process.stdout.readline()
            trips.append((time.perf_counter() - began) * 1000)
        process.stdin.close()
        process.wait()
        return round(median(trips[10:]), 1)


def disk_kb():
    """The Store, as PostgreSQL keeps it."""
    return int(SERVER.sql(DATABASE, "SELECT pg_database_size(current_database())")[0]) / 1000


def store_key(schema):
    """The second half of the Store's advisory key, as `session/profile.rs` derives it: FNV-1a of the schema name."""
    key = 0x811C9DC5
    for byte in schema.encode():
        key = ((key ^ byte) * 0x01000193) & 0xFFFFFFFF
    return key


class Sampler:
    """PostgreSQL's own view of the Store, every round trip: through one psql
    session left open, which sessions wait for the lane."""

    def __init__(self, schema):
        options = ("-A", "-t", "-q", "-F", "|", "-v", "ON_ERROR_STOP=1")
        self.process = subprocess.Popen(SERVER.psql(DATABASE, *options), stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                        stderr=subprocess.PIPE, text=True, bufsize=1, env=SERVER.environment)
        self.statement = LANE_WAITS.format(schema=schema, key_class=0x4C46534C, key=store_key(schema))
        self.samples, self.problem = [], None
        self.ended = threading.Event()
        self.thread = threading.Thread(target=self.watch, daemon=True)

    def watch(self):
        try:
            while not self.ended.is_set():
                self.process.stdin.write(self.statement)
                self.process.stdin.flush()
                rows, ended = [], False
                for line in self.process.stdout:
                    pid, name, ms = line.rstrip("\n").split("|")
                    if pid == "0":
                        ended = True
                        break
                    rows.append((int(ms), int(pid), name))
                if not ended:
                    raise OSError("the sampler's psql session ended")
                self.samples += rows
        except (OSError, ValueError) as error:
            self.problem = redact(f"{type(error).__name__}: {error}")
        finally:
            with contextlib.suppress(OSError):
                self.process.stdin.close()  # psql ends at EOF, after it answered the statement in hand

    def close(self):
        self.ended.set()
        try:
            self.thread.join(timeout=30)
            self.process.wait(timeout=30)
        except subprocess.TimeoutExpired:
            self.process.kill()
            self.problem = self.problem or "the sampler's psql session did not end"
            self.thread.join()
            self.process.wait()
        error = self.process.stderr.read()
        if error.strip() and not self.problem:
            self.problem = redact(error.strip()[-400:])


def lane_waits(samples, holder):
    """Waits for the lane the sampler saw on one side: for each session, each
    stretch of samples with no gap over 100 ms is one wait."""
    seen, waits = {}, 0
    for ms, pid, name in samples:
        if (name == HOLDER) != holder:
            continue
        if pid not in seen or ms - seen[pid] > 100:
            waits += 1
        seen[pid] = ms
    return waits


def daemons(home):
    """This home's daemons; never another home's."""
    if MAC:
        lines = output("ps", "-axo", "pid=,command=").splitlines()
        found = [line.split(None, 1) for line in lines]
    else:
        found = []
        for process in Path("/proc").glob("[0-9]*"):
            try:
                found.append((process.name, (process / "cmdline").read_text().replace("\0", " ")))
            except OSError:
                pass  # it ended meanwhile
    return [int(pid) for pid, command in found if "layerfs-daemon" in command and str(home) in command]


def adopted():
    """The LayerFS processes this one adopted: daemons, and host workers
    (whose command line names no home). An empty list elsewhere than Linux."""
    found = []
    if not MAC:
        # A process may exit before glob can stat a child. Open both
        # files inside the same disappearing-process guard.
        for process in Path("/proc").glob("[0-9]*"):
            try:
                status = (process / "status").read_text()
                words = (process / "cmdline").read_bytes().split(b"\0")
            except OSError:
                continue  # it ended meanwhile
            layerfs = words[:2] == [b"/proc/self/exe", b"worker"] or words[:1] and words[0].endswith(b"layerfs-daemon")
            if layerfs and f"PPid:\t{os.getpid()}\n" in status:
                found.append(int(process.name))
    return found


def stop_pids(pids):
    """Ends each of the processes `pids()` answers, TERM then KILL, waiting bounded until none is left."""
    for sent in (signal.SIGTERM, signal.SIGKILL):
        for pid in pids():
            with contextlib.suppress(ProcessLookupError):
                os.kill(pid, sent)
        for _ in range(100):  # five seconds
            if not pids():
                return
            time.sleep(0.05)


def end(home):
    """Ends what the home keeps running after its last call: its daemon (it
    outlives its last mount) and its host worker. Elsewhere than Linux the
    worker is asked through the machine, which a home that mounted refuses."""
    mine = adopted()
    stop_pids(lambda: daemons(home.home))
    stop_pids(adopted)
    if MAC:
        home("machine", "stop", HOST, check=False)
    for pid in mine:
        with contextlib.suppress(ChildProcessError):
            os.waitpid(pid, os.WNOHANG)
        # A worker a signal ended leaves the folder it kept in the temp dir.
        for path in Path(tempfile.gettempdir()).glob(f"layerfs-store-v2-{pid}-*"):
            shutil.rmtree(path, ignore_errors=True)


def usage(home):
    """CPU ms so far, and memory now and at its highest in MB, of a home's daemons."""
    cpu = now = peak = 0
    for pid in daemons(home):
        if MAC:
            minutes, seconds = output("ps", "-o", "time=", "-p", str(pid)).strip().rsplit(":", 1)
            cpu += (int(minutes) * 60 + float(seconds)) * 1000
            text = output("footprint", "-f", "bytes", "-p", str(pid))
            now += int(re.search(r"phys_footprint: (\d+)", text)[1]) / 1e6
            peak += int(re.search(r"phys_footprint_peak: (\d+)", text)[1]) / 1e6
        else:
            try:
                fields = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
                text = Path(f"/proc/{pid}/status").read_text()
            except OSError:
                continue  # it ended meanwhile
            cpu += (int(fields[11]) + int(fields[12])) * 1000 / os.sysconf("SC_CLK_TCK")
            now += int(re.search(r"VmRSS:\s+(\d+)", text)[1]) / 1e3
            peak += int(re.search(r"VmHWM:\s+(\d+)", text)[1]) / 1e3
    return cpu, now, peak


def saved(folder):
    """Every saved file: its name, mode and content."""
    tree = hashlib.sha256()
    for path in sorted(folder.rglob("*")):
        body = os.readlink(path).encode() if path.is_symlink() else path.read_bytes() if path.is_file() else b""
        tree.update(repr((str(path.relative_to(folder)), path.lstat().st_mode, len(body))).encode() + body)
    return tree.hexdigest()


def difference(home):
    """perf/counts.py's after minus before, of a home's daemons."""
    return json.loads(output(sys.executable, str(HERE.parent / "counts.py"),
                             *[str(home.root / f"{name}.log") for name in ("before", "after")]))


def added(rows):
    """The counts of two homes, added; the counts by type too."""
    total = {}
    for row in rows:
        for key, value in row.items():
            if isinstance(value, dict):
                total[key] = {name: total.get(key, {}).get(name, 0) + number for name, number in value.items()}
            else:
                total[key] = round(total.get(key, 0) + value, 1)
    return total


class Home:
    """A throwaway LayerFS home; `home(...)` is one call of the build measured,
    answering its stdout and its wall ms."""

    def __init__(self, build):
        self.build, self.name, self.mounted = Path(build).resolve(), None, False
        self.measured_head = None
        self.root = Path(tempfile.mkdtemp(prefix="lfs-", dir=tempfile.gettempdir())).resolve()
        self.home = self.root / "home"
        self.home.mkdir()
        self.environment = {**os.environ, "LAYERFS_ROOT": str(self.home), "LAYERFS_CALLER": "user_bench"}

    def __call__(self, *words, stdin=None, check=True):
        began = time.perf_counter()
        try:
            done = subprocess.run([str(self.build), *words], env=self.environment, input=stdin, text=True,
                                  capture_output=True, timeout=LIMIT)
        except subprocess.TimeoutExpired:
            raise Refused(f"layerfs {' '.join(words[:3])} did not answer in {LIMIT} s") from None
        if check and done.returncode:
            refused = f"layerfs {' '.join(words[:3])}: exit {done.returncode}: {done.stderr.strip()[-300:]}"
            raise Refused(redact(refused))
        return done.stdout, (time.perf_counter() - began) * 1000

    def snapshot(self, name):
        """A Commit that makes the daemon write its counts, then the log (perf/counts.py reads both)."""
        self("workspace", "commit", f"host:{self.name}", "-m", "counts", "--detail")
        (self.root / f"{name}.log").write_text(self("sandbox", "log", "host", "--store", STORE)[0])

    def tree(self):
        """Verify the last measured Commit independently of the overlay and the later counts Commit."""
        exported = self.root / "export"
        self("project", "export", f"{STORE}/{PROJECT}", str(exported),
             "--branch", self.name, "--at", self.measured_head)
        digest = saved(exported)
        if digest != saved(self.root / "mount"):
            raise Refused(f"{self.name}: the measured Commit differs from the mounted tree")
        return digest


def measure(build, size, beside):
    """One run of the case on `build`: `size` rounds on each of two daemons,
    beside the lane holder unless not `beside`."""
    global DATABASE
    DATABASE = f"lfs_perf_{os.getpid()}_{next(SERIAL):04d}"
    SERVER.sql("postgres", f"CREATE DATABASE {DATABASE}")
    first, second = Home(build), Home(build)
    committers, holder = (first, second), Home(build) if beside else None
    homes = committers + ((holder,) if holder else ())
    sampler = None

    def start(home):
        """The project the home imports, into the Store."""
        (home.root / "data").mkdir()
        setup(home.root / "data")
        home("project", "init", f"{STORE}/{PROJECT if home is first else OTHER}", str(home.root / "data"))

    def mount(home, name):
        home.name = name
        home("store", "attach", STORE, "--machine", HOST)
        home("branch", "fork", f"{STORE}/{PROJECT}", name)
        (home.root / "mount").mkdir()
        mount = str(home.root / "mount")
        # A lost reply can leave a live mount. Require cleanup before deleting the folder.
        home.mounted = True
        home("workspace", "mount", f"{STORE}/{PROJECT}", name, "--host", "--name", name, "--path", mount)
        (home.root / "mount" / name).mkdir()  # the warm-up Commit below saves it

    try:
        for home in homes:
            home("home", "init")
        SERVER.connect(first)  # it makes the Store: a second connect of a new database would race it
        if holder:
            def other():
                SERVER.connect(holder, HOLDER)
                start(holder)
            together(lambda: start(first), other)
        else:
            start(first)
        SERVER.connect(second)  # a first connect records the projects the Store holds
        schemas = SERVER.sql(DATABASE, "SELECT n.nspname FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace "
                                        "WHERE c.relname = 'store_lane'")
        if len(schemas) != 1:
            raise Refused(f"the Store's schema was not found once: {schemas}")
        together(*[lambda home=home, name=name: mount(home, name) for home, name in zip(committers, WORKSPACES)])
        warm = [lambda home=home: commit(home, content(home.name, "warm"), -1) for home in committers]
        if holder:
            holder("branch", "fork", f"{STORE}/{OTHER}", "h")
            # Not measured: every worker started, every connection open and every statement prepared.
            together(lambda: hold(holder, 0, []), *warm)
        for call in warm if not holder else []:
            call()
        together(*[lambda home=home: home.snapshot("before") for home in committers])
        before = [usage(home.home) for home in committers]
        disk = disk_kb()
        times, taken, failures, stop, barrier = [[], []], [], [], threading.Event(), threading.Barrier(2)
        turn = threading.Lock()  # without the holder: one Commit at a time

        def rounds(home, times):
            try:
                for round_ in range(size):
                    body = content(home.name, round_)  # made between rounds, outside every timer
                    barrier.wait()
                    began = time.perf_counter()
                    with turn if not beside else contextlib.nullcontext():
                        ms = commit(home, body, round_)
                    times.append((began, time.perf_counter(), ms))
                    barrier.wait()
            except BaseException as error:  # a thread that stops must free the other
                failures.append(error)
                barrier.abort()

        def holding():
            try:
                round_ = 1
                while not stop.is_set():
                    hold(holder, round_, taken)
                    round_ += 1
            except BaseException as error:
                failures.append(error)

        sampler = Sampler(schemas[0])
        sampler.thread.start()
        threads = [threading.Thread(target=rounds, args=(home, times[at])) for at, home in enumerate(committers)]
        if holder:
            threads.append(threading.Thread(target=holding))
        for thread in threads:
            thread.start()
        for thread in threads[:2]:
            thread.join()
        stop.set()
        for thread in threads[2:]:
            thread.join()
        sampler.close()
        if failures:
            raise failures[0]
        if sampler.problem:
            raise Refused(f"the sampler stopped: {sampler.problem}")
        after = [usage(home.home) for home in committers]
        together(*[lambda home=home: home.snapshot("after") for home in committers])
        wall = [ms for home in times for _, _, ms in home]
        return {
            "same": [home.tree() for home in committers],
            "time_ms": sum((max(ended for _, ended, _ in one) - min(began for began, _, _ in one)) * 1000
                           for one in zip(*times)),
            "cpu_ms": sum(use[0] for use in after) - sum(use[0] for use in before),
            "peak_memory_mb": sum(use[2] for use in after),
            "idle_memory_mb": sum(use[1] for use in after),
            "disk_kb": disk_kb() - disk,
            "commit_p50_ms": percentile(wall, 0.5),
            "commit_p95_ms": percentile(wall, 0.95),
            "holder_p95_ms": percentile(taken, 0.95) if holder else None,
            "counts": {
                **added([difference(home) for home in committers]),
                "commit_lane_waits": lane_waits(sampler.samples, holder=False),
                "holder_lane_waits": lane_waits(sampler.samples, holder=True),
                "holder_calls": len(taken),
            },
        }
    finally:
        if sampler:
            sampler.close()
        for home in committers:
            if home.mounted:
                try:
                    home("workspace", "unmount", f"host:{home.name}")
                    if os.path.ismount(home.root / "mount"):
                        raise Refused("the Workspace is still mounted")
                    home.mounted = False
                except Refused as error:
                    print(f"could not unmount the Workspace of {home.root}: {error}; "
                          f"unmount it, then delete {home.root}", file=sys.stderr)
        for home in homes:
            end(home)
        try:
            SERVER.sql("postgres", f"DROP DATABASE IF EXISTS {DATABASE} WITH (FORCE)")
        except Refused as error:
            print(f"could not drop the run's database: {error}", file=sys.stderr)
        for home in homes:
            if not home.mounted:
                for _ in range(30):  # a worker still ending writes its closing line first
                    shutil.rmtree(home.root, ignore_errors=True)
                    if not home.root.exists():
                        break
                    time.sleep(0.1)
        if any(home.mounted for home in committers) and sys.exc_info()[0] is None:
            raise Refused("Workspace unmount failed; stopping before the next run")


def cell(key, main, change):
    if main is None or change is None:
        return "–"
    percent = f" ({(change - main) / main * 100:+.0f}%)" if main else ""
    text = f"{main:,} → {change:,}{percent}"
    return f"**{text}**" if key == GOAL else text


def table(head, rows):
    print("| " + " | ".join(head) + " |\n| --- |" + " ---: |" * (len(head) - 1))
    for row in rows:
        print("| " + " | ".join(row) + " |")
    print()


def rounded(value):
    return None if value is None else round(value, 1) + 0.0


def main(words):
    global SERVER
    if len(words) not in (2, 4):
        sys.exit(__doc__)
    SERVER = Server()
    builds = [Path(build).resolve() for build in words[:2]]
    busy = os.getloadavg()[0] > os.cpu_count() / 2
    result, began = {}, time.monotonic()
    for name, size in SIZES.items():
        runs = [[], []]
        for pair in range(PAIRS):
            for arm in (0, 1) if pair % 2 == 0 else (1, 0):  # take turns going first
                if time.monotonic() - began > LIMIT:
                    sys.exit(f"stopped: over {LIMIT} seconds; make SIZES smaller")
                runs[arm].append(measure(builds[arm], size, beside=name != "opposite"))
                print(f"  {name}: pair {pair + 1} of {PAIRS}, arm {arm}: {runs[arm][-1]['time_ms']:.0f} ms",
                      file=sys.stderr, flush=True)
                if runs[arm][-1]["same"] != runs[0][0]["same"]:
                    sys.exit(f"stopped: {name} gives different results; a speedup must not change them")
        numbers = [key for key in runs[0][0] if key not in ("counts", "same")]
        pairs = {key: [[rounded(a[key]), rounded(b[key])] for a, b in zip(*runs)] for key in numbers}
        first = [arm[0]["counts"] for arm in runs]
        result[name] = {
            f"{ITEM}_rounds": size,
            **{key: [median([pair[arm] for pair in pairs[key]]) if pairs[key][0][arm] is not None else None
                       for arm in (0, 1)] for key in numbers},
            "pairs": pairs,
            "wait_pairs": {key: [[a["counts"][key], b["counts"][key]] for a, b in zip(*runs)]
                           for key in ("commit_lane_waits", "holder_lane_waits", "holder_calls")},
            "counts": {key: [counts.get(key) for counts in first] for key in {**first[0], **first[1]}},
        }

    names = {"time_ms": "Time, ms", "cpu_ms": "Daemon CPU, ms", "peak_memory_mb": "Peak memory, MB",
             "idle_memory_mb": "Idle memory, MB", "disk_kb": "Disk added, KB", "commit_p50_ms": "Commit p50, ms",
             "commit_p95_ms": "Commit p95, ms", "holder_p95_ms": "Holder p95, ms"}
    order = ["large", "small", "opposite"]
    table([CASE] + [names[key] for key in numbers],
          [[f"{name}: {SIZES[name]:,} rounds, {2 * SIZES[name]:,} Commits"]
           + [cell(key, *result[name][key]) for key in numbers] for name in order])
    kept = [key for key in result["large"]["counts"] if key != "kernel_requests_by_type"
            and any(value for name in order for value in result[name]["counts"][key] or [])]
    table(["Count", "Small", "Large", "Opposite"],
          [[key] + [" → ".join("–" if value is None else f"{value:,}" for value in result[name]["counts"][key])
                    for name in ("small", "large", "opposite")] for key in kept])
    print(f"Same results on both builds. Took {time.monotonic() - began:.0f} s.")
    if busy:
        print("The machine was busy: say so in the pull request.")
    if builds[0] == builds[1]:
        print("The same build twice: these differences are noise. result.json is not written.")
        return

    path = HERE / "result.json"
    whole = json.loads(path.read_text()) if path.exists() else {"cases": {}}
    whole["main"], whole["change"] = words[2:] or [
        json.loads(output(str(build), "--version", "--json"))["commit"] for build in builds]
    whole["cases"].setdefault(CASE, {})["nfs" if MAC else "fuse"] = {
        "goal": GOAL,
        "env": {"os": platform.platform(terse=True), "cpu": f"{platform.machine()}, {os.cpu_count()} cores",
                "store": "postgresql", "round_trip_ms": SERVER.round_trip(),
                "warnings": ["the machine was busy"] if busy else []},
        **result,
    }
    text = json.dumps(whole, indent=2) + "\n"
    if any(secret and secret in text for secret in (SERVER.host, SERVER.password, tempfile.gettempdir())):
        sys.exit("stopped: result.json would name this computer")
    path.write_text(text)


if __name__ == "__main__":
    main(sys.argv[1:])
