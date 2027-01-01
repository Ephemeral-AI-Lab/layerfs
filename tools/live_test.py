#!/usr/bin/env python3
"""Try LayerFS on one real place, which the test container cannot stand for (docs/develop/test-speed.md).

  live_test.py mac-nfs | docker | lima | apple-container | wsl2  [--build <folder>]
  live_test.py --for <changed file>...       which places a change needs

<folder> is a release (`bin/`, `bundle/`) or cargo's `target/debug`; without it, the `layerfs` on PATH.
It makes a project in a LayerFS home of its own, mounts it, writes, commits, unmounts, mounts it again
and reads the same bytes back. The last line says PASS (exit 0), FAIL (1) or NOT RUN (2), and why.

All it makes is in one new folder `lfs-live-<...>` or carries the id of the home in it. It removes only
that, also after Ctrl-C. After `kill -9` it cannot: the next run names what is left and how to remove it.
What a machine loads for every home stays, as the image `layerfs-cache/sandbox:<hash>` in Docker.
"""

import argparse
import contextlib
import json
import os
import platform
import re
import shlex
import shutil
import signal
import subprocess
import sys
import tempfile
import time
from pathlib import Path

MAC = sys.platform == "darwin"
TMP = Path("/tmp" if MAC else "/var/tmp").resolve()  # on Linux /tmp may be memory, where no Store goes
OWN = {"HOME": "user", "TMPDIR": "tmp", "LAYERFS_ROOT": "root"}
HOST = "macos-host" if MAC else "linux-host"
VERSION, WINDOWS = Path("/proc/version"), Path("/mnt/c/Users/Public")
# What the provider of a machine holds: how to list it all, and how to remove what is called NAME.
KEPT = {
    "docker": (
        "docker ps -a --format {{.Names}}; docker volume ls --format {{.Name}}",
        "docker rm -f -v NAME; docker volume rm NAME-data",
    ),
    "lima": ("limactl list --quiet", "limactl delete --force NAME"),  # its disk is in the folder of the run
    "apple-container": (
        "container list --all --quiet; container volume list --quiet",
        "container delete --force NAME; container volume delete NAME-data",
    ),
}
# The changed files that ask for a place before a merge; `wsl2` is for a release.
MACHINE = "control/crates/layerfs-machine/src/platform/"
NEEDS = {
    "mac-nfs": (
        "engine/crates/layerfs-nfs/src/",
        "engine/crates/layerfs-vfs/src/",
        "engine/crates/layerfs-daemon/src/application/startup/",
        "engine/crates/layerfs-daemon/src/workspace/",
        f"{MACHINE}host/",
        "engine/crates/layerfs-os/src/",
        "control/crates/layerfs-sandbox/src/",
    ),
    "docker": (
        *(f"{MACHINE}{name}" for name in ("docker/", "adapter.rs", "available.rs", "dispatch.rs", "error.rs", "mod.rs")),
        "control/crates/layerfs-machine/src/setup/",
        "control/crates/layerfs-machine/src/lifecycle/",
        "control/crates/layerfs-machine/src/route/",
        "control/crates/layerfs-sandbox/src/backend/namespaces/",
        "control/crates/layerfs-sandbox/src/image/",
        "control/crates/layerfs-sandbox/src/bin/",
        "control/crates/layerfs-sandbox/src/deploy.rs",
        "api/crates/layerfs-api/src/worker/",
        "tools/linux_bundle.py",
    ),
    "lima": (f"{MACHINE}lima/",),
    "apple-container": (f"{MACHINE}apple_container/",),
}
WORK = """echo more >> readme.txt; echo new > new.txt; chmod 755 new.txt; mkdir deep
head -c 300000 /dev/zero | tr '\\000' x > deep/big.txt
mv moves.txt deep/moved.txt; rm goes.txt; ln -s new.txt link
"""
LOOK = "export LC_ALL=C; find . | sort; find . -type f -perm -100; readlink link; find . -type f | sort | xargs cksum\n"


class Failed(Exception): ...  # LayerFS did not do what it promises


class NotRun(Exception): ...  # this place is not here


