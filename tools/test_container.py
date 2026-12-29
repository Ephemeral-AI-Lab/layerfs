#!/usr/bin/env python3
"""Run a tier of the tests in a container that has all they need.

  test_container.py default              before a merge: both halves, without and with mounts
  test_container.py quick                after an edit
  test_container.py default --mount      only the tests that mount
  test_container.py load --jobs 2

It needs Docker and Python, on Linux or a Mac. It starts two containers, one for the tests
and a PostgreSQL, runs tools/run_tests.py in the first, and removes both at the end. The
build stays in a Docker volume, so the next run compiles only what changed;
`docker volume rm layerfs-test-work` frees it.

  --name NAME   a second run beside another one: its own containers, and its own build in
                the volume layerfs-test_NAME-work
  --record-dir DIR  export per-case timings to a new directory outside the source tree
  --benchmark-cpus A,B  pin both containers to two CPUs with 3 GiB for tests and 1 GiB for PostgreSQL
  --keep        leave the containers, to look into a failure; the next run replaces them

What it sets up, and what goes wrong without it:

  a first process that reaps         a test that waits until a process is gone fails
  builds and temporary files on      SQLite refuses the container's own file system
    a volume
  an ordinary user, and root only    LayerFS refuses to serve a mount as root, and root can
    for the tests that mount         write where a test expects a refusal
  as many build jobs as there is     Docker kills a compiler
    free memory for
  loop devices                       the full-disk tests skip themselves
  one database per worker per half, tests take each other's locks, or meet what a stopped
    made on a fresh server           run left
"""

import argparse
import fcntl
import hashlib
import json
import os
import re
import signal
import subprocess
import sys
import tarfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
IMAGE = Path(__file__).resolve().parent / "test_container"
LEFT_OUT = {".git", "target", "node_modules", "__pycache__"}
# All that this makes carries it, with the name of the run. Nothing else is ever removed.
LABEL = "layerfs.test-container"
USER = "1000:1000"
POSTGRES = "postgres:17@sha256:ff87138949ad9a46f32ff23bd6852b52ce024a13dffe9b4087be98292cdd3b4f"  # 17.11
# as tools/run_tests.py asks for it
SETTINGS = ("max_connections=300", "fsync=off", "max_wal_size=128MB", "min_wal_size=32MB", "shared_preload_libraries=pg_stat_statements")
LOGINS = "local all all trust\nhost all postgres all trust\nhost all all all scram-sha-256\nhost replication all all trust\n"
EXTENSIONS = ("amcheck", "pgstattuple", "pg_stat_statements")


def docker(*words, **more):
    return subprocess.run(["docker", *words], check=True, **more)


def said(*words, **more):
    return docker(*words, stdout=subprocess.PIPE, text=True, **more).stdout.strip()


def tree(root):
    """The files of the tree: as git knows them, or without git all but build output."""
    done = subprocess.run(["git", "-C", str(root), "ls-files", "-z", "-co", "--exclude-standard"], capture_output=True, text=True)
    if done.returncode == 0 and done.stdout:
        found = {root / name for name in done.stdout.split("\0") if name}
    else:
        print(f"git does not know {root}: every file goes to the container, but {', '.join(sorted(LEFT_OUT))}")
        found = set()
        for at, folders, names in os.walk(root):
            found.update(Path(at, name) for name in names)
            found.update(path for path in (Path(at, name) for name in folders) if path.is_symlink())
            folders[:] = [name for name in folders if name not in LEFT_OUT]
    # git still names the files of a folder that a link has replaced
    links = {path for path in found if path.is_symlink()}
    return sorted(path for path in found if path in links or path.is_file() and links.isdisjoint(path.parents))


def send(root, out):
    with tarfile.open(fileobj=out, mode="w|") as sent:
        for path in tree(root):
            sent.inodes.clear()  # each hard link goes as a file of its own
            sent.add(path, path.relative_to(root).as_posix(), recursive=False)


def take(source, root):
    """Makes `root` the tree of the archive `source`. A file whose content is the same keeps
    its time, whatever time the sender's has: cargo then builds what changed, and all of it."""
    new, changed = {}, 0
    with tarfile.open(fileobj=source, mode="r|") as sent:
        for item in sent:
            new[root / item.name] = (item.mode & 0o777, item.linkname if item.issym() else sent.extractfile(item).read())
    # first what goes, also a file where a folder comes and the reverse
    for at, folders, names in os.walk(root, topdown=False):
        for path in (Path(at, name) for name in names + folders):
            if path.is_dir() and not path.is_symlink():
                if not any(path.iterdir()):
                    path.rmdir()
            elif path not in new or path.is_symlink() != isinstance(new[path][1], str):
                path.unlink()
    for path, (mode, content) in new.items():
        path.parent.mkdir(parents=True, exist_ok=True)
        if isinstance(content, str):
            if not path.is_symlink() or os.readlink(path) != content:
                path.unlink(missing_ok=True)
                path.symlink_to(content)
            continue
        if not path.is_file() or path.read_bytes() != content:
            path.unlink(missing_ok=True)
            path.write_bytes(content)
            changed += 1
        if path.stat().st_mode & 0o777 != mode:
            path.chmod(mode)
    return changed


