#!/usr/bin/env python3
"""Build and run one tier of the tests (docs/develop/test-speed.md).

  run_tests.py quick     after each edit: the tests of the parts you changed, and a
                         few basic checks of the whole product
  run_tests.py default   once before a merge: everything but the load tests
  run_tests.py load      the load tests, before a release or when asked

A whole default or load run is two commands: this one, and the same with `--mount`.
With Docker, tools/test_container.py runs both, and sets up all that is asked for below.

`quick` asks git what differs from where this tree left `origin/main`, new files too.
`--changed FILE` names the changed files instead, one path a line, `-` for stdin:

  layerfs commit diff <project> <branch> --from main --json | jq -r '.items[].path' \\
    | tools/run_tests.py quick --changed -

Every test is its own process, stopped after 120 s and never tried again. How many run at
once comes from the CPUs here, a container's limit included, and is printed; `--jobs N`
overrides it. A new test also waits until there is memory for it. A run ends as

  PASS        (exit 0) every required test ran and passed
  FAIL        (exit 1) a test failed, crashed or was stopped, or the build failed
  INCOMPLETE  (exit 2) none failed, but a required test did not run

The end of the run names every required test that did not run, with the reason, and
counts the others. A test that says NOT_RUN or SKIPPED was required, unless its reason
is one of `ELSEWHERE` below: what no test container has, such as a bucket or a Mac. So
was a test in the source that no program built here has, unless a `cfg` left it out.

Long tests take a fixed list of their steps, sizes or seeds. `--all-steps` takes every
one; no merge asks for it.

Faults: `default --fault` runs only the tests that need a fault switch in the product (a
cargo feature no shipped build has), built apart in the folder `fault` of the target.
With `--changed`, only if the change reaches them.

PostgreSQL: set LAYERFS_TEST_POSTGRES_URL with DBNAME where the database goes, for
example `host=172.17.0.7 user=postgres dbname=DBNAME sslmode=disable`. Each worker
takes its own database, `lfs_test_0` to `lfs_test_<jobs - 1>`, made beforehand and
made anew after a run that was stopped: a killed test leaves its Store there. How to set
the server up is `SETTINGS`, `LOGINS` and `EXTENSIONS` in tools/test_container.py: some
tests need `postgres` to come in without a password, some that others cannot.

Mounts: `--mount` runs only the tests of the tier that mount FUSE. It needs root,
/dev/fuse and a container of its own (`docker run --privileged`): it also makes
Sandboxes, with links and firewall rules in the network it runs in.
"""

import argparse
import collections
import contextlib
import functools
import json
import os
import re
import shutil
import signal
import stat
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
# of skip is seen: add a word only for something that this container does not set up.
FAULT = r"(worker|store)-fault"
ELSEWHERE = {
    "a bucket": r"LAYERFS_REMOTE_|not http://",
    "a Mac, Windows, or a Docker, Lima or Apple Container machine": r"needs a macOS host|a WSL2 Windows drive"
    r"|docker unavailable|LAYERFS_TEST_(MACHINE|IMAGE|POSTGRES_CONTAINER)|_RESTART_CONTAINER",
    "PostgreSQL set up in another way": r"LAYERFS_TEST_(PG_|PGBOUNCER|PSQL|POSTGRES_(SYNC_EXPECT|REPLICA_URL|MISSING_URL))"
    r"|dedicated fixture's standby|fixture accepts any password|fixture server has ssl=off|no isolated PostgreSQL",
    "a computer set up in another way": r"pid 1 is readable|(no mount|none) of another type|fewer than four CPUs",
    "a built LayerFS to run live, or a person who measures": r"LAYERFS_BUILD|LAYERFS_TEST_DAEMON|answered without probing"
    r"|_ARM must be|LAYERFS_BENCH_|LFS354_MODE",
    "nothing more: a part of another test, or a check that does not apply": r"runs only inside the crash test's child"
    r"|\(Store is on |compares (exact )?store\.sqlite bytes|no worker had the trial",
    "the other half (`BOTH_HALVES` in ci_tests.py)": r"^not root: the Root view|a reader that is not root",
    "a fault switch (`default --fault`)": FAULT,
}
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
MOST = 12  # tests at once; measured on 14 CPUs: a sample took 17 s with 12 and 20 s with 8
# A new test waits while less than SPARE GiB would stay free. A slow one can grow to HEAVY
# (two together once peaked at 1,440 MiB), which counts as taken until it has run for GROWN s.
SPARE, HEAVY, GROWN = 1.0, 0.7, 2
# Each mount test gets its own mount table, with the control file system in it, and its
# own /dev/fuse: a daemon started as root closes the one it finds to every other user.
OWN_MOUNTS = (
    "set -e; mountpoint -q {0} || mount -t fusectl fusectl {0}; own=/dev/fuse-test-$$; "
    'mknod -m 666 $own c 10 229; mount --bind $own /dev/fuse; rm $own; exec "$@"'
).format("/sys/fs/fuse/connections")