def call(words, env=None, seconds=60):
    """What a command printed. It goes to a file, for a daemon that the command starts keeps a pipe open."""
    with tempfile.TemporaryFile() as out:
        streams = {"stdin": subprocess.DEVNULL, "stdout": out, "stderr": out}
        run = subprocess.Popen([*map(str, words)], env=env, start_new_session=True, **streams)
        try:
            code = run.wait(seconds)
        except BaseException as error:  # too long, or Ctrl-C: end what this call started
            for sent in (signal.SIGTERM, signal.SIGKILL):
                with contextlib.suppress(OSError, subprocess.TimeoutExpired):
                    os.killpg(run.pid, sent)
                    run.wait(5)
            raise Failed(str(error)) if isinstance(error, subprocess.TimeoutExpired) else error
        out.seek(0)
        text = out.read().decode(errors="replace")
    if code:
        raise Failed(f"`{shlex.join(map(str, words))[:200]}` ended with {code}: {text.strip()[-2000:]}")
    return text


class Run:
    def __init__(self, place, program, engine):
        self.place, self.program, self.name, self.undo = place, program, None, []
        self.folder = Path(tempfile.mkdtemp(prefix="lfs-live-", dir=TMP))
        self.mount, self.folders = self.folder / "mount", [self.folder]
        for name in (*OWN.values(), "mount", "data"):
            (self.folder / name).mkdir()
        # nothing else of the caller's settings; the daemon of a host mount ends itself after 2 s without work
        self.env = {name: os.environ[name] for name in ("PATH", "USER", "LANG") if name in os.environ}
        self.env |= {"LAYERFS_CALLER": "user_live_test", "LAYERFS_TEST_HOST_IDLE_MS": "2000"}
        self.env |= {"DOCKER_HOST": engine} if engine else {}
        self.env |= {name: f"{self.folder}/{to}" for name, to in OWN.items()}
        self.later(f"{'umount -f' if MAC else 'fusermount3 -uz'} {self.mount}")
        self.later(f"{shlex.quote(str(program))} machine stop {HOST}")  # its worker, if a call started one

    def later(self, line):
        """Notes how to undo a step before it is made: for `clean`, and for a person if this is killed."""
        self.undo.append(line)
        exports = [f"export {name}={shlex.quote(value)}" for name, value in self.env.items()]
        last = f"mount | grep -F ' {self.folder}/' || rm -rf {self.folder}"
        new = self.folder / "undo.new"  # so that a kill leaves the old file or the new one, whole
        new.write_text("\n".join([f"# process {os.getpid()}", *exports, *self.undo, last, ""]))
        new.replace(self.folder / "undo.sh")

    def layerfs(self, *words, root=None):
        env = {**self.env, **({"LAYERFS_ROOT": root} if root else {})}
        said = call([self.program, *words, "--json"], env, 1500)  # a VM may download its system
        # the answer is the last line: a call planned for removal says so before it
        return json.loads(said.strip().rpartition("\n")[2] or "{}")

    def left(self, kind=""):
        """What is there of this run: lines of the processes, the mounts and what the provider holds."""
        text = call(["sh", "-ec", ("ps -axEwwo pid=,command=" if MAC else "ps axeww -o pid=,args=") + "; mount"])
        text += call(["sh", "-ec", KEPT[self.place][0]], self.env) if self.name else ""
        ours = [line for line in text.splitlines() if str(self.folder) in line or self.name and self.name in line]
        return [line.strip()[:150] for line in ours if kind in line]

    def clean(self):
        """Undoes each step, and answers what is left after 30 s; also when nobody could say."""
        for line in self.undo:  # each is tried; after a run that passed most have nothing to do
            with contextlib.suppress(Failed):
                call(["sh", "-c", line], self.env, 120)
        until, left = time.monotonic() + 30, ["?"]
        while left and time.monotonic() < until:
            time.sleep(0.1)
            try:
                left = self.left()
            except Failed as error:
                left = [f"unknown: {error}"]
        for folder in [] if left else self.folders:
            shutil.rmtree(folder, ignore_errors=True)
        left += [str(folder) for folder in self.folders if folder.exists()]
        return left and [*left, f"end such processes with `kill`; for the rest: sh {self.folder}/undo.sh"]


