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
at the end; read it before you call a change tested.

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
SAYS_NOT_RUN = re.compile(r"(?:^|\.\.\. )((?:NOT[_ ]RUN|SKIPPED)\b.*)", re.MULTILINE)
# These count threads, free space or what the kernel keeps in memory, for the whole
# machine or user: each runs after the others, by itself.
ALONE = re.compile(r"thread_limit|a_worker_answers_its_machine_s_space|^(forget_underflow|custody|drain)::")
# Each mount test gets its own mount table, with the control file system in it.
OWN_MOUNTS = "mountpoint -q {0} || mount -t fusectl fusectl {0}; exec \"$@\"".format("/sys/fs/fuse/connections")


def git(*words):
    done = subprocess.run(["git", "-c", f"safe.directory={ROOT}", "-C", str(ROOT), *words], capture_output=True, text=True)
    return done.stdout if done.returncode == 0 else None


def changed_files(named):
    if named:
        text = sys.stdin.read() if named == "-" else Path(named).read_text()
        return [line.strip().lstrip("/") for line in text.splitlines() if line.strip()], named
    base = (git("merge-base", "HEAD", "origin/main") or git("rev-parse", "HEAD") or "").strip()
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


def build(binaries):
    """`{(package, binary): (folder, program)}`, built in the repository's one shape."""
    what = ["--tests"] if binaries is None else [f"--test={name}" for name in sorted({name for _, name in binaries})]
    if not what:
        return {}
    done = subprocess.run(
        ["cargo", "+1.85.1", "test", "--locked", "--workspace", *what]
        + ["--no-run", "--message-format=json-render-diagnostics"],
        cwd=ROOT,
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


def listed(program, *more):
    done = subprocess.run([program[1], "--list", *more], cwd=program[0], capture_output=True, text=True, check=True)
    return re.findall(r"^(.*): test$", done.stdout, re.MULTILINE)


class Runner:
    def __init__(self, programs, jobs, mount, ignored):
        self.programs, self.jobs, self.mount, self.ignored = programs, jobs, mount, ignored
        self.lock, self.free = threading.Lock(), list(range(jobs))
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
                code = run.wait(timeout=LIMIT)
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
            self.free.append(place)
            self.took[key] = time.monotonic() - began
            if code != 0 or "1 passed" not in out:
                self.failed.append(key)
                print(f"FAILED {' '.join(key)} ({code})\n" + "\n".join(out.strip().splitlines()[-30:]), flush=True)
            elif says:
                self.skipped.append((key, says[1].strip()))
            else:
                self.passed += 1

    def run(self, keys):
        known = ci_tests.recorded()
        # the longest first, so that none is left to run alone at the end
        together = sorted((key for key in keys if not ALONE.search(key[2])), key=lambda key: -known.get(key, 0))
        with ThreadPoolExecutor(self.jobs) as pool:
            list(pool.map(self.one, together))
        for key in keys:
            if ALONE.search(key[2]):
                self.one(key)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("tier", choices=["quick", "default", "load"])
    parser.add_argument("--changed", metavar="FILE", help="quick: a list of the changed files, `-` for stdin")
    parser.add_argument("--mount", action="store_true", help="only the tests that mount FUSE; as root, in a container")
    parser.add_argument("--jobs", type=int, default=min(8, os.cpu_count() or 1), help="tests at once")
    parser.add_argument("--show", action="store_true", help="say what would run, and build nothing")
    parser.add_argument("--record", metavar="FILE", help="write the seconds each test took")
    args = parser.parse_args()
    if args.mount and not args.show and (os.geteuid() != 0 or not Path("/dev/fuse").exists() or not shutil.which("unshare")):
        raise SystemExit("--mount needs root and /dev/fuse: run it in a container of its own")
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
    mounts = set(ci_tests.mount_targets(meta))
    if args.mount:
        there = {key[:2] for key in mounts}
        binaries = sorted(there if binaries is None else there & set(binaries))
    if args.show:
        print(f"programs to build: {'all' if binaries is None else len(binaries)}")
        return 0

    began = time.monotonic()
    programs = build(binaries)
    built = time.monotonic()
    with ThreadPoolExecutor(args.jobs) as pool:
        names = dict(zip(programs, pool.map(listed, programs.values())))
        by_hand = dict(zip(programs, pool.map(lambda program: set(listed(program, "--ignored")), programs.values())))
    load = set(ci_tests.load_tests(meta))
    slow = set(ci_tests.slow_tests(meta))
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

    print(f"{args.tier}: {len(keys)} tests of {len(programs)} programs, {args.jobs} at once", flush=True)
    runner = Runner(programs, args.jobs, args.mount, args.tier == "load")
    runner.run(sorted(keys))
    tools = 0
    if not args.mount and (args.tier == "default" or change and change.tools):
        words = [sys.executable, "-B", "-m", "unittest", "discover", "-s", "tools", "-p", "test_*.py"]
        tools = subprocess.run(words, cwd=ROOT, env={**os.environ, "PYTHONWARNINGS": "ignore"}).returncode
    if args.record:
        Path(args.record).write_text("".join(f"{chr(9).join(key)}\t{took:.1f}\n" for key, took in sorted(runner.took.items())))

    print(f"\n{args.tier}: {runner.passed} passed, {len(runner.failed)} failed, {len(runner.skipped)} not run; ", end="")
    print(f"built in {built - began:.0f} s, ran in {time.monotonic() - built:.0f} s")
    for key in sorted(runner.failed):
        print("  FAILED", *key)
    if tools:
        print("  FAILED the tests of the tools")
    for why, count in collections.Counter(why[:110] for _, why in runner.skipped).most_common(8):
        print(f"  not run: {count}, {why}")
    if elsewhere:
        print(f"  not run: {len(elsewhere)} " + ("that need no mount (without --mount)" if args.mount else "that mount FUSE (--mount)"))
    if later and args.tier == "quick":
        print(f"  not run: {later} slow tests of what you changed; `default` runs them")
    elif later and args.tier == "default":
        print(f"  not run: {later} slow tests whose turn is another one; this was turn {ci_tests.turn() + 1} of {ci_tests.TURNS}")
    if off:
        print(f"  off by default: {off}, load tests or tests run by hand")
    if args.tier == "quick":
        print("  not run: the parts that use what you changed; `default` runs them before the merge")
    # what quick runs may mount nothing; any other run without a test is no pass
    empty = not runner.passed and (keys or not (args.tier == "quick" and args.mount))
    return int(bool(runner.failed or tools or empty))


if __name__ == "__main__":
    sys.exit(main())