MOUNTS_IT_ITSELF = "control_root::a_private_control_tree_is_mounted_once_reused_and_never_adopted"
NON_DISK_TMP_FS = frozenset({"tmpfs", "overlay", "overlayfs"})
# Match local_disk.rs and tools/ci/test_store_ext4.sh on Linux.
DISK_FS = frozenset({"ext4", "xfs", "btrfs"})
# Leave headroom under Linux sun_path (108 bytes) for test subdirs and socket filenames.
MAX_TMPDIR_BYTES = 48
SUN_PATH_LIMIT = 108


def _fs_type(path):
    """The filesystem type of `path` via `stat -f -c %T`, or None if unknown."""
    try:
        done = subprocess.run(
            ["stat", "-f", "-c", "%T", str(path)], capture_output=True, text=True, check=False, timeout=5
        )
    except (OSError, subprocess.TimeoutExpired):
        return None
    if done.returncode != 0:
        return None
    kind = done.stdout.strip().lower()
    if not kind:
        return None
    # GNU coreutils reports ext4 (magic 0xef53) as ext2/ext3; match tools/ci/test_store_ext4.sh.
    return "ext4" if kind == "ext2/ext3" else kind


def _is_world_traversable(path):
    """True when `path` and every ancestor grant execute permission to other users."""
    target = Path(path)
    for part in (target, *target.parents):
        try:
            if not (os.stat(part).st_mode & stat.S_IXOTH):
                return False
        except OSError:
            return False
    return True


def _remove_tmpdir(tmpdir):
    """Recursively remove `tmpdir`, making read-only entries writable without following symlinks."""
    tmpdir = os.path.normpath(tmpdir)
    if not os.path.exists(tmpdir):
        return
    retried = set()

    def make_writable(target):
        try:
            mode = os.lstat(target).st_mode
        except OSError:
            return None
        if stat.S_ISLNK(mode):
            return None
        extra = stat.S_IRWXU if stat.S_ISDIR(mode) else stat.S_IWUSR
        if mode & extra != extra:
            with contextlib.suppress(OSError):
                os.chmod(target, mode | extra)
        return mode

    def onerror(func, target, _exc_info):
        if (func, target) in retried:
            return
        retried.add((func, target))
        parent = os.path.dirname(target)
        with contextlib.suppress(ValueError):
            if os.path.commonpath([tmpdir, parent]) == tmpdir:
                make_writable(parent)
        mode = make_writable(target)
        if mode is not None and stat.S_ISDIR(mode) and func in (os.open, os.scandir, os.listdir, os.lstat, os.unlink):
            shutil.rmtree(target, onerror=onerror)
        elif func is not os.open:
            with contextlib.suppress(OSError):
                func(target)

    shutil.rmtree(tmpdir, onerror=onerror)


def _short_wrapper(tmpdir, current, share_with_other_users):
    """Wrap a long disk path through a short symlink under `current`, or return None."""
    wrapper = None
    try:
        wrapper = tempfile.mkdtemp(prefix=".l-", dir=current)
        if share_with_other_users:
            os.chmod(wrapper, 0o755)
        link = os.path.join(wrapper, "t")
        os.symlink(tmpdir, link)
        if len(os.fsencode(link)) < len(os.fsencode(tmpdir)) and len(os.fsencode(link)) < SUN_PATH_LIMIT:
            return wrapper, link
    except OSError:
        pass
    if wrapper is not None:
        _remove_tmpdir(wrapper)
    return None


