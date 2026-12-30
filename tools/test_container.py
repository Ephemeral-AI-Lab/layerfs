#!/usr/bin/env python3
"""Run a tier of the tests in a container that has all they need.

  test_container.py default              before a merge: without mounts, with mounts, and
                                         the fault switches when the change reaches them
  test_container.py default --all-steps  the same with every step of the long tests; no
                                         merge asks for it
  test_container.py quick                after an edit
  test_container.py default --mount      only the tests that mount
  test_container.py load --jobs 2

It needs Docker and Python, on Linux or a Mac. It starts two containers, one for the tests
and a PostgreSQL, runs tools/run_tests.py in the first, and removes both at the end. The
build stays in a Docker volume, so the next run compiles only what changed;
`docker volume rm layerfs-test-work` frees it.

It ends as tools/run_tests.py does: PASS (exit 0), FAIL (1) or INCOMPLETE (2), the worst
of its parts.

  --name NAME   a second run beside another one: its own containers, and its own build in
                the volume layerfs-test_NAME-work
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
  one database for each worker,      tests take each other's locks, or meet what a stopped
    made anew for each run           run left
"""

import argparse
import fcntl
import hashlib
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
# without a password only for the container of the tests, whose address it is given
LOGINS = "local all all trust\nhost all postgres {0}/32 trust\nhost all all all scram-sha-256\nhost replication all {0}/32 trust\n"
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
        path.chmod(mode)
    return changed


def image():
    """The image of tools/test_container/Dockerfile, built when that file changed."""
    name = "layerfs-test:" + hashlib.sha256((IMAGE / "Dockerfile").read_bytes()).hexdigest()[:12]
    if subprocess.run(["docker", "image", "inspect", name], capture_output=True).returncode:
        docker("build", "-t", name, str(IMAGE))
    return name


def remove(name):
    """Removes the containers of the run `name`, by their label."""
    mine = f"label={LABEL}={name}"
    apart = {"start_new_session": True}  # a second Ctrl-C does not reach these
    if found := said("ps", "-aq", "--filter", mine, **apart).split():
        docker("rm", "-f", "-v", *found, stdout=subprocess.DEVNULL, **apart)


def volume(name):
    """The volume of the builds. `take` empties folders in it, so another's is refused."""
    work = f"{name}-work"
    if subprocess.run(["docker", "volume", "inspect", work], capture_output=True).returncode:
        docker("volume", "create", "--label", f"{LABEL}={name}", work, stdout=subprocess.DEVNULL)
    elif said("volume", "inspect", work, "--format", f'{{{{index .Labels "{LABEL}"}}}}') != name:
        raise SystemExit(f"the volume {work} is not one that this command made: remove it yourself, or use another `--name`")
    return work


def address(container):
    return said("inspect", container, "--format", "{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}")


def database(name):
    """Starts the PostgreSQL and answers its address."""
    pg = f"{name}-pg"
    words = [word for one in SETTINGS for word in ("-c", one)]
    docker(
        *("run", "-d", "--name", pg, "--label", f"{LABEL}={name}"),
        *("-e", "POSTGRES_HOST_AUTH_METHOD=trust", POSTGRES, *words),
        stdout=subprocess.DEVNULL,
    )
    until = time.monotonic() + 60
    # over TCP: the image first serves its own set-up, on the socket alone
    while subprocess.run(["docker", "exec", pg, "pg_isready", "-q", "-h", "127.0.0.1"], capture_output=True).returncode:
        if time.monotonic() > until:
            raise SystemExit(f"PostgreSQL did not start: docker logs {pg}")
        time.sleep(0.2)
    docker("exec", "-i", pg, "sh", "-c", "cat > $PGDATA/pg_hba.conf", input=LOGINS.format(address(name)), text=True)
    lines = [f"create extension if not exists {one};" for one in EXTENSIONS] + ["select pg_reload_conf();"]
    sql(name, "template1", lines)
    return address(pg)


def sql(name, base, lines):
    words = ["exec", "-i", f"{name}-pg", "psql", "-qX", "-v", "ON_ERROR_STOP=1", "-U", "postgres", "-d", base]
    docker(*words, input="\n".join(["set client_min_messages = warning;", *lines]), text=True, stdout=subprocess.DEVNULL)


def start(name):
    """Starts both containers and answers the runner's setting for PostgreSQL."""
    built = image()
    remove(name)
    work = volume(name)
    # `--init`: a first process that reaps what tests leave. No network of its own: the
    # resolver there is on the loopback, which a Sandbox refuses.
    docker(
        *("run", "-d", "--init", "--privileged", "--cgroupns", "private", "--name", name, "--label", f"{LABEL}={name}"),
        *("-v", f"{work}:/work", built, "sleep", "infinity"),
        stdout=subprocess.DEVNULL,
    )
    # what root built for the tests that mount goes back to the ordinary user here, so
    # also after a run that was stopped
    ready = (
        "mkdir -p /work/src /work/cargo /work/target/tmp /work/home /work/tmp; rm -rf /work/tmp/*; "
        f"find /work -xdev -uid 0 -exec chown -h {USER} {{}} +; chmod 1777 /work/tmp /work/target/tmp; "
        "for i in $(seq 0 63); do [ -e /dev/loop$i ] || mknod /dev/loop$i b 7 $i; done; "
        # a group with processes in it hands no controller down: they move to one below it
        "cd /sys/fs/cgroup && mkdir -p init && for p in $(cat cgroup.procs); do echo $p > init/cgroup.procs; done 2>/dev/null; "
        "for c in $(cat cgroup.controllers); do echo +$c > cgroup.subtree_control; done"
    )
    docker("exec", name, "sh", "-c", ready)
    return f"host={database(name)} port=5432 user=postgres dbname=DBNAME sslmode=disable"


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


