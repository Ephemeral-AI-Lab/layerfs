"""Linux CLI/worker benchmark. See the accompanying result for the tested commits."""
import concurrent.futures
import contextlib
import hashlib
import json
import os
import random
import secrets
import signal
import socket
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path


def call(exe, env, *args):
    proc = subprocess.run([exe, *args], env=env, capture_output=True, timeout=25)
    if proc.returncode:
        raise RuntimeError((args, proc.stderr[:600], proc.stdout[:300]))
    return proc.stdout


@contextlib.contextmanager
def guest(exe, env, root):
    # Same loopback guest worker fixture as tests/standalone/worker_memory.rs.
    machine = root / "home/machine/docker"
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        address = sock.getsockname()
    endpoint = "%s:%d" % address
    secret = secrets.token_hex(24)
    key = root / "secret"
    key.write_text(secret + "\n")
    key.chmod(0o600)
    record = machine / "record.json"
    record.write_text(json.dumps(dict(json.loads(record.read_text()), state="running")))
    info = machine / "worker.json"
    info.write_text(json.dumps(dict(address=endpoint, secret=secret)))
    info.chmod(0o600)
    limits = (f"glibc.malloc.arena_max={max(8, len(os.sched_getaffinity(0)))}:"
              "glibc.malloc.mmap_threshold=8388608:glibc.malloc.trim_threshold=524288:"
              "glibc.malloc.tcache_count=16")
    settings = dict(env, LAYERFS_WORKER_LISTEN=endpoint, LAYERFS_WORKER_SECRET=str(key),
                    LAYERFS_WORKER_ROOT=str(root / "data"), GLIBC_TUNABLES=limits)
    worker = subprocess.Popen([exe, "worker"], env=settings, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        end = time.monotonic() + 8
        while True:
            try:
                with socket.create_connection(address, timeout=1):
                    break
            except OSError:
                if worker.poll() is not None or time.monotonic() > end:
                    raise
                time.sleep(0.01)
        yield worker.pid
    finally:
        worker.kill()
        worker.wait()


@contextlib.contextmanager
def host(exe, env, root):
    call(exe, env, "machine", "start", "linux-host")
    try:
        call(exe, env, "file", "read", "s/p", "main", "/seed")
        for path in Path("/proc").glob("[0-9]*/exe"):
            try:
                if path.resolve() == exe and str(root).encode() in (path.parent / "environ").read_bytes():
                    yield int(path.parent.name)
                    return
            except (PermissionError, FileNotFoundError, ProcessLookupError):
                continue
        raise RuntimeError("host worker not found")
    finally:
        call(exe, env, "machine", "stop", "linux-host")


def status(pid, field):
    for line in Path(f"/proc/{pid}/status").read_text().splitlines():
        if line.startswith(field + ":"):
            return int(line.split()[1]) / 1024
    raise RuntimeError(field)


def invoke(exe, env, args):
    with tempfile.TemporaryFile() as out:
        actions = [(os.POSIX_SPAWN_DUP2, out.fileno(), n) for n in (1, 2)]
        pid = os.posix_spawn(exe, [exe, *args], env, file_actions=actions)
        _, code, usage = os.wait4(pid, 0)
        out.seek(0)
        data = out.read()
        if code:
            raise RuntimeError((args, data[:500]))
        return data, 1000 * (usage.ru_utime + usage.ru_stime), usage.ru_maxrss / 1024


def sample(exe, case, payload):
    with tempfile.TemporaryDirectory(dir=Path.home()) as home:
        root = Path(home)
        env = dict(os.environ, LAYERFS_ROOT=home, LAYERFS_CALLER="codex_510a72", TMPDIR=home)
        seed = root / "seed"
        seed.mkdir()
        (seed / "seed").write_text("content\n")
        call(exe, env, "home", "init")
        local = case.startswith("read")
        if local:
            call(exe, env, "store", "create", "s")
            call(exe, env, "project", "init", "s/p", seed)
        with (host if local else guest)(exe, env, root) as pid:
            if not local:
                call(exe, env, "store", "create", "s", "--machine", "docker")
                call(exe, env, "project", "init", "s/p", seed)
                call(exe, env, "branch", "fork", "s/p", "work", "main")
            workers = 4 if case == "read4" else 1
            count = {"read1": 40, "read4": 40, "small": 12, "medium": 5, "large": 1,
                     "burst": 8, "export": 1, "verify": 1}[case]

            def write(i):
                return ["file", "write", "s/p", "work", f"/item{i}", "--create",
                        "--from", str(payload), "--json"]

            if case in ("export", "verify"):
                call(exe, env, *write(0))
            out = root / "out"
            read = ["file", "read", "s/p", "main", "/seed"]
            if local:
                expected = call(exe, env, *read)
                assert b"content" in expected
            rss = status(pid, "VmRSS")
            clock = (~pid << 3) | 2  # Linux per-process CPU clock, all threads.
            cpu0 = time.clock_gettime_ns(clock)
            start = time.perf_counter_ns()
            trend = []
            if local:
                with concurrent.futures.ThreadPoolExecutor(workers) as pool:
                    rows = list(pool.map(lambda _: invoke(exe, env, read), range(count)))
                assert all(row[0] == expected for row in rows)
            elif case == "export":
                rows = [invoke(exe, env, ["project", "export", "s/p", str(out), "--branch", "work"])]
            elif case == "verify":
                rows = [invoke(exe, env, ["store", "verify", "s", "--json"])]
                assert json.loads(rows[0][0])
            else:
                rows = []
                for i in range(count):
                    rows.append(invoke(exe, env, write(i)))
                    if case == "burst":
                        trend.append(status(pid, "VmRSS"))
                assert all(json.loads(row[0])["commit"] for row in rows)
            elapsed = (time.perf_counter_ns() - start) / 1e6
            worker = (time.clock_gettime_ns(clock) - cpu0) / 1e6
            caller = sum(row[1] for row in rows)
            result = dict(time_ms=elapsed / count, cpu_ms=(worker + caller) / count,
                          caller_cpu_ms=caller / count, worker_cpu_ms=worker / count,
                          caller_peak_mib=max(row[2] for row in rows),
                          worker_peak_mib=status(pid, "VmHWM"), worker_start_mib=rss,
                          worker_end_mib=status(pid, "VmRSS"))
            if case == "burst":
                time.sleep(10)
                result["idle_10s_mib"] = status(pid, "VmRSS")
                result.update({f"after_{i+1}_mib": x for i, x in enumerate(trend)})
            if not local:
                if case != "export":
                    call(exe, env, "project", "export", "s/p", out, "--branch", "work")
                digest = hashlib.file_digest
                with payload.open("rb") as f:
                    target = digest(f, "sha256").digest()
                for i in range(count):
                    with (out / f"item{i}").open("rb") as f:
                        assert digest(f, "sha256").digest() == target
                assert (out / "seed").read_bytes() == b"content\n"
            return {key: round(value, 4) for key, value in result.items()}


def main():
    signal.signal(signal.SIGALRM, lambda *_: sys.exit("120 s limit"))
    signal.alarm(119)
    a, b, base, change, case = sys.argv[1:]
    builds = [Path(x).resolve() for x in (a, b)]
    size = {"small": 1024, "medium": 1 << 20, "large": 100 << 20, "burst": 1 << 20,
            "verify": 8 << 20, "export": 16 << 20}.get(case, 0)
    pairs = []
    with tempfile.TemporaryDirectory(dir=Path.home()) as folder:
        payload = Path(folder) / "input"
        rng = random.Random(510)
        with payload.open("wb") as f:
            for offset in range(0, size, 1 << 20):
                f.write(rng.randbytes(min(size - offset, 1 << 20)))
        for order in [(0, 1), (1, 0), (0, 1)]:
            pair = [None, None]
            for i in order:
                pair[i] = sample(builds[i], case, payload)
            pairs.append(pair)
    values = {k: [[a[k], b[k]] for a, b in pairs] for k in pairs[0][0]}
    medians = {k: list(map(statistics.median, zip(*v))) for k, v in values.items()}
    print(json.dumps(dict(main=base, change=change, case=case, bytes=size,
                          median=medians, pairs=values)))


if __name__ == "__main__":
    main()