@contextlib.contextmanager
def ensure_disk_tmpdir(share_with_other_users=False):
    """Point unset/empty TMPDIR at a short disk-backed folder under $HOME when /tmp is tmpfs/overlay."""
    if sys.platform != "linux" or os.environ.get("TMPDIR"):
        yield None
        return
    old_tempdir = tempfile.tempdir
    try:
        current = tempfile.gettempdir()
    except OSError:
        yield None
        return
    finally:
        tempfile.tempdir = old_tempdir
    tmp_fs = _fs_type(current)
    if tmp_fs not in NON_DISK_TMP_FS:
        yield None
        return
    home = os.environ.get("HOME")
    if not home:
        yield None
        return
    home = os.path.abspath(home)
    if not os.path.isdir(home):
        yield None
        return
    if share_with_other_users and not _is_world_traversable(home):
        yield None
        return
    home_fs = _fs_type(home)
    if home_fs not in DISK_FS:
        yield None
        return
    try:
        tmpdir = tempfile.mkdtemp(prefix=".lt-", dir=home)
        if share_with_other_users:
            os.chmod(tmpdir, 0o1777)
    except OSError:
        yield None
        return
    wrapper, effective = None, tmpdir
    if len(os.fsencode(tmpdir)) > MAX_TMPDIR_BYTES:
        wrapped = _short_wrapper(tmpdir, current, share_with_other_users)
        if wrapped is not None:
            wrapper, effective = wrapped
        elif len(os.fsencode(tmpdir)) >= SUN_PATH_LIMIT:
            _remove_tmpdir(tmpdir)
            yield None
            return
    had_tmpdir = "TMPDIR" in os.environ
    old_tmpdir = os.environ.get("TMPDIR")
    on_main_thread = threading.current_thread() is threading.main_thread()
    saved_signals = {}
    if on_main_thread:
        for sig in (signal.SIGTERM, signal.SIGHUP):
            prev = signal.getsignal(sig)
            if sig == signal.SIGHUP and prev == signal.SIG_IGN:
                continue
            saved_signals[sig] = prev
            signal.signal(sig, lambda signum, _frame: sys.exit(128 + signum))
    os.environ["TMPDIR"] = effective
    tempfile.tempdir = effective
    where = f"{effective} -> {tmpdir}" if wrapper else effective
    print(f"TMPDIR={where} (on {home_fs}; {current} is {tmp_fs})", flush=True)
    try:
        yield effective
    finally:
        tempfile.tempdir = old_tempdir
        if had_tmpdir:
            os.environ["TMPDIR"] = old_tmpdir
        else:
            os.environ.pop("TMPDIR", None)
        cleanup_saved = {}
        if on_main_thread:
            for sig in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP):
                cleanup_saved[sig] = signal.getsignal(sig)
                signal.signal(sig, signal.SIG_IGN)
        try:
            if wrapper is not None:
                _remove_tmpdir(wrapper)
            _remove_tmpdir(tmpdir)
        finally:
            if on_main_thread:
                for sig, prev in cleanup_saved.items():
                    signal.signal(sig, prev)
                for sig, prev in saved_signals.items():
                    signal.signal(sig, prev)


def git(*words):
    words = ["git", "-c", f"safe.directory={ROOT}", "-C", str(ROOT), *words]
    done = subprocess.run(words, capture_output=True, text=True)
    return done.stdout if done.returncode == 0 else None


def changed_files(named, committed=False):
    """The changed files, and since when. `committed`: what is committed here must be in it
    too, so without an `origin/main` to compare with nobody can say."""
    if named:
        text = sys.stdin.read() if named == "-" else Path(named).read_text()
        return [line.strip().lstrip("/") for line in text.splitlines() if line.strip()], named
    base = (git("merge-base", "HEAD", "origin/main") or not committed and git("rev-parse", "HEAD") or "").strip()
    known = git("diff", "--name-only", "--no-renames", "-z", base)
    new = git("ls-files", "-z", "--others", "--exclude-standard")
    if not base or known is None or new is None:
        raise SystemExit("quick: git cannot say what changed here; name the files with --changed")
    return [path for path in (known + new).split("\0") if path], base[:12]