def available(place, build):
    """`(program, address of Docker)`; raises why this place is not here."""
    found = [build / "bin/layerfs", build / "layerfs"] if build else [Path(shutil.which("layerfs") or "layerfs")]
    program = next((path.resolve() for path in found if path.is_file()), Path("none/none"))
    wsl, host, engine = place == "wsl2", place not in KEPT, ""
    windows = VERSION.is_file() and re.search("microsoft|wsl", VERSION.read_text(), re.I)
    for missing, why in (
        (wsl and not windows, "this is not WSL2: run it inside WSL2 on a Windows computer"),
        (wsl and not (os.path.exists("/dev/fuse") and shutil.which("fusermount3")), "no /dev/fuse or no fusermount3"),
        (not wsl and place != "docker" and not MAC, "it needs a Mac"),
        (place == "apple-container" and platform.machine() != "arm64", "it needs a Mac with Apple silicon"),
        (host and os.geteuid() == 0, "a host mount is for an ordinary user, not root"),
        (not program.is_file(), f"no `layerfs` in {build or 'PATH'}: name a build with --build"),
        (place == "mac-nfs" and not program.with_name("layerfs-daemon").is_file(), "no layerfs-daemon beside it"),
        (
            place != "mac-nfs" and not [*program.parent.parent.glob("bundle/linux-*/bundle.json")],
            f"no Linux bundle beside {program.parent}: `python3 tools/linux_bundle.py seal` makes it",
        ),
    ):
        if missing:
            raise NotRun(why)
    try:
        if not host:
            call(["sh", "-ec", KEPT[place][0]], seconds=20)
        if place == "docker":  # the one of this user's settings, which the run does not see
            engine = call("docker context inspect --format {{.Endpoints.docker.Host}}".split()).strip()
        return program, engine
    except Failed as error:
        raise NotRun(f"{place} does not answer: {error}") from None


def others():
    """Only names what a killed run left, for this run did not make it. Own folders only."""
    for folder in TMP.glob("lfs-live-*"):
        undo = folder / "undo.sh"
        with contextlib.suppress(OSError, ValueError):  # it is gone by now, or not readable
            if all(path.lstat().st_uid == os.getuid() and not path.is_symlink() for path in (folder, undo)):
                process = undo.read_text().partition("\n")[0]
                print(f"another run left {folder} ({process}); if that has ended, remove it all: sh {undo}")


def round_trip(run, step):
    place, host, where = run.place, run.place not in KEPT, ["--host", "--path", run.mount]
    step("a new home")
    if (home := run.layerfs("home", "init").get("home")) != f"{run.folder}/root/home":
        raise Failed(f"refused: layerfs uses the home {home}, not one of this run")
    if not host:
        step("the machine and a Sandbox")
        machine, where = "docker" if place == "docker" else "live", ["--sandbox", "b"]
        key = re.fullmatch("[0-9a-f]{32}", json.loads(Path(home, "layerfs.json").read_text())["id"]).group()
        run.name = f"layerfs-{key[:16]}-{machine}"
        run.later(KEPT[place][1].replace("NAME", run.name))
        cache = Path.home() / "Library/Caches/lima"
        if place == "lima" and cache.is_dir():  # or each run downloads 600 MB
            (run.folder / "user/Library/Caches").mkdir(parents=True)
            (run.folder / "user/Library/Caches/lima").symlink_to(cache)
        run.layerfs("machine", *(["start", machine] if place == "docker" else ["create", machine, place]))
        if not run.left(run.name):
            raise Failed(f"the machine is not called {run.name}: this script would not see it left")
        run.layerfs("sandbox", "create", "b", "--machine", machine)
    step("a project and a Branch")
    for name in ("readme.txt", "moves.txt", "goes.txt"):
        (run.folder / "data" / name).write_text(f"{name}\n")
    run.layerfs("store", "create", "t", *([] if host else ["--machine", machine]))
    run.layerfs("project", "init", "t/p", run.folder / "data")
    run.layerfs("branch", "fork", "t/p", "w", "main")

    def in_folder(folder, script):  # an ordinary program, which knows nothing of LayerFS
        return call(["sh", "-c", f'set -e; cd "$0"\n{script}', folder], run.env, 120)

    expected = in_folder(run.folder / "data", WORK + LOOK)  # what a plain folder holds after the same work
    for name, script in (("write", WORK + LOOK), ("read", LOOK)):
        step(f"mount and {name}")
        space = run.layerfs("workspace", "mount", "t/p", "w", "--name", name, *where)["workspace"]
        if host and not run.left(f" on {run.mount} "):
            raise Failed(f"nothing is mounted at {run.mount}")
        inside = in_folder(run.mount, script) if host else run.layerfs("workspace", "exec", space, script).get("stdout")
        if inside != expected:
            raise Failed(f"the mount holds\n{inside}\nand a plain folder after the same work\n{expected}")
        if name == "write" and not run.layerfs("workspace", "commit", space, "-m", "live").get("commit"):
            raise Failed("the Commit has no id")
        once_free(run, "workspace", "unmount", space)
        if run.left(f" on {run.mount} "):
            raise Failed(f"still mounted at {run.mount}")
    if place == "wsl2":
        step("a home on a Windows drive")
        windows_drive(run)
    step("remove")
    if not host:
        run.layerfs("sandbox", "remove", "b")
    once_free(run, "store", "remove", "t")
    if not host:  # of the docker machine LayerFS keeps the container and the data: `clean` removes them
        run.layerfs("machine", "stop" if place == "docker" else "remove", machine)
        if place != "docker" and (left := run.left(run.name)):
            raise Failed(f"`machine remove` left {left}")


