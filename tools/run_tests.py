#!/usr/bin/env python3
"""Build and run one tier of the tests (docs/develop/test-speed.md).

  run_tests.py quick     after each edit: the tests of the parts you changed, and a
                         few basic checks of the whole product
  run_tests.py default   once before a merge: everything but the load tests
  run_tests.py load      the load tests, before a release or when asked

A whole default or load run is two commands: this one, and the same with `--mount`.
With Docker, tools/test_container.py runs both, and sets up all that is asked for below.

`quick` finds the changed files with git: everything that differs from where this
tree left `origin/main`, new files too (inside LayerFS that is the last sync from
upstream). `--changed FILE` names them instead, one path a line, `-` for stdin:

  layerfs commit diff <project> <branch> --from main --json | jq -r '.items[].path' \\
    | tools/run_tests.py quick --changed -

Every test is its own process, stopped after 120 s and never tried again. How many run at
once comes from the CPUs and the free memory here, a container's limits included, and is
printed with the reason; `--jobs N` overrides it. A run ends as

  PASS        (exit 0) every required test ran and passed
  FAIL        (exit 1) a test failed, crashed or was stopped, or the build failed
  INCOMPLETE  (exit 2) none failed, but a required test did not run

A test that says NOT_RUN or SKIPPED did not run. It was required unless its reason is
one of `OUTSIDE` below: what no test container has, such as a bucket or a Mac. Either
way the end of the run lists it, and the tests that were not compiled here. A test program
that the build left out, and a test in the source that its program does not have, are
required too, unless a `cfg` says what is missing here.

Long tests: one that repeats a check at many steps, sizes or seeds takes a fixed list
of them, the same in every run, and the end of the run says how many were left out.
`--all-steps` takes every one, for whoever wants it; no merge asks for it.

Faults: `default --fault` runs the tests that need a fault switch in the product (cargo
features no shipped build has), and only those, from a build of their own in the
folder `fault` of the target. With `--changed` it runs them only if the change reaches
them.

PostgreSQL: set LAYERFS_TEST_POSTGRES_URL with DBNAME where the database goes, for
example `host=172.17.0.7 user=postgres dbname=DBNAME sslmode=disable`. Each worker
takes its own database, `lfs_test_0` to `lfs_test_<jobs - 1>`, made beforehand and
made anew after a run that was stopped: a killed test leaves its Store there. Use
a throwaway server with `max_wal_size=128MB` (its log grows to 1 GB otherwise),
300 connections, `pg_stat_statements` preloaded, and the
extensions `amcheck`, `pgstattuple` and `pg_stat_statements` in `template1`. Its
`pg_hba.conf` lets `postgres` in without a password and checks everyone else's
(`host all postgres all trust`, then `host all all all scram-sha-256`): some tests
need the one, some the other.

Mounts: `--mount` runs the tests of the tier that mount FUSE, and only those. It
needs root and /dev/fuse: a container of its own (`docker run --privileged`), because it
also makes Sandboxes, with links and firewall rules in the network it runs in.
"""

import argparse
import collections
import contextlib
import json
import os
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import ci_tests  # noqa: E402