def explain(change, since):
    """What the changed files bring in, said before anything runs."""
    said = [(f"{name}: all its quick tests", paths) for name, paths in sorted(change.packages.items())]
    alone = sorted(key for key in change.programs if key[0] not in change.packages)
    said += [(f"{' '.join(key)}: this program", change.programs[key]) for key in alone]
    said += [("the tests of the tools", change.tools), ("no test reads", change.nothing)]
    said += [("NOT RUN: the JavaScript tests", change.bindings)]
    if change.everything:
        said = [("every part: all quick tests", change.everything)]
    lines = [f"  {what} ({some(paths)})" for what, paths in said if paths]
    return "\n".join([f"changed since {since}:", *(lines or ["  nothing"]), "  and the basic checks"])


def some(paths):
    return ", ".join(paths[:2]) + (f" and {len(paths) - 2} more" if len(paths) > 2 else "")


def elsewhere(reason, fault=False):
    """What `reason` says is missing here, or None: the test was required. A `fault`
    run has the switches."""
    return next(
        (need for need, says in ELSEWHERE.items() if re.search(says, reason) and not (fault and says == FAULT)), None
    )


def build(binaries, features=()):
    """`{(package, binary): (folder, program)}`, built in the repository's one shape.
    With `features` it is another shape, in a target of its own."""
    words = [
        "cargo",
        "+1.85.1",
        "test",
        "--locked",
        "--workspace",
        "--no-run",
        "--message-format=json-render-diagnostics",
    ]
    if binaries is None:
        words.append("--tests")
    elif binaries:
        words += [f"--test={name}" for name in sorted({name for _, name in binaries})]
    else:
        return {}
    env = dict(os.environ)
    if features:
        words += ["--features", ",".join(sorted(features))]
        env["CARGO_TARGET_DIR"] = str(Path(env.get("CARGO_TARGET_DIR") or ROOT / "target") / "fault")
    done = subprocess.run(words, cwd=ROOT, env=env, stdout=subprocess.PIPE, text=True)
    if done.returncode:
        raise SystemExit(f"the build failed ({done.returncode}): nothing ran")
    names = {package["manifest_path"]: package["name"] for package in ci_tests.metadata()["packages"]}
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
    """`(how many tests to run at once, the line that says why)`. Memory has its say in `Runner.place`."""
    have = cpus(root)
    jobs = max(1, min(int(have), MOST))
    return jobs, f"up to {jobs} tests at once: {have:g} CPUs, limit {MOST}"


def listed(program, *more):
    done = subprocess.run([program[1], "--list", *more], cwd=program[0], capture_output=True, text=True, check=True)
    return re.findall(r"^(.*): test$", done.stdout, re.MULTILINE)


class Runner:
    def __init__(self, programs, jobs, mount=False, ignored=False, fault=False, all_steps=False):
        self.programs, self.jobs, self.mount, self.ignored, self.fault = programs, jobs, mount, ignored, fault
        self.all_steps = all_steps
        self.lock, self.free = threading.Lock(), list(range(jobs))
        self.known = ci_tests.recorded()
        self.slow = {}  # place: when its slow test began
        self.passed, self.failed, self.took = 0, [], {}
        self.missing = []  # each required test that did not run, and why
        self.not_run = collections.Counter()  # what the others need

    def skip(self, key, says):
        """Several cases of one test can say why they did not run: the required one counts."""
        needs = [elsewhere(why, self.fault) for why in says]
        if None in needs:
            self.missing.append((key, says[needs.index(None)]))
        else:
            self.not_run[f"that need {needs[0]}"] += 1

    def place(self, key):
        """Takes a place for one more test, once there is memory for it. With nothing else
        running it never waits: no memory would come back."""
        while True:
            with self.lock:
                free = free_memory()
                growing = sum(time.monotonic() - began < GROWN for began in self.slow.values())
                if len(self.free) == self.jobs or free is None or free - HEAVY * growing >= SPARE:
                    place = self.free.pop()
                    if self.ignored or key in self.known:  # a load test has no recorded time
                        self.slow[place] = time.monotonic()
                    return place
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
        place = self.place(key)
        try:
            self.at(place, key)
        finally:
            with self.lock:
                self.free.append(place)
                self.slow.pop(place, None)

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
                    self.missing.append((key, f"could not start: {error.strerror}"))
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
        with self.lock:
            self.took[key] = time.monotonic() - began
            for steps in LEFT_OUT.findall(out):
                self.not_run["steps of long tests; `--all-steps` takes them"] += int(steps)
            if code != 0 or "1 passed" not in out:
                self.failed.append(key)
                print(f"FAILED {' '.join(key)} ({code})\n" + "\n".join(out.strip().splitlines()[-30:]), flush=True)
            elif says:
                self.skip(key, says)
            else:
                self.passed += 1

    def run(self, keys):
        known = self.known
        # the longest first, so that none is left to run alone at the end
        together = sorted((key for key in keys if not ci_tests.among(key, ALONE)), key=lambda key: -known.get(key, 0))
        with ThreadPoolExecutor(self.jobs) as pool:
            list(pool.map(self.one, together))
        for key in keys:
            if ci_tests.among(key, ALONE):
                self.one(key)


