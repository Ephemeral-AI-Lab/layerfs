"""#549 Linux FUSE component benchmark. Run in a disposable container, one case at a time."""

import argparse
import ctypes
import hashlib
import json
import os
import platform
import shutil
import signal
import subprocess as sp
import sys
import threading
import time
from pathlib import Path

NS = time.monotonic_ns
CG = Path("/sys/fs/cgroup")
SAMPLE = 0.01
tool_pid = None
cpu_clock = ctypes.c_int()
ARGS = ["--ignored", "--exact", "agent_search::serve", "--nocapture", "--test-threads=1"]
COMMANDS = {
    "grep": ["grep", "-rcaF", "--", "use strict", "."],
    "rg": ["rg", "-j6", "--hidden", "--no-ignore", "-caF", "--", "use strict", "."],
    "find": ["find", ".", "-name", "*.js"],
    "ls": ["ls", "-lR", "--time-style=+X", "."],
    "du": ["du", "-s", "."],
    "tar": ["tar", "--sort=name", "--mtime=@0", "--owner=0", "--group=0", "-cf", "-", "."],
    "tiny": ["stat", "-c", "%s %a", "./d00000/f000000.js"],
    "single": ["python3", "-c", "for _ in range(1000):\n with open('d00000/f000000.js','rb') as f: print(f.read(1))"],
}
ARMS = ("native", "main", "phase2", "combined")


def require(ok, what):
    if not ok:
        raise RuntimeError(what)