ROOT = ci_tests.ROOT
LIMIT = 120
# What core/crates/layerfs-storage/tests/support/take.rs prints for a listed test.
LEFT_OUT = re.compile(r"STEPS .*: \d+ of \d+, (\d+) left out;")
# not `field=NOT_RUN`: that is a value which was not measured, of a test that ran
SAYS_NOT_RUN = re.compile(r"^(?:test \S+ \.\.\. )?(.*(?<![=\w])NOT[_ ]RUN\b.*|SKIPPED\b.*|skipped: .*)", re.MULTILINE)
PASS, FAIL, INCOMPLETE = 0, 1, 2
VERDICT = {PASS: "PASS", FAIL: "FAIL", INCOMPLETE: "INCOMPLETE"}
# What a test may need that the container of tools/test_container.py does not have, by
# what the test says. A reason that is not here makes a run INCOMPLETE, so a new kind
# of skip is seen: add a line only for something that this container does not set up.
FAULT = "a fault switch (`default --fault`)"
OUTSIDE = (
    ("a bucket", r"LAYERFS_REMOTE_|not http://"),
    ("a Mac", r"needs a macOS host"),
    ("Windows (WSL2)", r"a WSL2 Windows drive"),
    ("a machine: Docker, Lima or Apple Container", r"docker unavailable|LAYERFS_TEST_(MACHINE|IMAGE|POSTGRES_CONTAINER)|_RESTART_CONTAINER"),
    ("a built LayerFS to run live", r"LAYERFS_BUILD|LAYERFS_TEST_DAEMON|answered without probing"),
    (
        "PostgreSQL set up in another way",
        r"LAYERFS_TEST_(PG_|PGBOUNCER|PSQL|POSTGRES_(SYNC_EXPECT|REPLICA_URL|MISSING_URL))|LAYERFS_TEST_POSTGRES_URL / LAYERFS_TEST_PSQL"
        r"|dedicated fixture's standby|fixture accepts any password|fixture server has ssl=off|no isolated PostgreSQL",
    ),
    ("another system: hidden processes, or a mount of a rare type at its root", r"pid 1 is readable|(no mount|none) of another type"),
    ("four CPUs", r"fewer than four CPUs"),
    ("a person who measures", r"_ARM must be|LAYERFS_BENCH_|LFS354_MODE"),
    ("nothing: it is a part of another test", r"runs only inside the crash test's child"),
    ("nothing: one more check does not apply", r"\(Store is on |compares (exact )?store\.sqlite bytes|no worker had the trial"),
    (FAULT, r"(worker|store)-fault"),
    ("the other half (`BOTH_HALVES` in ci_tests.py)", r"^not root: the Root view|a reader that is not root"),
)
# These change something for the whole container, and tests beside them would notice: the
# first three ask the kernel to drop what it caches, for every mount (`memory.reclaim`),
# the last closes the firewall. Each runs after the others, by itself. A module or a test,
# with its program: a bare name also catches tests of other packages.
ALONE = {
    ("layerfs-daemon", "kernel", "custody"),
    ("layerfs-daemon", "kernel", "forget_underflow"),
    ("layerfs-daemon", "mounted", "drain"),
    ("layerfs-sandbox", "namespaces", "lifecycle::a_machine_that_would_drop_sandbox_traffic_refuses_the_start"),
}
# How many tests run at once, in GiB where it is memory. Only EACH rests on a measurement.
EACH = 0.7  # for one test: two workers together peaked at 1,440 MiB, so it is an upper bound
SPARE = 0.75  # an estimate: what stays free beside the tests
MOST = 8  # an estimate, until a paired run shows that more are faster and fail no more
SHORT = 1.0  # an estimate: with less free, a new test waits for those that run
# Each mount test gets its own mount table, with the control file system in it, and its
# own /dev/fuse: a daemon started as root closes the one it finds to every other user.
OWN_MOUNTS = (
    "set -e; mountpoint -q {0} || mount -t fusectl fusectl {0}; own=/dev/fuse-test-$$; "
    'mknod -m 666 $own c 10 229; mount --bind $own /dev/fuse; rm $own; exec "$@"'
).format("/sys/fs/fuse/connections")

MOUNTS_IT_ITSELF = "control_root::a_private_control_tree_is_mounted_once_reused_and_never_adopted"


def git(*words):
    done = subprocess.run(["git", "-c", f"safe.directory={ROOT}", "-C", str(ROOT), *words], capture_output=True, text=True)
    return done.stdout if done.returncode == 0 else None


def changed_files(named, committed=False):
    """The changed files, and since when. `committed`: what is committed here must be in it
    too, so without an `origin/main` to compare with nobody can say."""
    if named:
        text = sys.stdin.read() if named == "-" else Path(named).read_text()
        return [line.strip().lstrip("/") for line in text.splitlines() if line.strip()], named
    base = (git("merge-base", "HEAD", "origin/main") or not committed and git("rev-parse", "HEAD") or "").strip()
    known, new = git("diff", "--name-only", "--no-renames", "-z", base), git("ls-files", "-z", "--others", "--exclude-standard")
    if not base or known is None or new is None:
        raise SystemExit("quick: git cannot say what changed here; name the files with --changed")
    return [path for path in (known + new).split("\0") if path], base[:12]


