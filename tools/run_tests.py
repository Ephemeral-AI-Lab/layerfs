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

Every test is its own process, stopped after 120 s and never tried again. One that
says NOT_RUN or SKIPPED counts as not run, not as passed. What was not run is listed
at the end. Exit 1 indicates failed tests, 2 incomplete coverage (including a
selected test that skipped). Intentional exclusions from the tier do not count.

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
needs root and /dev/fuse: a container of its own (`docker run --privileged`).
"""

import argparse
import collections
import contextlib
import json
import os
import re
import select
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
import ci_tests

ROOT = ci_tests.ROOT
LIMIT = 120
SAYS_NOT_RUN = re.compile(r"(?:^|\.\.\. )((?:NOT[_ ]RUN|SKIPPED)\b.*)", re.MULTILINE)
# These count threads, free space or what the kernel keeps in memory, for the whole
# machine or user: each runs after the others, by itself.
ALONE = re.compile(r"thread_limit|a_worker_answers_its_machine_s_space|^(forget_underflow|custody|drain)::")
# Each mount test gets its own mount table, with the control file system in it.
OWN_MOUNTS = 'mountpoint -q {0} || mount -t fusectl fusectl {0}; exec "$@"'.format("/sys/fs/fuse/connections")


def git(*words):
    done = subprocess.run(
        ["git", "-c", f"safe.directory={ROOT}", "-C", str(ROOT), *words], capture_output=True, text=True, check=False
    )
    return done.stdout if done.returncode == 0 else None


def changed_files(named):
    if named:
        text = sys.stdin.read() if named == "-" else Path(named).read_text()
        return [line.strip().lstrip("/") for line in text.splitlines() if line.strip()], named
    base = (git("merge-base", "HEAD", "origin/main") or git("rev-parse", "HEAD") or "").strip()
    known, new = (
        git("diff", "--name-only", "--no-renames", "-z", base),
        git("ls-files", "-z", "--others", "--exclude-standard"),
    )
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


def build(binaries, meta):
    """`{(package, binary): (folder, program)}`, built in the repository's one shape."""
    what = ["--tests"] if binaries is None else [f"--test={name}" for name in sorted({name for _, name in binaries})]
    if not what:
        return {}
    done = subprocess.run(
        ["cargo", "+1.85.1", "test", "--locked", "--workspace", *what]
        + ["--no-run", "--message-format=json-render-diagnostics"],
        cwd=ROOT,
        check=False,
        stdout=subprocess.PIPE,
        text=True,
    )
    if done.returncode:
        raise SystemExit(f"the build failed ({done.returncode}): nothing ran")
    names = {package["manifest_path"]: package["name"] for package in meta["packages"]}
    found = {}
    for line in done.stdout.splitlines():
        message = json.loads(line) if line.startswith("{") else {}
        if (
            message.get("executable")
            and message["profile"]["test"]
            and {"test", "example"} & set(message["target"]["kind"])
        ):
            key = (names[message["manifest_path"]], message["target"]["name"])
            if key[0] != "layerfs-node" and (binaries is None or key in binaries):
                found[key] = (Path(message["manifest_path"]).parent, message["executable"])
    return found


def listed(program, *more):
    done = subprocess.run([program[1], "--list", *more], cwd=program[0], capture_output=True, text=True, check=True)
    return re.findall(r"^(.*): test$", done.stdout, re.MULTILINE)


def wait_for_test(run):
    """Wake on exit rather than polling every child. Keep one deadline on fallback."""
    if not hasattr(os, "pidfd_open"):
        return run.wait(timeout=LIMIT)
    deadline = time.monotonic() + LIMIT
    try:
        fd = os.pidfd_open(run.pid)
        try:
            poller = select.poll()
            poller.register(fd, select.POLLIN)
            poller.poll(max(0, deadline - time.monotonic()) * 1000)
        finally:
            os.close(fd)
    except OSError:
        # The Python build may expose pidfds even when the kernel or sandbox refuses them.
        pass
    # Reap the child, or raise TimeoutExpired if it is still running at the deadline.
    return run.wait(timeout=max(0, deadline - time.monotonic()))