def half(name, url, tier, jobs, mount, changed, fault=False, all_steps=False):
    """One run of the runner: as an ordinary user, or as root for the tests that mount."""
    sql(name, "postgres", [f"drop database if exists lfs_test_{n} with (force);\ncreate database lfs_test_{n};" for n in range(64)])
    words = ["exec", "-i", "-u", "0:0" if mount else USER, "-e", f"LAYERFS_TEST_POSTGRES_URL={url}", "-e", "LAYERFS_TEST_EXPECT_AMCHECK=1"]
    # one test closes the firewall for a moment: this one is the container's own
    words += ["-e", "LAYERFS_TEST_NETWORK_ALONE=1"] if mount else []
    words += ["-e", f"CARGO_BUILD_JOBS={os.environ.get('CARGO_BUILD_JOBS') or build_jobs(said('exec', name, 'cat', '/proc/meminfo'))}"]
    words += [name, "python3", "-B", "tools/run_tests.py", tier]
    words += [*(["--jobs", str(jobs)] if jobs else []), *(["--mount"] if mount else []), *(["--fault"] if fault else [])]
    words += ["--all-steps"] if all_steps else []
    words += [] if changed is None else ["--changed", "-"]
    return subprocess.run(["docker", *words], input=changed or "", text=True).returncode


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


def worst(codes):
    """FAIL (1) before INCOMPLETE (2) before PASS; docker's own refusals are a FAIL."""
    return 1 if set(codes) - {0, 2} else max(codes, default=1)


def title(mount, fault):
    return ("the fault switches, " if fault else "") + ("the tests that mount" if mount else "without mounts")


def main(given=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("tier", choices=["quick", "default", "load"])
    parser.add_argument("--name", default="")
    parser.add_argument("--keep", action="store_true")
    parser.add_argument("--mount", action="store_true", help="only the tests that mount FUSE")
    parser.add_argument("--all-steps", action="store_true", help="every step of the long tests, not their fixed lists")
    parser.add_argument("--jobs", type=int, help="tests at once, instead of what fits in the container")
    parser.add_argument("--changed", metavar="FILE", help="quick: a list of the changed files, `-` for stdin")
    args = parser.parse_args(given)
    if not re.fullmatch("[a-z0-9-]*", args.name):
        parser.error("--name takes a-z, 0-9 and -")
    if args.jobs is not None and not 1 <= args.jobs <= 64:
        parser.error("--jobs is 1 to 64: there are 64 databases")
    name = f"layerfs-test_{args.name}" if args.name else "layerfs-test"

    import ci_tests  # here: the container has this file alone

    import run_tests

    ci_tests.refuse_old_switches()
    changed = None
    try:  # git is here, not in the container
        if args.tier != "load":
            changed = "\n".join(run_tests.changed_files(args.changed, committed=args.tier == "default")[0])
    except SystemExit:
        if args.tier == "quick":
            raise
        print("git cannot say what changed here: the fault switches run too")

    lock = locked(name)
    # each ends in `finally`, not only Ctrl-C; one that is ignored (nohup) stays so
    stops = [stop for stop in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP) if signal.getsignal(stop) != signal.SIG_IGN]
    for stop in stops:
        signal.signal(stop, lambda number, _: sys.exit(128 + number))
    codes = {}
    try:
        url = start(name)
        fill(name)
        for fault in [False, True] if args.tier == "default" else [False]:
            for mount in [True] if args.mount else [False, True]:
                print(f"\n== {args.tier}, {title(mount, fault)}", flush=True)
                # a default run takes every test, whatever changed
                named = changed if fault or args.tier == "quick" else None
                codes[mount, fault] = half(name, url, args.tier, args.jobs, mount, named, fault, args.all_steps)
    finally:
        for stop in stops:
            signal.signal(stop, signal.SIG_IGN)
        if args.keep:
            print(f"left: docker exec -it {name} bash; PostgreSQL in {name}-pg")
        else:
            remove(name)
        os.close(lock)
    print()
    ran = f"{args.tier} --all-steps" if args.all_steps else args.tier
    for (mount, fault), code in codes.items():
        print(f"{ran}, {title(mount, fault)}: {run_tests.VERDICT[worst([code])]}")
    print(f"{ran}{' --mount' if args.mount else ''}: {run_tests.VERDICT[worst(codes.values())]}")
    return worst(codes.values())


if __name__ == "__main__":
    sys.exit(main())