def digest(path):
    with path.open("rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


def fixture(root):
    native = root / "native"
    if a.tree:
        shutil.copytree(a.tree, native, symlinks=True)
    else:
        native.mkdir()
        for i in range(a.files):
            folder = native / f"d{i // 12:05}"
            folder.mkdir(exist_ok=True)
            prefix = f"'use strict'; // {i:06}\n".encode()
            payload = hashlib.shake_256(prefix).hexdigest((a.size - len(prefix)) // 2).encode()
            (folder / f"f{i:06}.js").write_bytes((prefix + payload).ljust(a.size))
    require(not os.path.lexists(native / ".agent549"), "reserved .agent549 already exists")
    tree = hashlib.sha256()
    paths = sorted(native.rglob("*"))
    for p in paths:
        data = os.readlink(p) if p.is_symlink() else digest(p) if p.is_file() else None
        tree.update(json.dumps([str(p.relative_to(native)), p.lstat().st_mode, data]).encode())
    sp.run(
        [a.binary, *ARGS],
        env=dict(os.environ, AGENT549="prepare", ENTRIES549=str(len(paths))),
        cwd=root,
        check=True,
        timeout=118,
        stdout=sys.stderr,
    )
    meta = {"entries": len(paths), "tree": tree.hexdigest(), "db": digest(root / "store.sqlite")}
    (root / "manifest").write_text(json.dumps(meta))
    print(json.dumps(meta))


def evict(paths):
    for p in paths:
        with p.open("rb") as f:
            os.fsync(f.fileno())
            os.posix_fadvise(f.fileno(), 0, 0, os.POSIX_FADV_DONTNEED)
    for i in range(0, len(paths), 256):
        part = paths[i : i + 256]
        res = sp.check_output(["fincore", "-bno", "RES", *part], timeout=10).split()
        require(len(res) == len(part) and not any(map(int, res)), "data pages resident before sample")


def emit(event, **data):
    print(json.dumps(dict(event=event, **data)), file=log, flush=True)


def read(path):
    return path.read_text().strip() if path.exists() else None


def cgroup():
    stat = dict(line.split() for line in (read(CG / "memory.stat") or "").splitlines())
    return {k: stat.get(k) for k in ("anon", "file", "slab")} | {
        k: read(CG / ("memory." + k)) for k in ("current", "peak", "max")
    }


def memory():
    if not server:
        return {}
    proc = Path(f"/proc/{server.pid}")
    fields = (proc / "stat").read_text().rsplit(")", 1)[1].split()
    require(fields[19] == started and server.poll() is None, "daemon changed")
    status = (proc / "status").read_text().splitlines()
    return dict(
        cpu_ns=time.clock_gettime_ns(cpu_clock.value),
        pid=server.pid,
        start_ticks=started,
        cpu_ticks=int(fields[11]) + int(fields[12]),
        **{s.split(":")[0]: int(s.split()[1]) for s in status if s.startswith(("VmRSS:", "VmHWM:", "RssAnon:"))},
    )


def send(request=None):
    if request:
        server.stdin.write(request + "\n")
        server.stdin.flush()
    for line in server.stdout:
        if line.startswith("@"):
            return line[1:].strip()
    raise RuntimeError(f"probe exited during {request}")


def counters():
    if not server:
        return {}
    return {k: int(v) for k, v in (item.split("=") for item in send("counts").split())}


def timed(name, action):
    global active
    before = memory()
    samples = []
    tools = []
    errors = []
    done = threading.Event()

    def sample():
        try:
            while not done.wait(SAMPLE):
                if server:
                    samples.append(memory()["VmRSS"])
                pid = tool_pid
                if pid:
                    try:
                        # Each measured tool runs directly, without a shell pipeline.
                        rollup = Path(f"/proc/{pid}/smaps_rollup").read_text()
                        tools.extend(int(line.split()[1]) for line in rollup.splitlines() if line.startswith("Pss:"))
                    except (FileNotFoundError, ProcessLookupError, PermissionError):
                        pass
        except (OSError, RuntimeError, ValueError, IndexError, KeyError) as exc:
            errors.append(exc)

    worker = threading.Thread(target=sample)
    worker.start()
    start = NS()
    try:
        result = action()
    finally:
        elapsed = NS() - start
        done.set()
        worker.join()
        if errors:
            raise errors[0]
        after = memory()
        active += elapsed
        emit(
            name,
            ns=elapsed,
            tool_peak_pss_kib=max(tools, default=None),
            before=before,
            after=after,
            samples=len(samples),
            cgroup=cgroup(),
            peak_kib=max([before["VmRSS"], after["VmRSS"], *samples]) if server else None,
        )
    return result


def command(root, argv):
    global tool_pid
    with sp.Popen(argv, cwd=root, stdout=sp.PIPE, stderr=sp.PIPE) as proc:
        tool_pid = proc.pid
        try:
            output, error = proc.communicate(timeout=115)
        except BaseException:
            proc.kill()
            raise
        finally:
            tool_pid = None
        require(proc.returncode == 0 and not error, (argv, proc.returncode, error[:400]))
        return output


def verify(output, changed):
    if changed and a.tool == "grep":
        marker = b"./.agent549:0\n"
        require(output.count(marker) == 1, "expected marker exactly once")
        output = output.replace(marker, b"")
    if a.tool in ("tar", "ls"):
        data = output
    else:
        data = b"\n".join(sorted(output.splitlines()))
    require(data, "empty scan")
    answer = hashlib.sha256(data).hexdigest()
    # Directory allocation and ownership differ on the two filesystems.
    physical = a.tool in ("ls", "du")
    reference = "main" if physical and server else "native"
    expected = a.base / f"{reference}-{a.tool}"
    if a.arm == reference and not expected.exists():
        with expected.open("x") as f:
            f.write(answer)
    require(answer == expected.read_text(), f"output mismatch against {expected}")
    return answer


def scan(root, turn, n):
    start = counters()
    out = timed("exec", lambda: command(root, COMMANDS[a.tool]))
    end = counters()
    diff = {k: end[k] - v for k, v in start.items()}
    other = {
        k: diff.pop(k)
        for k in ("hits", "misses", "evictions", "objects", "lengths", "sql_r", "sql_w", "forget_units")
        if k in diff
    }
    for field in ("retained", "charged"):
        diff.pop(field, None)
    emit(
        "verified",
        turn=turn,
        scan=n,
        sha256=verify(out, a.scenario == "changed" and turn),
        opcodes=diff,
        requests=sum(diff.values()) if server else None,
        store=other,
        retained=end.get("retained"),
        charged=end.get("charged"),
    )


def run():
    global server, started, active
    active = 0
    server = None
    meta = json.loads((a.base / "manifest").read_text())
    argv = COMMANDS[a.tool]
    emit(
        "case",
        arm=a.arm,
        source=a.source,
        fuser=a.fuser,
        image=a.image,
        kernel=platform.release(),
        cpus=sorted(os.sched_getaffinity(0)),
        tool=a.tool,
        argv=argv,
        exe=digest(Path(shutil.which(argv[0]))),
        probe=digest(a.binary) if a.binary else None,
        fixture=meta,
        scenario=a.scenario,
        mounts=a.mounts,
        idle=a.idle,
        profile=a.profile,
        cpu_max=read(CG / "cpu.max"),
        interval_ms=1000 * SAMPLE,
        ticks=os.sysconf("SC_CLK_TCK"),
        quiet=a.quiet,
        cgroup=cgroup(),
    )
    if a.arm == "native":
        native = a.base / "native"
        evict(sorted(p for p in native.rglob("*") if not p.is_symlink() and p.is_file()))
        emit("cold", data_resident=0, metadata="unchecked")
    else:
        db = a.out / "store.sqlite"
        shutil.copyfile(a.base / "store.sqlite", db)
        require(digest(db) == meta["db"], "different Store")
        evict([db])
        emit("cold", data_resident=0)
        server = sp.Popen(
            [a.binary, *ARGS],
            cwd=a.out,
            stdin=sp.PIPE,
            stdout=sp.PIPE,
            env=dict(os.environ, AGENT549="serve"),
            text=True,
        )
        require(ctypes.CDLL(None).clock_getcpuclockid(server.pid, ctypes.byref(cpu_clock)) == 0, "no CPU clock")
        ready = send()
        require(ready.startswith("ready 67108864 4096 "), ready)
        started = Path(f"/proc/{server.pid}/stat").read_text().rsplit(")", 1)[1].split()[19]
        require(digest(Path(f"/proc/{server.pid}/exe")) == digest(a.binary), "daemon executable mismatch")
        emit("before_mount", ready=ready, memory=memory())
        for _ in range(a.mounts - 1):
            timed("peer_mount", lambda: send("mount"))
    published = None
    for turn in range(1 if a.scenario in ("retained", "cold") else 2):
        emit("begin", turn=turn)
        prior = active
        wall = NS()
        if server:
            root = Path(timed("mount", lambda: send("mount")))
            binding = send("binding")
            require(published is None or binding == published, "wrong installed root")
            emit("mounted", binding=binding, memory=memory())
        else:
            root = native
        rounds = 5 if a.scenario == "retained" else 3 if a.scenario == "smoke" and turn else 1
        for n in range(1, rounds + 1):
            scan(root, turn, n)
        if a.idle:
            pause = NS()
            time.sleep(70)
            emit("idle", ns=NS() - pause)
            scan(root, turn, rounds + 1)
        if (a.scenario == "changed" and not turn) or (a.scenario == "write" and turn):
            timed("edit", lambda root=root: command(root, ["sh", "-ec", "printf edited > .agent549"]))
            published = timed("commit", lambda: send("commit"))
            emit("published", binding=published)
        if server:
            timed("unmount", lambda: send("unmount"))
        emit("call", turn=turn, active_ns=active - prior, observed_ns=NS() - wall, memory=memory())
    if server:
        if published:
            check = Path(send("mount"))
            require(send("binding") == published and (check / ".agent549").read_bytes() == b"edited", "lost edit")
            send("unmount")
            emit("commit_verified")
        for _ in range(a.mounts - 1):
            timed("peer_unmount", lambda: send("unmount"))
        emit("unmounted", memory=memory(), cgroup=cgroup())
        if a.quiet:
            time.sleep(30)
            emit("quiet", memory=memory(), cgroup=cgroup())
        send("stop")
        require(server.wait(timeout=3) == 0, "probe failure")
    emit("complete", active_ns=active)


parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("base", type=lambda p: Path(p).resolve())
parser.add_argument("--binary", type=lambda p: Path(p).resolve())
subs = parser.add_subparsers(dest="mode", required=True)
prep = subs.add_parser("prepare")
prep.add_argument("--tree", type=Path)
prep.add_argument("--files", type=int, default=1200)
prep.add_argument("--size", type=int, default=4096)
case = subs.add_parser("run")
case.add_argument("out", type=lambda p: Path(p).resolve())
case.add_argument("arm", choices=ARMS)
case.add_argument("tool", choices=COMMANDS)
case.add_argument("scenario", choices=("cold", "fresh", "retained", "changed", "write", "smoke"))
case.add_argument("--mounts", type=int, choices=(1, 4), default=1)
case.add_argument("--profile", choices=("release", "test"), required=True)
case.add_argument("--quiet", action="store_true")
case.add_argument("--idle", action="store_true")
for field in ("source", "image", "fuser"):
    case.add_argument("--" + field, required=True)
a = parser.parse_args()
os.environ.update(LC_ALL="C", TZ="UTC")
if a.mode == "prepare":
    require(a.binary and a.files > 0 and a.size >= 32, "need probe and valid fixture size")
    a.base.mkdir(mode=0o700)
    fixture(a.base)
else:
    require(a.arm == "native" or a.binary, "need probe")
    require(a.arm != "native" or (a.scenario not in ("changed", "write") and a.mounts == 1), "native is read-only")
    require(not a.idle or a.scenario == "retained", "idle requires retained mount")
    require(a.scenario != "changed" or a.tool not in ("ls", "tar", "du"), "changed requires a search or file query")
    a.out.mkdir(mode=0o700)
    with (a.out / "events.jsonl").open("x") as log:

        def hung(*_):
            raise TimeoutError("case exceeded 116 seconds")

        signal.signal(signal.SIGALRM, hung)
        signal.alarm(116)
        try:
            run()
        except BaseException as exc:
            emit("failed", reason=repr(exc))
            if globals().get("server") and server.poll() is None:
                server.kill()
                server.wait(timeout=3)
            raise
