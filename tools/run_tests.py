#!/usr/bin/env python3
"""Build and run one tier of the tests (docs/develop/test-speed.md).

  run_tests.py quick     after each edit: the tests of the parts you changed, and a
                         few basic checks of the whole product
  run_tests.py default   once before a merge: everything but the load tests
  run_tests.py fault     panic, crash, timeout and wire tests, including Node suites
  run_tests.py load      the load tests, before a release or when asked

A whole default, fault or load run is two commands: this one, and the same with `--mount`.
tools/test_container.py sets up PostgreSQL and mounts. Its stock image lacks Node
and the host daemon. For all fault cases, see docs/develop/test-speed.md.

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
import test_selection

ROOT = test_selection.ROOT
sys.path.insert(0, str(ROOT / "skills/develop-in-layerfs/examples"))
import rust_test
from rust_test import FAIL, INCOMPLETE, PASS, SAYS_NOT_RUN

LIMIT = 120
# What core/crates/layerfs-storage/tests/support/take.rs prints for a listed test.
LEFT_OUT = re.compile(r"STEPS .*: \d+ of \d+, (\d+) left out;")
TAP_TEST_RE = re.compile(r"^\s*(not ok|ok) \d+ - (.+)$", re.MULTILINE)
TAP_DIRECTIVE_RE = re.compile(r" # ((?:SKIP|TODO)\b.*)$", re.IGNORECASE)
ONE_PASS = re.compile(r"^test result: ok\. 1 passed; 0 failed; 0 ignored;", re.MULTILINE)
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
    "the other half (`BOTH_HALVES` in test_selection.py)": r"^not root: the Root view|a reader that is not root",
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
MAX_TMPDIR_BYTES = 48


def _fs_type(path):
    result = subprocess.run(
        ["stat", "-f", "-c", "%T", str(path)], capture_output=True, text=True, timeout=5, check=False
    )
    if result.returncode == 0:
        kind = result.stdout.strip()
        return "ext4" if kind == "ext2/ext3" else kind
    return None


def _is_world_traversable(home):
    return all(p.stat().st_mode & stat.S_IXOTH for p in (home, *home.parents))


def _open_dir_writable(name, *, dir_fd=None, missing_ok=False):
    flags = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW
    try:
        fd = os.open(name, flags, dir_fd=dir_fd)
    except FileNotFoundError:
        if missing_ok:
            return None
        raise
    except PermissionError:
        o_path = getattr(os, "O_PATH", 0)
        if not o_path:
            raise
        try:
            pfd = os.open(name, o_path | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=dir_fd)
        except FileNotFoundError:
            if missing_ok:
                return None
            raise
        try:
            proc_fd = f"/proc/self/fd/{pfd}"
            os.chmod(proc_fd, 0o700)
            return os.open(proc_fd, os.O_RDONLY | os.O_DIRECTORY)
        finally:
            os.close(pfd)
    try:
        if (os.fstat(fd).st_mode & 0o700) != 0o700:
            os.fchmod(fd, 0o700)
    except BaseException:
        os.close(fd)
        raise
    return fd


def _empty_dir_fd(fd):
    first_error = None
    # os.listdir(fd) never closes fd and keeps only one descriptor open per depth level.
    for name in os.listdir(fd):
        try:
            st = os.lstat(name, dir_fd=fd)
            if stat.S_ISDIR(st.st_mode):
                child_fd = _open_dir_writable(name, dir_fd=fd)
                try:
                    _empty_dir_fd(child_fd)
                finally:
                    os.close(child_fd)
                os.rmdir(name, dir_fd=fd)
            else:
                os.unlink(name, dir_fd=fd)
        except OSError as exc:
            if first_error is None:
                first_error = exc
    if first_error is not None:
        raise first_error


def _rmtree_fd(path):
    parent, name = os.path.split(os.path.normpath(path))
    if not name or name in (".", ".."):
        raise ValueError(f"refusing to remove {path!r}")
    parent_fd = os.open(parent or ".", os.O_RDONLY | os.O_DIRECTORY)
    try:
        top_fd = _open_dir_writable(name, dir_fd=parent_fd, missing_ok=True)
        if top_fd is None:
            return
        try:
            _empty_dir_fd(top_fd)
        finally:
            os.close(top_fd)
        os.rmdir(name, dir_fd=parent_fd)
    finally:
        os.close(parent_fd)


def _disk_tmpdir(stack, shared):
    if sys.platform != "linux" or os.environ.get("TMPDIR") or not os.environ.get("HOME"):
        return None
    # Rust defaults to /tmp on Linux even if Python honors TMP or TEMP.
    tmp_fs = _fs_type("/tmp")
    if tmp_fs not in {"tmpfs", "overlay", "overlayfs"}:
        return None
    home = Path(os.path.realpath(os.environ["HOME"], strict=True))
    # Local Sandbox commands run as a different user, even in tests without --mount.
    if not home.is_dir() or not _is_world_traversable(home):
        return None
    fs = _fs_type(home)
    if fs not in {"ext4", "xfs", "btrfs"}:
        return None

    path = tempfile.mkdtemp(prefix=".lt-", dir=home)
    stack.callback(_rmtree_fd, path)
    os.chmod(path, 0o1777 if shared else 0o711)
    # Leave room for test-specific socket names in Linux's 108-byte sun_path.
    if len(os.fsencode(path)) > MAX_TMPDIR_BYTES:
        tmp_dir = Path(os.path.realpath("/tmp", strict=True))
        if not tmp_dir.is_dir() or not _is_world_traversable(tmp_dir):
            return None
        if len(os.fsencode(os.path.join(str(tmp_dir), ".l-xxxxxxxx", "t"))) > MAX_TMPDIR_BYTES:
            return None
        wrapper = tempfile.mkdtemp(prefix=".l-", dir=tmp_dir)
        stack.callback(_rmtree_fd, wrapper)
        os.chmod(wrapper, 0o711)
        link = os.path.join(wrapper, "t")
        os.symlink(path, link)
        path = link
    return path, fs, tmp_fs


@contextlib.contextmanager
def ensure_disk_tmpdir(share_with_other_users=False):
    """Use a disk-backed temp directory for one test run, preserving an explicit TMPDIR."""
    # Restore the signal handlers only after both temporary directories are gone.
    with contextlib.ExitStack() as restore, contextlib.ExitStack() as stack:
        try:
            choice = _disk_tmpdir(stack, share_with_other_users)
        except (OSError, subprocess.TimeoutExpired):
            choice = None
        if choice is None:
            stack.close()
            yield None
            return

        path, fs, tmp_fs = choice
        old = os.environ.get("TMPDIR")
        cached = tempfile.tempdir
        main = threading.current_thread() is threading.main_thread()
        if main:
            for sig in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP):
                previous = signal.getsignal(sig)
                restore.callback(signal.signal, sig, previous)
                if sig == signal.SIGTERM or (sig == signal.SIGHUP and previous != signal.SIG_IGN):
                    signal.signal(sig, lambda signum, frame: sys.exit(128 + signum))
        try:
            os.environ["TMPDIR"] = tempfile.tempdir = path
            print(f"TMPDIR={path} (on {fs}; /tmp is {tmp_fs})", flush=True)
            yield path
        finally:
            if main:
                for sig in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP):
                    signal.signal(sig, signal.SIG_IGN)
            tempfile.tempdir = cached
            if old is None:
                os.environ.pop("TMPDIR", None)
            else:
                os.environ["TMPDIR"] = old


def git(*words):
    words = ["git", "-c", f"safe.directory={ROOT}", "-C", str(ROOT), *words]
    done = subprocess.run(words, check=False, capture_output=True, text=True)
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
    done = subprocess.run(words, check=False, cwd=ROOT, env=env, stdout=subprocess.PIPE, text=True, timeout=1800)
    done.check_returncode()
    names = {package["manifest_path"]: package["name"] for package in test_selection.metadata()["packages"]}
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
    done = subprocess.run(
        [program[1], "--list", *more], cwd=program[0], capture_output=True, text=True, check=True, timeout=30
    )
    return re.findall(r"^(.*): test$", done.stdout, re.MULTILINE)


class Runner:
    def __init__(self, programs, jobs, mount=False, ignored=False, fault=False, all_steps=False, strict=False):
        self.programs, self.jobs, self.mount, self.ignored, self.fault = programs, jobs, mount, ignored, fault
        self.all_steps = all_steps
        self.strict = strict
        self.env = {}
        self.lock, self.free = threading.Lock(), list(range(jobs))
        self.known = test_selection.recorded()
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
        if key[0] == "node":
            words = ["node", "--test", "--test-reporter=tap"]
            if key[1] == test_selection.MCP and sys.platform == "linux":
                # Only the live workspace_cancel case needs a private mount.
                flag = "--test-name-pattern" if self.mount else "--test-skip-pattern"
                words.append(f"{flag}=^workspace_cancel ")
            words.append(key[1])
        else:
            words = [self.programs[key[:2]][1], "--exact", key[2], "--nocapture"]
            if self.ignored:
                words.append("--ignored")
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
        env = {**os.environ, "LAYERFS_CALLER": "cargo", **({test_selection.ALL_STEPS: "1"} if self.all_steps else {})}
        env.update(self.env)
        if "LAYERFS_TEST_POSTGRES_URL" in env:
            env["LAYERFS_TEST_POSTGRES_URL"] = env["LAYERFS_TEST_POSTGRES_URL"].replace("DBNAME", f"lfs_test_{place}")
        began = time.monotonic()
        with tempfile.TemporaryFile() as said:
            try:
                code = rust_test.execute(self.command(key), said, LIMIT, cwd=self.programs[key[:2]][0], env=env)
            except OSError as error:  # and the other tests go on
                with self.lock:
                    self.missing.append((key, f"could not start: {error.strerror}"))
                return
            said.seek(0)
            out = said.read().decode(errors="replace")
        if key[0] == "node":
            with self.lock:
                self.tap(key, code, out)
            return
        says = [line.strip() for line in SAYS_NOT_RUN.findall(out)]
        passed = "1 passed" in out
        if self.strict:
            passed = f"test {key[2]} ... " in out and ONE_PASS.search(out)
            if left := sum(map(int, LEFT_OUT.findall(out))):
                says.append(f"{left} sweep steps left out, use --all-steps")
        with self.lock:
            self.took[key] = time.monotonic() - began
            for steps in LEFT_OUT.findall(out):
                self.not_run["steps of long tests; `--all-steps` takes them"] += int(steps)
            if code != 0 or not passed:
                self.failed.append(key)
                print(f"FAILED {' '.join(key)} ({code})\n" + "\n".join(out.strip().splitlines()[-30:]), flush=True)
            elif says and self.strict:
                self.missing.append((key, says[0]))
            elif says:
                self.skip(key, says)
            else:
                self.passed += 1

    def tap(self, key, code, output):
        results = TAP_TEST_RE.findall(output)
        before = len(self.failed)
        for status, text in results:
            if directive := TAP_DIRECTIVE_RE.search(text):
                self.missing.append(((*key[:2], text[: directive.start()]), directive[1]))
            elif status == "not ok":
                self.failed.append((*key[:2], text))
            else:
                self.passed += 1
        if not results or code != 0 and len(self.failed) == before:
            self.failed.append(key)
        if len(self.failed) != before:
            print(f"FAILED {key[1]} ({code})\n" + "\n".join(output.splitlines()[-30:]), flush=True)

    def run(self, keys, *, serial=()):
        known = self.known
        alone = {key for key in keys if key in serial or test_selection.among(key, ALONE)}
        # the longest first, so that none is left to run alone at the end
        together = sorted((key for key in keys if key not in alone), key=lambda key: -known.get(key, 0))
        with ThreadPoolExecutor(self.jobs) as pool:
            list(pool.map(self.one, together))
        for key in keys:
            if key in alone:
                self.one(key)


def verdict(runner, tools, may_be_empty=False):
    return rust_test.verdict(runner.failed or tools, runner.missing, runner.passed, may_be_empty)


def tool_tests(runner):
    """Runs the tests of the tools and answers their exit code."""
    words = [sys.executable, "-B", "-m", "unittest", "discover", "-s", "tools", "-p", "test_*.py"]
    env = {**os.environ, "PYTHONWARNINGS": "ignore"}
    with tempfile.TemporaryFile("w+") as out:  # a pipe would wait for what a test left behind
        code = subprocess.run(words, check=False, cwd=ROOT, env=env, stdout=out, stderr=out).returncode
        out.seek(0)
        said = out.read()
    print(said, end="", flush=True)
    if skips := re.search(r"^OK \((.*skipped=\d+)", said, re.MULTILINE):
        runner.missing.append((("the tests of the tools",), f"NOT_RUN: {skips[1]}"))
    return code


def options():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("tier", choices=["quick", "default", "load", "fault"])
    parser.add_argument("--include-wide", action="store_true", help="fault: include wide PostgreSQL sweeps")
    parser.add_argument("--changed", metavar="FILE", help="quick, --fault: a list of the changed files, `-` for stdin")
    parser.add_argument("--mount", action="store_true", help="only the tests that mount FUSE; as root, in a container")
    parser.add_argument("--fault", action="store_true", help="default: only the tests that need a fault switch")
    parser.add_argument("--all-steps", action="store_true", help="every step of the long tests, not their fixed lists")
    parser.add_argument("--jobs", type=int, help="tests at once, instead of what fits here")
    parser.add_argument("--show", action="store_true", help="say what would run, and build nothing")
    parser.add_argument("--record", metavar="FILE", help="write the seconds of each slow test")
    args = parser.parse_args()
    if args.jobs is not None and args.jobs < 1:
        parser.error("--jobs must be positive")
    if args.include_wide and args.tier != "fault":
        parser.error("--include-wide goes with fault")
    if test_selection.ALL_STEPS in os.environ:
        raise SystemExit(
            f"unset {test_selection.ALL_STEPS}, which is for one program run by hand: here it is `--all-steps`"
        )
    can_mount = os.geteuid() == 0 and Path("/dev/fuse").exists() and shutil.which("unshare")
    if args.mount and args.tier != "fault" and not args.show and not can_mount:
        raise SystemExit("--mount needs root and /dev/fuse, and changes the network: run it in a container of its own")
    if args.fault and args.tier != "default":
        parser.error("--fault goes with default")
    return args


def fault_tests(args, runner):
    """The same runner, with exact names instead of discovering the tier from --list."""
    selected, missing = test_selection.fault_plan(args.mount, args.include_wide)
    if args.mount and not (
        sys.platform == "linux"
        and os.geteuid() == 0
        and os.access("/dev/fuse", os.R_OK | os.W_OK)
        and os.environ.get("LAYERFS_TEST_NETWORK_ALONE") == "1"
        and Path("/sys/fs/cgroup/cgroup.controllers").is_file()
        and all(shutil.which(tool) for tool in ("unshare", "mount", "mountpoint", "mknod"))
    ):
        missing.update(dict.fromkeys(selected, "requires an isolated privileged Linux test container"))
        selected = set()
    suites = [test_selection.MCP] if args.mount else list(test_selection.FAULT_JS)
    for path in suites.copy():
        if args.mount and not (test_selection.FAULT_HOST_MOUNT & selected):
            why = "requires an isolated Linux container and LAYERFS_BUILD"
        elif not shutil.which("node"):
            why = "requires Node.js"
        elif path == test_selection.MCP and not any(
            (ROOT / p / "node_modules/@modelcontextprotocol/sdk").is_dir() for p in ("api/mcp", "api", ".")
        ):
            why = "requires @modelcontextprotocol/sdk"
        else:
            continue
        missing["node", path, "suite"] = why
        suites.remove(path)
    runner.missing.extend(missing.items())
    keys = sorted(selected)
    for path in suites:
        runner.programs["node", path] = (ROOT, "node")
        keys.append(("node", path, "suite"))
    if args.show:
        for key in keys:
            print("ADMIT", *key)
        for key, why in sorted(missing.items()):
            print("NOT_RUN", *key, why)
        print(f"fault plan: admitted={len(keys)} not_run={len(missing)}")
        return None

    for binaries, features in test_selection.fault_builds(selected):
        runner.programs.update(build(binaries, features))
    for key in selected:
        if key[:2] not in runner.programs:
            runner.missing.append((key, "the build left this program out"))
            keys.remove(key)
    if suites:
        try:
            prepare_node(runner, suites)
        except (OSError, subprocess.SubprocessError) as error:
            for key in [key for key in keys if key[0] == "node"]:
                if isinstance(error, OSError):
                    runner.missing.append((key, str(error)))
                else:
                    runner.failed.append(key)
                keys.remove(key)
            print(f"Node setup: {error}", flush=True)
    return keys, False


def prepare_node(runner, suites):
    """Build the native prerequisites once, or use the caller's matching artifacts."""
    debug = Path(os.environ.get("CARGO_TARGET_DIR") or ROOT / "target").resolve() / "debug"
    cargo = ["cargo", "+1.85.1", "build", "--locked"]
    if not os.environ.get("LAYERFS_NATIVE"):
        subprocess.run(["node", "api/scripts/native-addon.mjs", "--debug"], cwd=ROOT, check=True, timeout=1800)
        if output := os.environ.get("LAYERFS_NATIVE_OUTPUT"):
            runner.env["LAYERFS_NATIVE"] = str((ROOT / output).resolve())
    if not runner.mount and not os.environ.get("LAYERFS_TEST_ADDON"):
        subprocess.run([*cargo, "-p", "layerfs-node", "--example", "test_addon"], cwd=ROOT, check=True, timeout=1800)
    if test_selection.MCP in suites and not os.environ.get("LAYERFS_CLI"):
        subprocess.run([*cargo, "-p", "layerfs-cli", "--bin", "layerfs"], cwd=ROOT, check=True, timeout=1800)
        runner.env["LAYERFS_CLI"] = str(debug / "layerfs")