def explain(change, since):
    """What the changed files bring in, said before anything runs."""
    lines = [f"changed since {since}:"]
    if change.everything:
        return f"{lines[0]}\n  every part, because of {some(change.everything)}: all quick tests"
    for name, paths in sorted(change.packages.items()):
        lines.append(f"  {name}: all its quick tests ({some(paths)})")
    for (package, name), paths in sorted(change.programs.items()):
        if package not in change.packages:
            lines.append(f"  {package} {name}: this program ({some(paths)})")
    if change.tools:
        lines.append(f"  the tests of the tools ({some(change.tools)})")
    if change.nothing:
        lines.append(f"  no test reads {some(change.nothing)}")
    if change.bindings:
        lines.append(f"  NOT RUN: the JavaScript tests of {some(change.bindings)}")
    if len(lines) == 1:
        lines.append("  nothing")
    return "\n".join(lines + ["  and the basic checks"])


def some(paths):
    return ", ".join(paths[:2]) + (f" and {len(paths) - 2} more" if len(paths) > 2 else "")


def outside(reason, fault=False):
    """What `reason` says is missing here, or None: the test was required. A `fault`
    run has the switches."""
    return next((need for need, says in OUTSIDE if re.search(says, reason) and not (fault and need == FAULT)), None)


def build(binaries, features=()):
    """`{(package, binary): (folder, program)}`, built in the repository's one shape.
    With `features` it is another shape, in a target of its own."""
    what = ["--tests"] if binaries is None else [f"--test={name}" for name in sorted({name for _, name in binaries})]
    if not what:
        return {}
    env = dict(os.environ)
    if features:
        what += ["--features", ",".join(sorted(features))]
        env["CARGO_TARGET_DIR"] = str(Path(env.get("CARGO_TARGET_DIR") or ROOT / "target") / "fault")
    done = subprocess.run(
        ["cargo", "+1.85.1", "test", "--locked", "--workspace", *what]
        + ["--no-run", "--message-format=json-render-diagnostics"],
        cwd=ROOT,
        env=env,
        stdout=subprocess.PIPE,
        text=True,
    )
    if done.returncode:
        raise SystemExit(f"the build failed ({done.returncode}): nothing ran")
    names = {package["manifest_path"]: package["name"] for package in ci_tests.metadata()["packages"]}
    found = {}
    for line in done.stdout.splitlines():
        message = json.loads(line) if line.startswith("{") else {}
        if message.get("executable") and message["profile"]["test"] and {"test", "example"} & set(message["target"]["kind"]):
            key = (names[message["manifest_path"]], message["target"]["name"])
            if key[0] != "layerfs-node" and (binaries is None or key in binaries):
                found[key] = (Path(message["manifest_path"]).parent, message["executable"])
    return found


def alone(key):
    return ci_tests.among(key, ALONE)


def kernel(path):
    """What a file of the kernel says; empty where there is none, as on a Mac."""
    try:
        return path.read_text()
    except OSError:
        return ""


def cgroups(root):
    """The folders of this process's cgroup v2 and of those around it: each can set a limit."""
    top, own = root / "sys/fs/cgroup", re.search(r"^0::/(.*)$", kernel(root / "proc/self/cgroup"), re.MULTILINE)
    return [folder for folder in (top / own[1], *(top / own[1]).parents) if folder.is_relative_to(top)] if own else []


def free_memory(root=Path("/")):
    """The GiB that can still be taken here, or None where the kernel does not say."""
    machine = re.search(r"^MemAvailable:\s+(\d+) kB", kernel(root / "proc/meminfo"), re.MULTILINE)
    rooms = [int(machine[1]) * 1024] if machine else []
    for folder in cgroups(root):
        most, used = kernel(folder / "memory.max").strip(), kernel(folder / "memory.current").strip()
        if most.isdigit() and used.isdigit():
            # pages of files: the kernel gives them back when asked
            files = re.findall(r"^(?:in)?active_file (\d+)$", kernel(folder / "memory.stat"), re.MULTILINE)
            rooms.append(int(most) - int(used) + sum(map(int, files)))
    return min(rooms) / 2**30 if rooms else None


def cpus(root=Path("/")):
    """The CPUs this process may use. What other programs take of them is left out: one
    second says little about the minutes of a run, and a container cannot see all of it."""
    may = len(os.sched_getaffinity(0)) if hasattr(os, "sched_getaffinity") else os.cpu_count() or 1
    quotas = [re.match(r"(\d+) (\d+)", kernel(folder / "cpu.max")) for folder in cgroups(root)]
    return min([may, *(int(quota[1]) / int(quota[2]) for quota in quotas if quota)])