def once_free(run, *words):
    """On a host a call may have to wait: about one time in 20 a program of the Mac still looks into a new
    file, and a daemon ends itself after 2 s without work. Something that stays busy is a failure."""
    for again in range(25, -1, -1):
        try:
            return run.layerfs(*words)
        except Failed as error:
            if run.place in KEPT or not re.search('"(Busy|InUse)"', str(error)) or not again:
                raise
            time.sleep(0.2)


def windows_drive(run):
    """docs/install/windows-wsl2.md, part 5: `store create` refuses a home there, with the reason."""
    try:
        folder = tempfile.mkdtemp(prefix="lfs-live-", dir=WINDOWS)
        run.folders.append(Path(folder))
    except OSError as error:
        raise NotRun(f"the round trip passed, but not the check of a Windows drive: {error}") from None
    run.later(f"rm -rf {folder}")
    try:
        run.layerfs("home", "init", root=folder)
        run.layerfs("store", "create", "t", root=folder)
    except Failed as error:
        if "is on a 9p filesystem" in str(error):
            return
        raise
    raise Failed(f"a Store was made in {folder}: the docs promise a refusal")


def live(place, build):
    run, now, began = None, "look around", time.monotonic()

    def step(name):
        nonlocal now
        now = name
        print(f"  {time.monotonic() - began:5.1f} s  {name}", flush=True)

    for number in (signal.SIGTERM, signal.SIGHUP):
        signal.signal(number, signal.default_int_handler)
    try:
        others()
        program, engine = available(place, build)
        print(f"{place}: {program}, commit {json.loads(call([program, '--version', '--json']))['commit']}", flush=True)
        run = Run(place, program, engine)
        round_trip(run, step)
        step("clean up")
        code, why = 0, f"the same bytes came back and all it made is gone, {time.monotonic() - began:.0f} s"
    except NotRun as error:
        code, why = 2, str(error)
    except KeyboardInterrupt:
        code, why = 2, f"stopped at `{now}`"
    except Exception as error:  # also an answer of another shape
        code, why = 1, f"at `{now}`: {error if isinstance(error, Failed) else repr(error)}"
    for number in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP):
        signal.signal(number, lambda *_: None)  # a second Ctrl-C does not stop the clean-up
    if run and (left := run.clean()):
        code, why = 1, "\n  LEFT: ".join([why, *left])
    return code, why


def places_for(files):
    """`[(place, the changed files that ask for it)]`."""
    asked = [(place, [file for file in files if file.startswith(paths)]) for place, paths in NEEDS.items()]
    return [(place, found) for place, found in asked if found]


def main(given=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("place", nargs="?", choices=["mac-nfs", *KEPT, "wsl2"])
    parser.add_argument("--build", type=Path, metavar="FOLDER")
    parser.add_argument("--for", dest="files", nargs="+", metavar="FILE")
    args = parser.parse_args(given)
    if bool(args.place) == bool(args.files):
        parser.error("name one place, or the changed files with --for")
    if args.files:
        lines = [f"{place} ({files[0]}): python3 tools/live_test.py {place}" for place, files in places_for(args.files)]
        print("\n".join(lines or ["no place is listed for these files"]))
        return 0
    code, why = live(args.place, args.build)
    print(f"{args.place}: {('PASS', 'FAIL', 'NOT RUN')[code]}, {why}")
    return code


if __name__ == "__main__":
    sys.exit(main())