# This CLI test measures its own worker's idle deadline and private socket paths.
# It sleeps for nearly the entire run. It does not sample machine-wide counters.
IDLE_EXIT = ("layerfs-cli", "host_worker", "drain::idle_worker_releases_endpoints_even_after_abandoned_hellos")


def run_tools():
    """One worker runs the Python tests. No database or mount slot is needed."""
    began = time.monotonic()
    words = [sys.executable, "-B", "-m", "unittest", "discover", "-s", "tools", "-p", "test_*.py"]
    with subprocess.Popen(
        words, cwd=ROOT, env={**os.environ, "PYTHONWARNINGS": "ignore"}, start_new_session=True
    ) as child:
        try:
            code = wait_for_test(child)
        except subprocess.TimeoutExpired:
            print(f"tools stopped after {LIMIT} s", flush=True)
            code = 1
        finally:
            with contextlib.suppress(ProcessLookupError, PermissionError):
                os.killpg(child.pid, signal.SIGKILL)
    return code, time.monotonic() - began


class Runner:
    def __init__(self, programs, jobs, mount, ignored):
        self.programs, self.jobs, self.mount, self.ignored = programs, jobs, mount, ignored
        self.lock, self.free = threading.Lock(), list(range(jobs))
        self.windows = None
        self.passed, self.failed, self.skipped, self.took = 0, [], [], {}

    def command(self, key):
        words = [self.programs[key[:2]][1], "--exact", key[2], "--nocapture", *(["--ignored"] if self.ignored else [])]
        if not self.mount:
            return words
        if key[1] == "fuse_user":  # mounts as an ordinary user, through fusermount3
            return ["setpriv", "--reuid", "1000", "--regid", "1000", "--clear-groups", *words]
        return ["unshare", "-m", "--propagation", "private", "sh", "-c", OWN_MOUNTS, "sh", *words]

    def one(self, key):
        with self.lock:
            place = self.free.pop()
        env = {**os.environ, "LAYERFS_CALLER": "cargo"}
        if "LAYERFS_TEST_POSTGRES_URL" in env:
            env["LAYERFS_TEST_POSTGRES_URL"] = env["LAYERFS_TEST_POSTGRES_URL"].replace("DBNAME", f"lfs_test_{place}")
        if self.windows is not None:
            started_ns = time.time_ns()
        began = time.monotonic()
        # A file, not a pipe: a daemon that a test leaves behind keeps a pipe open, and
        # reading it would wait for that daemon.
        with tempfile.TemporaryFile() as said:
            run = subprocess.Popen(
                self.command(key),
                cwd=self.programs[key[:2]][0],
                env=env,
                stdin=subprocess.DEVNULL,
                stdout=said,
                stderr=subprocess.STDOUT,
                start_new_session=True,
            )
            try:
                code = wait_for_test(run)
            except subprocess.TimeoutExpired:
                code = f"stopped after {LIMIT} s"
            # and what it started and left, but for a daemon in a session of its own
            with contextlib.suppress(ProcessLookupError, PermissionError):
                os.killpg(run.pid, signal.SIGKILL)
            run.wait()
            said.seek(0)
            out = said.read().decode(errors="replace")
        says = SAYS_NOT_RUN.search(out)
        with self.lock:
            if self.windows is not None:
                self.windows.append((place, started_ns, time.time_ns(), *key))
            self.free.append(place)
            self.took[key] = time.monotonic() - began
            if len(self.took) % 500 == 0:
                print(f"completed {len(self.took)} tests", flush=True)
            if code != 0 or "1 passed" not in out:
                self.failed.append(key)
                print(f"FAILED {' '.join(key)} ({code})\n" + "\n".join(out.strip().splitlines()[-30:]), flush=True)
            elif says:
                self.skipped.append((key, says[1].strip()))
            else:
                self.passed += 1

    def run(self, keys, *, tools=False):
        known = ci_tests.recorded()
        # the longest first, so that none is left to run alone at the end
        parallel = [key for key in keys if key == IDLE_EXIT or not ALONE.search(key[2])]
        together = sorted(parallel, key=lambda key: -known.get(key, 0))
        with ThreadPoolExecutor(self.jobs) as pool:
            # Count tools against --jobs and finish them before any machine-wide check.
            suite = pool.submit(run_tools) if tools else None
            list(pool.map(self.one, together))
        exclusive = time.monotonic()
        for key in keys:
            if key != IDLE_EXIT and ALONE.search(key[2]):
                self.one(key)
        print(f"exclusive {time.monotonic() - exclusive:.3f}s, {len(keys) - len(together)} tests", flush=True)
        return suite.result() if suite else (0, 0.0)