def workers(root=Path("/")):
    """`(how many tests to run at once, the line that says why)`."""
    free, have = free_memory(root), cpus(root)
    holds = {"the CPUs": int(have), "the limit": MOST}
    if free is not None:
        holds["the memory"] = int((free - SPARE) / EACH)
    by = min(holds, key=holds.get)
    memory = "memory not known here" if free is None else f"{free:.1f} GiB free holds {max(0, holds['the memory'])}"
    return max(1, holds[by]), f"{max(1, holds[by])} tests at once, set by {by}: {have:g} CPUs, {memory}, limit {MOST}"


def listed(program, *more):
    done = subprocess.run([program[1], "--list", *more], cwd=program[0], capture_output=True, text=True, check=True)
    return re.findall(r"^(.*): test$", done.stdout, re.MULTILINE)


class Runner:
    def __init__(self, programs, jobs, mount, ignored, fault=False, all_steps=False):
        self.programs, self.jobs, self.mount, self.ignored, self.fault = programs, jobs, mount, ignored, fault
        self.lock, self.free = threading.Lock(), list(range(jobs))
        self.passed, self.failed, self.skipped, self.took = 0, [], [], {}
        self.unstarted = []
        self.all_steps, self.left_out = all_steps, {}

    def place(self):
        """Takes a place for one more test, once there is memory for it. With nothing else
        running it never waits: no memory would come back."""
        while True:
            with self.lock:
                free = free_memory()
                if len(self.free) == self.jobs or free is None or free >= SHORT:
                    return self.free.pop()
            time.sleep(0.2)

    def command(self, key):
        words = [self.programs[key[:2]][1], "--exact", key[2], "--nocapture", *(["--ignored"] if self.ignored else [])]
        if not self.mount:
            return words
        if key[1] == "fuse_user":  # mounts as an ordinary user, through fusermount3
            words = ["setpriv", "--reuid", "1000", "--regid", "1000", "--clear-groups", *words]
        if key[2] == MOUNTS_IT_ITSELF:
            return ["unshare", "-m", "--propagation", "private", *words]
        return ["unshare", "-m", "--propagation", "private", "sh", "-c", OWN_MOUNTS, "sh", *words]

    def one(self, key):
        place = self.place()
        try:
            self.at(place, key)
        finally:
            with self.lock:
                self.free.append(place)

    def at(self, place, key):
        env = {**os.environ, "LAYERFS_CALLER": "cargo", **({ci_tests.ALL_STEPS: "1"} if self.all_steps else {})}
        if "LAYERFS_TEST_POSTGRES_URL" in env:
            env["LAYERFS_TEST_POSTGRES_URL"] = env["LAYERFS_TEST_POSTGRES_URL"].replace("DBNAME", f"lfs_test_{place}")
        began = time.monotonic()
        # A file, not a pipe: a daemon that a test leaves behind keeps a pipe open, and
        # reading it would wait for that daemon.
        with tempfile.TemporaryFile() as said:
            try:
                run = subprocess.Popen(
                    self.command(key),
                    cwd=self.programs[key[:2]][0],
                    env=env,
                    stdin=subprocess.DEVNULL,
                    stdout=said,
                    stderr=subprocess.STDOUT,
                    start_new_session=True,
                )
            except OSError as error:  # and the other tests go on
                with self.lock:
                    self.unstarted.append((key, f"could not start: {error.strerror}"))
                return
            try:
                code = run.wait(timeout=LIMIT)
            except subprocess.TimeoutExpired:
                code = f"stopped after {LIMIT} s"
            # and what it started and left, but for a daemon in a session of its own
            with contextlib.suppress(ProcessLookupError, PermissionError):
                os.killpg(run.pid, signal.SIGKILL)
            run.wait()
            said.seek(0)
            out = said.read().decode(errors="replace")
        says = [line.strip() for line in SAYS_NOT_RUN.findall(out)]
        left_out = sum(map(int, LEFT_OUT.findall(out)))
        with self.lock:
            self.took[key] = time.monotonic() - began
            if left_out:
                self.left_out[key] = left_out
            if code != 0 or "1 passed" not in out:
                self.failed.append(key)
                print(f"FAILED {' '.join(key)} ({code})\n" + "\n".join(out.strip().splitlines()[-30:]), flush=True)
            elif says:  # several cases of one test: the one that was required, if any
                self.skipped.append((key, next((why for why in says if not outside(why, self.fault)), says[0])))
            else:
                self.passed += 1

    def run(self, keys):
        known = ci_tests.recorded()
        # the longest first, so that none is left to run alone at the end
        together = sorted((key for key in keys if not alone(key)), key=lambda key: -known.get(key, 0))
        with ThreadPoolExecutor(self.jobs) as pool:
            list(pool.map(self.one, together))
        for key in keys:
            if alone(key):
                self.one(key)