def tier_tests(args, runner):
    # 1. what the tier takes
    meta = test_selection.metadata()
    change = None
    if args.tier == "quick":
        paths, since = changed_files(args.changed)
        change = test_selection.Change(paths, meta)
        print(explain(change, since), flush=True)
    binaries, wanted = test_selection.picked(args.tier, meta, change)
    if args.fault:
        # an empty list says nothing about what changed
        paths = changed_files(args.changed)[0] if args.changed else []
        if paths and not test_selection.Change(paths, meta).reaches_faults():
            print("default --fault: PASS, nothing to run: the change reaches no part that has a fault switch")
            return None
        binaries = sorted({key[:2] for key in test_selection.FAULT_TESTS})
        wanted = functools.partial(test_selection.among, keys=test_selection.FAULT_TESTS)
    mounts, both = set(test_selection.mount_targets(meta)), set(test_selection.BOTH_HALVES)
    if args.mount:
        there = {key[:2] for key in mounts | both}
        binaries = sorted(there if binaries is None else there & set(binaries))
    if args.show:
        print(f"programs to build: {'all' if binaries is None else len(binaries)}")
        return None

    # 2. build it, and ask the programs for their tests
    programs = build(binaries, set(test_selection.FAULT_TESTS.values()) if args.fault else ())
    with ThreadPoolExecutor(args.jobs) as pool:
        names = dict(zip(programs, pool.map(listed, programs.values())))
        by_hand = dict(zip(programs, pool.map(lambda program: set(listed(program, "--ignored")), programs.values())))
    load, slow = set(test_selection.load_targets(meta)), set(test_selection.slow_tests(meta))
    # a basic check or a load test that no program has is a list that lies
    promised = load if args.tier == "load" else test_selection.BASIC
    gone = sorted(key for key in promised if key[:2] in names and key[2] not in names[key[:2]])
    if gone:
        raise SystemExit(f"listed tests that do not exist: {gone}")
    runner.programs = programs
    keys = []
    for key in ((*binary, test) for binary, tests in names.items() for test in tests):
        if not wanted(key):
            if change and key in slow and change.takes(key):
                runner.not_run["slow tests of what you changed; `default` runs them"] += 1
        elif args.tier != "load" and key[2] in by_hand[key[:2]]:
            runner.not_run["that are off by default: load tests or tests run by hand"] += 1
        elif test_selection.among(key, mounts) != args.mount and not test_selection.among(key, both):
            runner.not_run["that need no mount (without --mount)" if args.mount else "that mount FUSE (--mount)"] += 1
        else:
            keys.append(key)
    expected = {key[:2] for key in test_selection.test_targets(meta)} if binaries is None else set(binaries)
    runner.missing += [((*key, "every test"), "the build left this program out") for key in expected - set(programs)]
    for need, tests in test_selection.not_compiled(meta, names, args.fault).items():
        if need is None:
            runner.missing += [(key, "in the source, and its program does not have it") for key in tests]
        elif binaries is None or args.fault and not args.mount:
            runner.not_run[f"that were not compiled here and need {need}"] += len(tests)

    return keys, not args.mount and not args.fault and (args.tier == "default" or change and change.tools)