def result(runner, tools, allow_empty):
    if runner.failed or tools:
        return 1
    if runner.skipped or (not runner.passed and not allow_empty):
        return 2
    return 0


def write_mount_plan(path, tier, programs, keys):
    """Hand only selected mount cases to the second phase of this fresh container."""
    targets = sorted({key[:2] for key in keys})
    entries = [[*key, str(programs[key][0]), programs[key][1]] for key in targets]
    with path.open("x") as out:
        json.dump([tier, ci_tests.turn(), entries, keys], out)


def read_mount_plan(path, tier):
    saved, turn, entries, keys = json.loads(path.read_text())
    if saved != tier or turn != ci_tests.turn():
        raise ValueError("tier or turn changed")
    programs = {(pkg, name): (Path(folder), exe) for pkg, name, folder, exe in entries}
    selected = [(pkg, name, case) for pkg, name, case in keys]
    if any(key[:2] not in programs for key in selected):
        raise ValueError("missing mount program")
    return programs, selected


def discover(args):
    meta = ci_tests.metadata()
    change = None
    if args.tier == "quick":
        paths, since = changed_files(args.changed)
        change = ci_tests.Change(paths, meta)
        print(explain(change, since), flush=True)
    mounts = set(ci_tests.mount_targets(meta))
    load = set(ci_tests.load_tests(meta))
    slow = set(ci_tests.slow_tests(meta, mounts))
    binaries, wanted = ci_tests.picked(args.tier, meta, change, load=load, slow=slow)
    if args.mount:
        there = {key[:2] for key in mounts}
        binaries = sorted(there if binaries is None else there & set(binaries))
    if args.show:
        print(f"programs to build: {'all' if binaries is None else len(binaries)}")
        return None

    began = time.monotonic()
    programs = build(binaries, meta)
    built = time.monotonic()
    with ThreadPoolExecutor(args.jobs) as pool:
        # Load runs only ignored tests. Check the promised names against
        # that same list, so a missing ignore marker fails discovery.
        if args.tier == "load":
            names = dict(zip(programs, pool.map(lambda program: listed(program, "--ignored"), programs.values())))
            by_hand = names
        else:
            names = dict(zip(programs, pool.map(listed, programs.values())))
            by_hand = dict(
                zip(programs, pool.map(lambda program: set(listed(program, "--ignored")), programs.values()))
            )
    keys, elsewhere, off, later = [], [], 0, 0
    for binary, tests in names.items():
        for test in tests:
            key = (*binary, test)
            if not wanted(key):
                later += key in slow and (change is None or change.takes(key))
                continue
            if (args.tier == "load") != (key in load) or test in by_hand[binary] and key not in load:
                off += 1
            elif ci_tests.among(key, mounts) != args.mount:
                elsewhere.append(key)
            else:
                keys.append(key)
    # a basic check or a load test that no program has is a list that lies
    promised = {"quick": ci_tests.BASIC, "default": ci_tests.BASIC, "load": load}[args.tier]
    gone = sorted(key for key in promised if key[:2] in names and key[2] not in names[key[:2]])
    if gone:
        raise SystemExit(f"listed tests that do not exist: {gone}")

    if args.mount_plan:
        write_mount_plan(args.mount_plan, args.tier, programs, elsewhere)
    return programs, keys, change, elsewhere, off, later, began, built