def image():
    """The image of tools/test_container/Dockerfile, built when that file changed."""
    name = "layerfs-test:" + hashlib.sha256((IMAGE / "Dockerfile").read_bytes()).hexdigest()[:12]
    if subprocess.run(["docker", "image", "inspect", name], capture_output=True).returncode:
        docker("build", "-t", name, str(IMAGE))
    return name


def remove(name):
    """Removes the containers and the network of the run `name`, by their label."""
    mine = f"label={LABEL}={name}"
    apart = {"start_new_session": True}  # a second Ctrl-C does not reach these
    if found := said("ps", "-aq", "--filter", mine, **apart).split():
        docker("rm", "-f", "-v", *found, stdout=subprocess.DEVNULL, **apart)
    if found := said("network", "ls", "-q", "--filter", mine, **apart).split():
        docker("network", "rm", *found, stdout=subprocess.DEVNULL, **apart)


def volume(name):
    """The volume of the builds. `take` empties folders in it, so another's is refused."""
    work = f"{name}-work"
    if subprocess.run(["docker", "volume", "inspect", work], capture_output=True).returncode:
        docker("volume", "create", "--label", f"{LABEL}={name}", work, stdout=subprocess.DEVNULL)
    elif said("volume", "inspect", work, "--format", f'{{{{index .Labels "{LABEL}"}}}}') != name:
        raise SystemExit(f"the volume {work} is not one that this command made: remove it yourself, or use another `--name`")
    return work


def limits(cpus, memory):
    """Share the CPU pair between containers. Equal memory and swap limits disable swap."""
    return ["--cpuset-cpus", cpus, "--memory", memory, "--memory-swap", memory] if cpus else []


def database(name, cpus=None):
    """Starts the PostgreSQL and answers its address."""
    pg = f"{name}-pg"
    words = [word for one in SETTINGS for word in ("-c", one)]
    docker(
        *("run", "-d", "--name", pg, "--label", f"{LABEL}={name}", "--network", name),
        *limits(cpus, "1g"),
        *("-e", "POSTGRES_HOST_AUTH_METHOD=trust", POSTGRES, *words),
        stdout=subprocess.DEVNULL,
    )
    until = time.monotonic() + 60
    # over TCP: the image first serves its own set-up, on the socket alone
    while subprocess.run(["docker", "exec", pg, "pg_isready", "-q", "-h", "127.0.0.1"], capture_output=True).returncode:
        if time.monotonic() > until:
            raise TimeoutError(f"PostgreSQL did not start: docker logs {pg}")
        time.sleep(0.2)
    docker("exec", "-i", pg, "sh", "-c", "cat > $PGDATA/pg_hba.conf", input=LOGINS, text=True)
    lines = [f"create extension if not exists {one};" for one in EXTENSIONS] + ["select pg_reload_conf();"]
    sql(name, "template1", lines)
    return said("inspect", pg, "--format", "{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}")


def sql(name, base, lines):
    words = ["exec", "-i", f"{name}-pg", "psql", "-qX", "-v", "ON_ERROR_STOP=1", "-U", "postgres", "-d", base]
    docker(*words, input="\n".join(["set client_min_messages = warning;", *lines]), text=True, stdout=subprocess.DEVNULL)


def worker_sessions(name):
    """Count connections to fresh worker databases, keeping this probe in postgres."""
    query = (
        "SELECT datname, sessions FROM pg_stat_database "
        "WHERE datname ~ '^(mount_)?lfs_test_[0-9]+$' ORDER BY datname"
    )
    lines = said("exec", f"{name}-pg", "psql", "-XAt", "-U", "postgres", "-d", "postgres", "-c", query)
    return {db: int(count) for db, count in (line.split("|") for line in lines.splitlines())}