def main():
    args = options()
    args.jobs, why = (args.jobs, f"{args.jobs} tests at once, set by --jobs") if args.jobs else workers()
    url = os.environ.get("LAYERFS_TEST_POSTGRES_URL")
    if url and "DBNAME" not in url and args.jobs > 1:
        raise SystemExit("LAYERFS_TEST_POSTGRES_URL: write DBNAME for the database, so each worker has its own")

    if args.show:
        return run(args, why)
    with ensure_disk_tmpdir(share_with_other_users=args.mount and os.geteuid() == 0):
        return run(args, why)


def run(args, jobs_message):
    runner = Runner({}, args.jobs, args.mount, args.tier == "load", args.fault, args.all_steps, args.tier == "fault")
    began = time.monotonic()
    print(jobs_message, flush=True)
    try:
        plan = fault_tests(args, runner) if runner.strict else tier_tests(args, runner)
    except OSError as error:
        runner.missing.append((("test setup",), str(error)))
        plan = [], False
    except (subprocess.SubprocessError, json.JSONDecodeError) as error:
        runner.failed.append(("test setup", str(error)))
        plan = [], False
    if plan is None:
        return PASS
    keys, tools_needed = plan
    programs = runner.programs
    built = time.monotonic()

    # 3. run it
    steps = ", every step of the long tests" if args.all_steps else ""
    print(f"{args.tier}: {len(keys)} tests of {len(programs)} programs, {args.jobs} at once{steps}", flush=True)
    serial = test_selection.FAULT_SERIAL | test_selection.FAULT_POSTGRES if runner.strict else set()
    runner.run(sorted(keys), serial=serial | {key for key in keys if key[0] == "node"})
    tools = 0
    if tools_needed:
        tools = tool_tests(runner)
    if args.record:
        Path(args.record).write_text(
            "".join(
                f"{chr(9).join(key)}\t{took:.1f}\n"
                for key, took in sorted(runner.took.items())
                if took >= test_selection.SLOW_SECONDS
            )
        )

    # 4. say how it ended; what quick runs may mount nothing
    code = verdict(runner, tools, args.tier == "quick" and args.mount and not keys)
    name = args.tier + " --all-steps" * args.all_steps + " --fault" * args.fault + " --mount" * args.mount
    print(f"\n{name}: {VERDICT[code]}")
    print(
        f"  {runner.passed} passed, {len(runner.failed)} failed, {len(runner.missing)} required tests not run; ", end=""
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