def verdict(runner, tools, may_be_empty=False):
    if runner.failed or tools:
        return FAIL
    # a run without a test is no pass
    return INCOMPLETE if runner.missing or not runner.passed and not may_be_empty else PASS


def tool_tests(runner):
    """Runs the tests of the tools and answers their exit code."""
    words = [sys.executable, "-B", "-m", "unittest", "discover", "-s", "tools", "-p", "test_*.py"]
    env = {**os.environ, "PYTHONWARNINGS": "ignore"}
    with tempfile.TemporaryFile("w+") as out:  # a pipe would wait for what a test left behind
        code = subprocess.run(words, cwd=ROOT, env=env, stdout=out, stderr=out).returncode
        out.seek(0)
        said = out.read()
    print(said, end="", flush=True)
    if skips := re.search(r"^OK \((.*skipped=\d+)", said, re.MULTILINE):
        runner.missing.append((("the tests of the tools",), f"NOT_RUN: {skips[1]}"))
    return code


def options():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("tier", choices=["quick", "default", "load"])
    parser.add_argument("--changed", metavar="FILE", help="quick, --fault: a list of the changed files, `-` for stdin")
    parser.add_argument("--mount", action="store_true", help="only the tests that mount FUSE; as root, in a container")
    parser.add_argument("--fault", action="store_true", help="default: only the tests that need a fault switch")
    parser.add_argument("--all-steps", action="store_true", help="every step of the long tests, not their fixed lists")
    parser.add_argument("--jobs", type=int, help="tests at once, instead of what fits here")
    parser.add_argument("--show", action="store_true", help="say what would run, and build nothing")
    parser.add_argument("--record", metavar="FILE", help="write the seconds of each slow test")
    args = parser.parse_args()
    if ci_tests.ALL_STEPS in os.environ:
        raise SystemExit(f"unset {ci_tests.ALL_STEPS}, which is for one program run by hand: here it is `--all-steps`")
    can_mount = os.geteuid() == 0 and Path("/dev/fuse").exists() and shutil.which("unshare")
    if args.mount and not args.show and not can_mount:
        raise SystemExit("--mount needs root and /dev/fuse, and changes the network: run it in a container of its own")
    if args.fault and args.tier != "default":
        parser.error("--fault goes with default")
    return args