def start(name, cpus=None):
    """Starts both containers and answers the runner's setting for PostgreSQL."""
    built = image()
    remove(name)
    work = volume(name)
    docker("network", "create", "--label", f"{LABEL}={name}", name, stdout=subprocess.DEVNULL)
    # `--init`: a first process that reaps what tests leave
    docker(
        *("run", "-d", "--init", "--privileged", "--name", name, "--label", f"{LABEL}={name}", "--network", name),
        *limits(cpus, "3g"),
        *("-v", f"{work}:/work", built, "sleep", "infinity"),
        stdout=subprocess.DEVNULL,
    )
    # what root built for the tests that mount goes back to the ordinary user here, so
    # also after a run that was stopped
    ready = (
        "mkdir -p /work/src /work/cargo /work/target/tmp /work/home /work/tmp; rm -rf /work/tmp/*; "
        f"find /work -xdev -uid 0 -exec chown -h {USER} {{}} +; chmod 1777 /work/tmp /work/target/tmp; "
        "for i in $(seq 0 63); do [ -e /dev/loop$i ] || mknod /dev/loop$i b 7 $i; done"
    )
    docker("exec", name, "sh", "-c", ready)
    began = time.monotonic()
    try:
        host = database(name, cpus)
    except (subprocess.CalledProcessError, TimeoutError) as error:
        print(f"INCOMPLETE: PostgreSQL setup failed: {error}", file=sys.stderr)
        raise SystemExit(2) from error
    print(f"PostgreSQL ready in {time.monotonic() - began:.2f}s", flush=True)
    return f"host={host} port=5432 user=postgres dbname=DBNAME sslmode=disable"


def fill(name):
    """Sends this tree into the container."""
    docker("cp", "-q", __file__, f"{name}:/opt/test_container.py")
    docker("exec", name, "chmod", "644", "/opt/test_container.py")
    code = "import sys; sys.path.insert(0, '/opt'); from test_container import *; "
    code += "print(take(sys.stdin.buffer, Path('/work/src')), 'files are new or changed')"
    with subprocess.Popen(["docker", "exec", "-i", "-u", USER, name, "python3", "-B", "-c", code], stdin=subprocess.PIPE) as into:
        send(ROOT, into.stdin)
    if into.returncode:
        raise SystemExit("the tree did not reach the container")