def verdict(runner, tools, keys, may_be_empty):
    """The end of a run, and the required tests that did not run, with the reason."""
    missing = runner.unstarted + [(key, why) for key, why in runner.skipped if not outside(why, runner.fault)]
    if runner.failed or tools:
        return FAIL, missing
    # a run without a test is no pass
    empty = not runner.passed and (keys or not may_be_empty)
    return INCOMPLETE if missing or empty else PASS, missing


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("tier", choices=["quick", "default", "load"])
    parser.add_argument("--changed", metavar="FILE", help="quick, --fault: a list of the changed files, `-` for stdin")
    parser.add_argument("--mount", action="store_true", help="only the tests that mount FUSE; as root, in a container")
    parser.add_argument("--fault", action="store_true", help="default: only the tests that need a fault switch")
    parser.add_argument("--all-steps", action="store_true", help="every step of the long tests, not their fixed lists")
    parser.add_argument("--jobs", type=int, help="tests at once, instead of what fits here")
    parser.add_argument("--show", action="store_true", help="say what would run, and build nothing")
    parser.add_argument("--record", metavar="FILE", help="write the seconds each test took")
    args = parser.parse_args()
    ci_tests.refuse_old_switches()
    if args.mount and not args.show and (os.geteuid() != 0 or not Path("/dev/fuse").exists() or not shutil.which("unshare")):
        raise SystemExit("--mount needs root and /dev/fuse, and changes the network: run it in a container of its own")
    if args.fault and args.tier != "default":
        parser.error("--fault goes with default")
    why = f"{args.jobs} tests at once, set by --jobs"
    if args.jobs is None:
        args.jobs, why = workers()
    url = os.environ.get("LAYERFS_TEST_POSTGRES_URL")
    if url and "DBNAME" not in url and args.jobs > 1:
        raise SystemExit("LAYERFS_TEST_POSTGRES_URL: write DBNAME for the database, so each worker has its own")

    meta = ci_tests.metadata()
    change = None
    if args.tier == "quick":
        paths, since = changed_files(args.changed)
        change = ci_tests.Change(paths, meta)
        print(explain(change, since), flush=True)
    binaries, wanted = ci_tests.picked(args.tier, meta, change)
    faults = ci_tests.fault_tests()
    if args.fault:
        # an empty list says nothing about what changed
        paths = changed_files(args.changed)[0] if args.changed else []
        if paths and not ci_tests.Change(paths, meta).reaches_faults():
            print("default --fault: PASS, nothing to run: the change reaches no part that has a fault switch")
            return PASS
        binaries, wanted = sorted({key[:2] for key in faults}), lambda key: ci_tests.among(key, faults)
    mounts = set(ci_tests.mount_targets(meta))
    both = set(ci_tests.BOTH_HALVES)
    if args.mount:
        there = {key[:2] for key in mounts | both}
        binaries = sorted(there if binaries is None else there & set(binaries))
    if args.show:
        print(f"programs to build: {'all' if binaries is None else len(binaries)}")
        return 0
    print(why, flush=True)

    began = time.monotonic()
    programs = build(binaries, set(faults.values()) if args.fault else ())
    built = time.monotonic()
    with ThreadPoolExecutor(args.jobs) as pool:
        names = dict(zip(programs, pool.map(listed, programs.values())))
        by_hand = dict(zip(programs, pool.map(lambda program: set(listed(program, "--ignored")), programs.values())))
    expected = {key[:2] for key in ci_tests.test_targets(meta)} if binaries is None else set(binaries)
    apart = ci_tests.not_compiled(meta, names, args.fault)
    lost = apart.pop(None, [])
    load = set(ci_tests.load_tests(meta))
    slow = set(ci_tests.slow_tests(meta))
    keys, elsewhere, off, later = [], [], 0, 0
    for binary, tests in names.items():
        for test in tests:
            key = (*binary, test)
            if not wanted(key):
                later += not args.fault and key in slow and (change is None or change.takes(key))
                continue
            if (args.tier == "load") != (key in load) or test in by_hand[binary] and key not in load:
                off += 1
            elif ci_tests.among(key, mounts) != args.mount and not ci_tests.among(key, both):
                elsewhere.append(key)
            else:
                keys.append(key)
    # a basic check or a load test that no program has is a list that lies
    promised = {"quick": ci_tests.BASIC, "default": ci_tests.BASIC, "load": load}[args.tier]
    gone = sorted(key for key in promised if key[:2] in names and key[2] not in names[key[:2]])
    if gone:
        raise SystemExit(f"listed tests that do not exist: {gone}")

    steps = ", every step of the long tests" if args.all_steps else ""
    print(f"{args.tier}: {len(keys)} tests of {len(programs)} programs, {args.jobs} at once{steps}", flush=True)
    runner = Runner(programs, args.jobs, args.mount, args.tier == "load", fault=args.fault, all_steps=args.all_steps)
    runner.unstarted += [((*key, "every test"), "the build left this program out") for key in expected - set(programs)]
    runner.unstarted += [(key, "in the source, and its program does not have it") for key in lost]
    runner.run(sorted(keys))
    tools = 0
    if not args.mount and not args.fault and (args.tier == "default" or change and change.tools):
        words = [sys.executable, "-B", "-m", "unittest", "discover", "-s", "tools", "-p", "test_*.py"]
        env = {**os.environ, "PYTHONWARNINGS": "ignore"}
        with tempfile.TemporaryFile("w+") as out:  # a pipe would wait for what a test left behind
            tools = subprocess.run(words, cwd=ROOT, env=env, stdout=out, stderr=out).returncode
            out.seek(0)
            said = out.read()
        print(said, end="", flush=True)
        if skips := re.search(r"^OK \((.*skipped=\d+)", said, re.MULTILINE):
            runner.skipped.append((("the tests of the tools",), f"NOT_RUN: {skips[1]}"))
    if args.record:
        Path(args.record).write_text("".join(f"{chr(9).join(key)}\t{took:.1f}\n" for key, took in sorted(runner.took.items())))

    # what quick runs may mount nothing
    code, missing = verdict(runner, tools, keys, args.tier == "quick" and args.mount)
    given = {"--all-steps": args.all_steps, "--fault": args.fault, "--mount": args.mount}
    name = " ".join([args.tier, *(switch for switch, on in given.items() if on)])
    print(f"\n{name}: {VERDICT[code]}")
    print(f"  {runner.passed} passed, {len(runner.failed)} failed, {len(missing)} required tests not run; ", end="")
    print(f"built in {built - began:.0f} s, ran in {time.monotonic() - built:.0f} s")
    for key in sorted(runner.failed):
        print("  FAILED", *key)
    if tools:
        print("  FAILED the tests of the tools")
    for key, why in sorted(missing):
        print("  REQUIRED, not run", *key, f"({why[:160]})")
    away = collections.Counter(outside(why, args.fault) for _, why in runner.skipped)
    for need, count in away.most_common():
        if need:
            print(f"  not run: {count}, {need.removeprefix('nothing: ')}" if need.startswith("nothing") else f"  not run: {count} that need {need}")
    if binaries is None or args.fault and not args.mount:
        for reason, left in sorted(apart.items()):
            more = " (`default --fault`)" if "fault" in reason else ""
            print(f"  not compiled here: {len(left)} that need {reason}{more}")
    if elsewhere:
        print(f"  not run: {len(elsewhere)} " + ("that need no mount (without --mount)" if args.mount else "that mount FUSE (--mount)"))
    if later and args.tier == "quick":
        print(f"  not run: {later} slow tests of what you changed; `default` runs them")
    if runner.left_out:
        print(f"  not run: {sum(runner.left_out.values())} steps of {len(runner.left_out)} long tests; `--all-steps` takes them")
    if off:
        print(f"  off by default: {off}, load tests or tests run by hand")
    if args.tier == "quick":
        print("  not run: the parts that use what you changed; `default` runs them before the merge")
    return code


if __name__ == "__main__":
    sys.exit(main())