def main():
    args = options()
    args.jobs, why = (args.jobs, f"{args.jobs} tests at once, set by --jobs") if args.jobs else workers()
    url = os.environ.get("LAYERFS_TEST_POSTGRES_URL")
    if url and "DBNAME" not in url and args.jobs > 1:
        raise SystemExit("LAYERFS_TEST_POSTGRES_URL: write DBNAME for the database, so each worker has its own")

    # 1. what the tier takes
    meta = ci_tests.metadata()
    change = None
    if args.tier == "quick":
        paths, since = changed_files(args.changed)
        change = ci_tests.Change(paths, meta)
        print(explain(change, since), flush=True)
    binaries, wanted = ci_tests.picked(args.tier, meta, change)
    if args.fault:
        # an empty list says nothing about what changed
        paths = changed_files(args.changed)[0] if args.changed else []
        if paths and not ci_tests.Change(paths, meta).reaches_faults():
            print("default --fault: PASS, nothing to run: the change reaches no part that has a fault switch")
            return PASS
        binaries = sorted({key[:2] for key in ci_tests.FAULT_TESTS})
        wanted = functools.partial(ci_tests.among, keys=ci_tests.FAULT_TESTS)
    mounts, both = set(ci_tests.mount_targets(meta)), set(ci_tests.BOTH_HALVES)
    if args.mount:
        there = {key[:2] for key in mounts | both}
        binaries = sorted(there if binaries is None else there & set(binaries))
    if args.show:
        print(f"programs to build: {'all' if binaries is None else len(binaries)}")
        return PASS
    print(why, flush=True)

    with ensure_disk_tmpdir(share_with_other_users=args.mount and os.geteuid() == 0):
        # 2. build it, and ask the programs for their tests
        began = time.monotonic()
        programs = build(binaries, set(ci_tests.FAULT_TESTS.values()) if args.fault else ())
        built = time.monotonic()
        with ThreadPoolExecutor(args.jobs) as pool:
            names = dict(zip(programs, pool.map(listed, programs.values())))
            by_hand = dict(
                zip(programs, pool.map(lambda program: set(listed(program, "--ignored")), programs.values()))
            )
        load, slow = set(ci_tests.load_tests(meta)), set(ci_tests.slow_tests(meta))
        # a basic check or a load test that no program has is a list that lies
        promised = load if args.tier == "load" else ci_tests.BASIC
        gone = sorted(key for key in promised if key[:2] in names and key[2] not in names[key[:2]])
        if gone:
            raise SystemExit(f"listed tests that do not exist: {gone}")
        runner = Runner(
            programs, args.jobs, args.mount, args.tier == "load", fault=args.fault, all_steps=args.all_steps
        )
        keys = []
        for key in ((*binary, test) for binary, tests in names.items() for test in tests):
            if not wanted(key):
                if change and key in slow and change.takes(key):
                    runner.not_run["slow tests of what you changed; `default` runs them"] += 1
            elif args.tier != "load" and key[2] in by_hand[key[:2]]:
                runner.not_run["that are off by default: load tests or tests run by hand"] += 1
            elif ci_tests.among(key, mounts) != args.mount and not ci_tests.among(key, both):
                runner.not_run[
                    "that need no mount (without --mount)" if args.mount else "that mount FUSE (--mount)"
                ] += 1
            else:
                keys.append(key)
        expected = {key[:2] for key in ci_tests.test_targets(meta)} if binaries is None else set(binaries)
        runner.missing += [
            ((*key, "every test"), "the build left this program out") for key in expected - set(programs)
        ]
        for need, tests in ci_tests.not_compiled(meta, names, args.fault).items():
            if need is None:
                runner.missing += [(key, "in the source, and its program does not have it") for key in tests]
            elif binaries is None or args.fault and not args.mount:
                runner.not_run[f"that were not compiled here and need {need}"] += len(tests)

        # 3. run it
        steps = ", every step of the long tests" if args.all_steps else ""
        print(f"{args.tier}: {len(keys)} tests of {len(programs)} programs, {args.jobs} at once{steps}", flush=True)
        runner.run(sorted(keys))
        tools = 0
        if not args.mount and not args.fault and (args.tier == "default" or change and change.tools):
            tools = tool_tests(runner)
        if args.record:
            Path(args.record).write_text(
                "".join(
                    f"{chr(9).join(key)}\t{took:.1f}\n"
                    for key, took in sorted(runner.took.items())
                    if took >= ci_tests.SLOW_SECONDS
                )
            )

        # 4. say how it ended; what quick runs may mount nothing
        code = verdict(runner, tools, args.tier == "quick" and args.mount and not keys)
        name = args.tier + " --all-steps" * args.all_steps + " --fault" * args.fault + " --mount" * args.mount
        print(f"\n{name}: {VERDICT[code]}")
        print(
            f"  {runner.passed} passed, {len(runner.failed)} failed, {len(runner.missing)} required tests not run; ",
            end="",
        )
        print(f"built in {built - began:.0f} s, ran in {time.monotonic() - built:.0f} s")
        for key in sorted(runner.failed):
            print("  FAILED", *key)
        if tools:
            print("  FAILED the tests of the tools")
        for key, why in sorted(runner.missing):
            print("  REQUIRED, not run", *key, f"({why[:160]})")
        for what, count in runner.not_run.most_common():
            print(f"  not run: {count} {what}")
        if args.tier == "quick":
            print("  not run: the parts that use what you changed; `default` runs them before the merge")
        return code


if __name__ == "__main__":
    sys.exit(main())