def build_jobs(meminfo):
    """One compiler for each 2 GB that is free: with one for each processor, Docker kills some."""
    free = int(re.search(r"MemAvailable:\s+(\d+) kB", meminfo)[1])
    return max(1, min(os.cpu_count() or 1, free // 2_000_000))


def half(name, url, tier, jobs, mount, changed, shared=False, record_dir=None, benchmark=False):
    """One run of the runner: as an ordinary user, or as root for the tests that mount."""
    # The runner replaces DBNAME with lfs_test_<worker>. Give each phase its own
    # names on this run's fresh server, even if the previous phase left sessions.
    if jobs is None:
        jobs = min(8, int(said("exec", name, "nproc")))
    prefix = "mount_" if mount else ""
    url = url.replace("DBNAME", f"{prefix}DBNAME")
    began = time.monotonic()
    try:
        sql(name, "postgres", [f"create database {prefix}lfs_test_{n};" for n in range(jobs)])
    except subprocess.CalledProcessError as error:
        print(f"INCOMPLETE: PostgreSQL worker setup failed: {error}", file=sys.stderr)
        return 2
    print(f"PostgreSQL: created {jobs} worker databases in {time.monotonic() - began:.2f}s", flush=True)
    words = ["exec", "-i", "-u", "0:0" if mount else USER, "-e", f"LAYERFS_TEST_POSTGRES_URL={url}", "-e", "LAYERFS_TEST_EXPECT_AMCHECK=1"]
    words += ["-e", f"LAYERFS_TEST_TURN={os.environ['LAYERFS_TEST_TURN']}"]
    # /proc/meminfo can describe the host even under a 3 GiB container limit.
    compilers = os.environ.get("CARGO_BUILD_JOBS") or (1 if benchmark else build_jobs(said("exec", name, "cat", "/proc/meminfo")))
    words += ["-e", f"CARGO_BUILD_JOBS={compilers}"]
    words += [name, "python3", "-B", "tools/run_tests.py", tier]
    words += ["--jobs", str(jobs), *(["--mount"] if mount else []), *([] if changed is None else ["--changed", "-"])]
    if shared:
        # /tmp is fresh for each invocation, outside the persistent /work volume.
        words += ["--mount-plan", "/tmp/layerfs-mount.json"]
    report = "mount.tsv" if mount else "ordinary.tsv"
    if record_dir:
        words += ["--record", f"/tmp/{report}"]
    code = subprocess.run(["docker", *words], input=changed or "", text=True).returncode
    if record_dir:
        copied = subprocess.run(["docker", "cp", f"{name}:/tmp/{report}", str(record_dir / report)])
        if copied.returncode and not code:
            return 2
    return code


def locked(name):
    """The lock of the run `name`, in one place for every user and every TMPDIR."""
    path = f"/tmp/{name}.lock"
    try:
        lock = os.open(path, os.O_RDONLY)
    except FileNotFoundError:
        lock = os.open(path, os.O_RDONLY | os.O_CREAT, 0o644)
        os.fchmod(lock, 0o644)  # whatever the umask
    try:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except OSError:
        raise SystemExit(f"a run with the name {name} is going on; `--name` starts another beside it") from None
    return lock


def main(given=None):
    parser = argparse.ArgumentParser(allow_abbrev=False, description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("tier", choices=["quick", "default", "load"])
    parser.add_argument("--name", default="")
    parser.add_argument("--keep", action="store_true")
    parser.add_argument("--mount", action="store_true", help="only the tests that mount FUSE")
    parser.add_argument("--jobs", type=int, help="tests at once")
    parser.add_argument("--changed", metavar="FILE", help="quick: a list of the changed files, `-` for stdin")
    parser.add_argument("--record-dir", type=Path, help="new directory for ordinary and mount timings")
    parser.add_argument("--benchmark-cpus", metavar="A,B", help="two logical Docker CPU IDs for the warm benchmark")
    args = parser.parse_args(given)
    if args.benchmark_cpus is not None:
        cpus = args.benchmark_cpus
        if not re.fullmatch(r"[0-9]+,[0-9]+", cpus) or len(set(map(int, cpus.split(",")))) != 2:
            parser.error("--benchmark-cpus takes two distinct CPU numbers, for example 0,1")
        if args.jobs not in (None, 2):
            parser.error("--benchmark-cpus uses two workers")
        args.jobs = 2
    if not re.fullmatch("[a-z0-9-]*", args.name):
        parser.error("--name takes a-z, 0-9 and -")
    if args.jobs is not None and not 1 <= args.jobs <= 64:
        parser.error("--jobs is 1 to 64")
    name = f"layerfs-test_{args.name}" if args.name else "layerfs-test"

    import ci_tests  # here: the container has this file alone

    changed = None
    if args.tier == "quick":  # git is here, not in the container
        import run_tests

        changed = "\n".join(run_tests.changed_files(args.changed)[0])
    # one turn for the whole run, also when the day ends in it
    turn = ci_tests.turn()
    os.environ["LAYERFS_TEST_TURN"] = "all" if turn is None else str(turn + 1)

    if args.record_dir:
        args.record_dir.mkdir(parents=True, exist_ok=False)
    started = time.monotonic()
    lock = locked(name)
    # each ends in `finally`, not only Ctrl-C; one that is ignored (nohup) stays so
    stops = [stop for stop in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP) if signal.getsignal(stop) != signal.SIG_IGN]
    for stop in stops:
        signal.signal(stop, lambda number, _: sys.exit(128 + number))
    codes = {}
    sessions = None
    try:
        url = start(name, args.benchmark_cpus)
        sync = time.monotonic()
        fill(name)
        print(f"startup {sync - started:.2f}s, source sync {time.monotonic() - sync:.2f}s", flush=True)
        for mount in [True] if args.mount else [False, True]:
            print(f"\n== {args.tier}, {'the tests that mount' if mount else 'without mounts'}", flush=True)
            codes[mount] = half(name, url, args.tier, args.jobs, mount, changed, not args.mount, args.record_dir, bool(args.benchmark_cpus))
        if args.record_dir:
            try:
                sessions = worker_sessions(name)
                print(f"PostgreSQL worker sessions: {sum(sessions.values())}", flush=True)
            except (subprocess.CalledProcessError, ValueError) as error:
                print(f"PostgreSQL session count unavailable: {error}", file=sys.stderr)
    finally:
        for stop in stops:
            signal.signal(stop, signal.SIG_IGN)
        stopping = time.monotonic()
        if args.keep:
            print(f"left: docker exec -it {name} bash; PostgreSQL in {name}-pg")
        else:
            remove(name)
        os.close(lock)
        finished = time.monotonic()
        print(f"cleanup {finished - stopping:.2f}s, total {finished - started:.2f}s", flush=True)
    if args.record_dir:
        summary = {
            "tier": args.tier,
            "turn": os.environ["LAYERFS_TEST_TURN"],
            "jobs_requested": args.jobs,
            "benchmark_cpus": args.benchmark_cpus,
            "postgres_sessions": sessions,
            "elapsed_seconds": finished - started,
            "exit_codes": {"mount" if mount else "ordinary": code for mount, code in codes.items()},
        }
        (args.record_dir / "run.json").write_text(json.dumps(summary, indent=2) + "\n", encoding="utf-8")
    for mount, code in codes.items():
        status = {0: "passed", 2: "INCOMPLETE"}.get(code, "FAILED")
        print(f"{args.tier}, {'the tests that mount' if mount else 'without mounts'}: {status}")
    print(f"the same long tests again: LAYERFS_TEST_TURN={os.environ['LAYERFS_TEST_TURN']}")
    if any(code not in (0, 2) for code in codes.values()):
        return 1
    return max(codes.values())


if __name__ == "__main__":
    sys.exit(main())