def main():
    parser = argparse.ArgumentParser(
        allow_abbrev=False, description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument("tier", choices=["quick", "default", "load"])
    parser.add_argument("--changed", metavar="FILE", help="quick: a list of the changed files, `-` for stdin")
    parser.add_argument("--mount", action="store_true", help="only the tests that mount FUSE; as root, in a container")
    parser.add_argument("--jobs", type=int, default=min(8, os.cpu_count() or 1), help="tests at once")
    parser.add_argument("--show", action="store_true", help="say what would run, and build nothing")
    parser.add_argument("--worker-windows", type=Path, help="record slot, Unix start/end ns and test ID as TSV")
    parser.add_argument("--record", metavar="FILE", help="write the seconds each test took")
    parser.add_argument("--mount-plan", type=Path, help=argparse.SUPPRESS)
    args = parser.parse_args()
    if (
        args.mount
        and not args.show
        and (os.geteuid() != 0 or not Path("/dev/fuse").exists() or not shutil.which("unshare"))
    ):
        print("INCOMPLETE: --mount needs root, /dev/fuse and unshare in a dedicated container", file=sys.stderr)
        return 2
    url = os.environ.get("LAYERFS_TEST_POSTGRES_URL")
    if url and "DBNAME" not in url and args.jobs > 1:
        raise SystemExit("LAYERFS_TEST_POSTGRES_URL: write DBNAME for the database, so each worker has its own")

    started = time.monotonic()
    if args.mount and args.mount_plan and not args.show:
        try:
            programs, keys = read_mount_plan(args.mount_plan, args.tier)
        except (OSError, ValueError, TypeError, KeyError) as error:
            print(f"INCOMPLETE: cannot use mount plan: {error}", file=sys.stderr)
            return 2
        began = built = time.monotonic()
        change, elsewhere, off, later = None, [], 0, 0
    else:
        selected = discover(args)
        if selected is None:
            return 0
        programs, keys, change, elsewhere, off, later, began, built = selected

    print(f"{args.tier}: {len(keys)} tests of {len(programs)} programs, {args.jobs} at once", flush=True)
    runner = Runner(programs, args.jobs, args.mount, args.tier == "load")
    if args.worker_windows:
        runner.windows = []
    discovered = time.monotonic()
    include_tools = not args.mount and (args.tier == "default" or change and change.tools)
    tools, tool_seconds = runner.run(sorted(keys), tools=include_tools)
    finished = time.monotonic()
    if args.worker_windows:
        args.worker_windows.write_text("".join("\t".join(map(str, row)) + "\n" for row in sorted(runner.windows)))
    if args.record:
        Path(args.record).write_text(
            "".join(f"{chr(9).join(key)}\t{took:.6f}\n" for key, took in sorted(runner.took.items()))
        )

    print(
        f"\n{args.tier}: {runner.passed} passed, {len(runner.failed)} failed, {len(runner.skipped)} not run; ", end=""
    )
    print(
        f"selection {began - started:.3f}s, build {built - began:.3f}s, discovery {discovered - built:.3f}s, "
        f"execution {finished - discovered:.3f}s (includes tools {tool_seconds:.3f}s)"
    )
    for key in sorted(runner.failed):
        print("  FAILED", *key)
    if tools:
        print("  FAILED the tests of the tools")
    for why, count in collections.Counter(why[:110] for _, why in runner.skipped).most_common(8):
        print(f"  not run: {count}, {why}")
    if elsewhere:
        print(
            f"  not run: {len(elsewhere)} "
            + ("that need no mount (without --mount)" if args.mount else "that mount FUSE (--mount)")
        )
    if later and args.tier == "quick":
        print(f"  not run: {later} slow tests of what you changed; `default` runs them")
    elif later and args.tier == "default":
        print(
            f"  not run: {later} slow tests whose turn is another one; this was turn {ci_tests.turn() + 1} of {ci_tests.TURNS}"
        )
    if off:
        print(f"  off by default: {off}, load tests or tests run by hand")
    if args.tier == "quick":
        print("  not run: the parts that use what you changed; `default` runs them before the merge")
    # quick may change nothing that mounts; any other run without a test is no pass
    allow_empty = args.tier == "quick" and args.mount and not keys
    code = result(runner, tools, allow_empty)
    if code == 2:
        print("INCOMPLETE: selected tests skipped or required selection empty")
    return code


if __name__ == "__main__":
    sys.exit(main())
