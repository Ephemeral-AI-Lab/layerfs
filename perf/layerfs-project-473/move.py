#!/usr/bin/env python3
"""Linux SQLite Init and round-trip move via a loopback LayerFS worker.
Usage: move.py MAIN CHANGE MAIN_COMMIT CHANGE_COMMIT MIB
HOME must be on an ext4, btrfs or XFS scratch volume.
"""
from contextlib import contextmanager
import hashlib
import json
import os
from pathlib import Path
import random
import resource
import secrets
import signal
import socket
from statistics import median
import subprocess
import sys
import select
import tempfile
import time


def stop_host_workers(root):
    expected = b"LAYERFS_ROOT=" + os.fsencode(root / "home")
    for proc in Path("/proc").glob("[0-9]*"):
        try:
            command = (proc / "cmdline").read_bytes().split(b"\0")
            if command[1:3] != [b"worker", b"--host"]:
                continue
            fd = os.pidfd_open(int(proc.name))
            try:
                if expected not in (proc / "environ").read_bytes().split(b"\0"):
                    continue
                signal.pidfd_send_signal(fd, signal.SIGTERM)
                poll = select.poll()
                poll.register(fd, select.POLLIN)
                if not poll.poll(2000):
                    raise RuntimeError("private worker did not terminate")
            finally:
                os.close(fd)
        except (FileNotFoundError, ProcessLookupError, PermissionError):
            continue


def digest(path):
    with path.open("rb") as f:
        return hashlib.file_digest(f, "sha256").digest()


@contextmanager
def loopback(binary, scratch, env, home):
    guest = scratch / "worker"
    key = scratch / "key"
    token = secrets.token_hex(16)
    key.write_text(token + "\n")
    key.chmod(0o600)
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        target = listener.getsockname()
        address = "%s:%d" % target
    worker_env = dict(env, LAYERFS_WORKER_LISTEN=address, LAYERFS_WORKER_SECRET=str(key),
                      LAYERFS_WORKER_ROOT=str(guest))
    worker = subprocess.Popen([binary, "worker"], env=worker_env, stdout=subprocess.DEVNULL)
    try:
        deadline = time.monotonic() + 5
        while True:
            try:
                with socket.create_connection(target, timeout=1):
                    break
            except OSError:
                if worker.poll() is not None or time.monotonic() >= deadline:
                    raise
                time.sleep(.02)
        machine = home / "machine/docker"
        for name, data in [
            ("record", dict(name="docker", platform="docker", state="running",
                            vm_name="layerfs-00000000-docker")),
            ("worker", dict(address=address, secret=token)),
        ]:
            record = machine / (name + ".json")
            record.write_text(json.dumps(data))
            record.chmod(0o600)
        yield worker
    finally:
        worker.terminate()
        try:
            worker.wait(timeout=3)
        except subprocess.TimeoutExpired:
            worker.kill()
            worker.wait()


def evict(path):
    """Write back and evict only this sample's source. Reject resident pages."""
    import ctypes
    import mmap
    with path.open('rb') as f:
        os.fsync(f.fileno())
        os.posix_fadvise(f.fileno(), 0, 0, os.POSIX_FADV_DONTNEED)
        with mmap.mmap(f.fileno(), 0, access=mmap.ACCESS_COPY) as view:
            pages = (len(view) + mmap.PAGESIZE - 1) // mmap.PAGESIZE
            present = (ctypes.c_ubyte * pages)()
            addr = ctypes.addressof(ctypes.c_char.from_buffer(view))
            if ctypes.CDLL(None).mincore(ctypes.c_void_p(addr), ctypes.c_size_t(len(view)), present):
                raise RuntimeError('mincore failed')
            if any(page & 1 for page in present):
                raise RuntimeError(f'could not evict {path}')


def sample(binary, scratch, source):
    root = scratch / "cli"
    guest = scratch / "worker"
    env = dict(os.environ, LAYERFS_ROOT=str(root))
    home = root / "home"

    def call(*args, data=None):
        p = subprocess.run([binary, *args, "--json"], env=env, capture_output=True,
                           text=True, input=data, timeout=60)
        if p.returncode:
            raise RuntimeError((args, p.returncode, p.stderr))
        return json.loads(p.stdout)

    call("home", "init")
    try:
        with loopback(binary, scratch, env, home) as worker:
            call("store", "create", "s")
            evict(source / "data")
            start = time.monotonic()
            head = call("project", "init", "s/p", str(source))["commit"]
            init_ms = 1000 * (time.monotonic() - start)
            local = home / "store/s/store.sqlite"
            remote = guest / "store/s/store.sqlite"
            proc = Path("/proc") / str(worker.pid)

            def cpu():
                usage = resource.getrusage(resource.RUSAGE_CHILDREN)
                fields = (proc / "stat").read_text().rsplit(")", 1)[1].split()
                return (usage.ru_utime + usage.ru_stime +
                        (int(fields[11]) + int(fields[12])) / os.sysconf("SC_CLK_TCK"))

            evict(local)
            before = cpu()
            start = time.monotonic()
            call("store", "move", "s", "docker")
            middle = time.monotonic()
            if not remote.is_file() or local.exists():
                raise RuntimeError("target not installed or source not retired")
            evict(remote)
            resume = time.monotonic()
            call("store", "move", "s", "linux-host")
            finish = time.monotonic()
            cpu_ms = 1000 * (cpu() - before)
            rss = {s.split(":")[0]: int(s.split()[1]) for s in (proc / "status").read_text().splitlines()
                   if s.startswith(("VmRSS:", "VmHWM:"))}
            if remote.exists() or call("branch", "get", "s/p", "main")["commit"] != head:
                raise RuntimeError("move left source or changed head")
            out = scratch / "out"
            call("project", "export", "s/p", str(out), "--branch", "main")
            if digest(out / "data") != digest(source / "data"):
                raise RuntimeError("export changed payload")
            return dict(init_ms=init_ms, push_ms=1000*(middle-start), pull_ms=1000*(finish-resume),
                        move_ms=1000*((middle-start)+(finish-resume)), move_cpu_ms=cpu_ms, store_bytes=local.stat().st_size,
                        worker_idle_kib=rss["VmRSS"], worker_peak_kib=rss["VmHWM"])
    finally:
        stop_host_workers(root)


def deadline(*_):
    raise TimeoutError("benchmark deadline")


def main(a, b, base, head, mib):
    signal.signal(signal.SIGALRM, deadline)
    signal.alarm(110 if int(mib) < 1024 else 600)
    rows = [[], []]
    with tempfile.TemporaryDirectory(dir=os.environ["HOME"]) as directory:
        root = Path(directory)
        source = root / "input"
        source.mkdir()
        rng = random.Random(473)
        with (source / "data").open("wb") as output:
            for _ in range(int(mib)):
                output.write(rng.randbytes(1 << 20))
        for order in [(0, 1), (1, 0), (0, 1)]:
            for side in order:
                with tempfile.TemporaryDirectory(dir=root) as folder:
                    rows[side].append(sample((a, b)[side], Path(folder), source))
    signal.alarm(0)
    result = dict(commits=[base, head], mib=int(mib), pairs=list(zip(*rows)),
                  medians=[{k: round(median(row[k] for row in group), 3)
                            for k in group[0]} for group in rows])
    print(json.dumps(result))


if __name__ == "__main__":
    main(*sys.argv[1:])
