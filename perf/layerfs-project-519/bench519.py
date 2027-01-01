"""Benchmark for Ephemeral-AI-Lab/layerfs-project#519 (Linux guest worker, SQLite).

Cache state: warm OS page cache (inputs written immediately before timing; no DONTNEED).
Timing runs never load count.so; LD_PRELOAD tracing runs separately via --preload.
burst and concurrent_4 use 15 MiB files so exact-16 MiB counts reflect only
CompressionWorkspace allocations, never upload buffers.
"""

import argparse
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
import struct
import subprocess
import tempfile
import threading
import time
from pathlib import Path

MIB = 1 << 20
NON_16M_PAYLOAD_MIB = 15


def call(exe, env, *args, timeout=60):
    proc = subprocess.run([str(exe), *args], env=env, capture_output=True, timeout=timeout)
    if proc.returncode:
        raise RuntimeError((args, proc.stderr[:600], proc.stdout[:300]))
    return proc.stdout


def invoke_timed(exe, env, args, timeout=60):
    with tempfile.TemporaryFile() as out:
        actions = [(os.POSIX_SPAWN_DUP2, out.fileno(), n) for n in (1, 2)]
        pid = os.posix_spawn(str(exe), [str(exe), *args], env, file_actions=actions)
        timed_out = threading.Event()

        def _kill():
            timed_out.set()
            try:
                os.kill(pid, signal.SIGKILL)
            except ProcessLookupError:
                pass

        timer = threading.Timer(timeout, _kill)
        timer.start()
        try:
            _, code, usage = os.wait4(pid, 0)
        finally:
            timer.cancel()
        if timed_out.is_set():
            raise TimeoutError(f"command timed out after {timeout}s: {args}")
        out.seek(0)
        data = out.read()
        if code:
            raise RuntimeError((args, data[:500]))
        cpu_ms = 1000.0 * (usage.ru_utime + usage.ru_stime)
        return data, cpu_ms, usage.ru_maxrss / 1024.0


def proc_status_kb(pid, field):
    for line in Path(f"/proc/{pid}/status").read_text().splitlines():
        if line.startswith(field + ":"):
            return int(line.split()[1])
    return 0


def proc_anon_mib(pid):
    for line in Path(f"/proc/{pid}/smaps_rollup").read_text().splitlines():
        if line.startswith("Anonymous:"):
            return int(line.split()[1]) / 1024.0
    return 0.0


def proc_stat_fields(pid):
    rest = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
    hz = os.sysconf(os.sysconf_names["SC_CLK_TCK"])
    return int(rest[7]), 1000.0 * (int(rest[11]) + int(rest[12])) / hz


def sqlite_sizes_kb(store_dir):
    db = wal = shm = 0
    for root, _, files in os.walk(store_dir):
        for name in files:
            p = Path(root) / name
            try:
                sz = p.stat().st_size
            except FileNotFoundError:
                continue
            if name.endswith(".sqlite"):
                db += sz
            elif name.endswith(".sqlite-wal"):
                wal += sz
            elif name.endswith(".sqlite-shm"):
                shm += sz
    return db / 1024.0, wal / 1024.0, shm / 1024.0, (db + wal + shm) / 1024.0


def read_cnt(path):
    return struct.unpack("=8Q", path.read_bytes())


@contextlib.contextmanager
def guest(exe, env, root, cpu_pin=None):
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
    ncpu = 1 if cpu_pin is not None else len(os.sched_getaffinity(0))
    limits = (
        f"glibc.malloc.arena_max={max(8, ncpu)}:"
        "glibc.malloc.mmap_threshold=8388608:"
        "glibc.malloc.trim_threshold=524288:"
        "glibc.malloc.tcache_count=16"
    )
    settings = dict(
        env,
        LAYERFS_WORKER_LISTEN=endpoint,
        LAYERFS_WORKER_SECRET=str(key),
        LAYERFS_WORKER_ROOT=str(root / "data"),
        GLIBC_TUNABLES=limits,
    )
    cmd = (
        [str(exe), "worker"]
        if cpu_pin is None
        else ["taskset", "-c", str(cpu_pin), str(exe), "worker"]
    )
    worker = subprocess.Popen(cmd, env=settings, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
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


def sha256_file(path):
    with path.open("rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


def write_sample(exe, case, payloads, preload_so=None, idle_waits=()):
    base_tmp = Path.home() / "ext4-tmp"
    base_tmp.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=base_tmp) as tmp:
        root = Path(tmp)
        env = dict(os.environ, LAYERFS_ROOT=tmp, TMPDIR=tmp, LAYERFS_CALLER="bench_519")
        wenv = dict(env)
        cnt_file = None
        if preload_so is not None:
            cnt_file = root / "worker.cnt"
            cnt_file.write_bytes(bytes(64))
            wenv["LD_PRELOAD"] = str(preload_so)
            wenv["BENCH_COUNTER"] = str(cnt_file)
        seed = root / "seed"
        seed.mkdir()
        (seed / "seed").write_text("seed\n")
        call(exe, env, "home", "init")
        cpu_pin = 0 if case == "rand_100m_1cpu" else None
        with guest(exe, wenv, root, cpu_pin=cpu_pin) as pid:
            call(exe, env, "store", "create", "s", "--machine", "docker")
            call(exe, env, "project", "init", "s/p", str(seed))
            call(exe, env, "branch", "fork", "s/p", "work", "main")
            store_dir = root / "data/store"
            branches = []
            if case == "concurrent_4":
                for i in range(4):
                    br = f"w{i}"
                    call(exe, env, "branch", "fork", "s/p", br, "main")
                    branches.append(br)
            db0, wal0, shm0, tot0 = sqlite_sizes_kb(store_dir)
            cnt0 = read_cnt(cnt_file) if cnt_file else None
            mf0, wcpu0 = proc_stat_fields(pid)
            t0 = time.perf_counter_ns()
            trend_anon = []
            caller_cpu = 0.0
            caller_peak = 0.0
            total_bytes = 0
            if case == "concurrent_4":
                def do_write(idx):
                    p = payloads[idx]
                    args = ["file", "write", "s/p", branches[idx], "/blob", "--create", "--from", str(p)]
                    _, c_cpu, c_peak = invoke_timed(exe, env, args)
                    return c_cpu, c_peak, p.stat().st_size

                with concurrent.futures.ThreadPoolExecutor(max_workers=4) as ex:
                    res = list(ex.map(do_write, range(4)))
                caller_cpu = sum(r[0] for r in res)
                caller_peak = max(r[1] for r in res)
                total_bytes = sum(r[2] for r in res)
            elif case == "burst":
                for i, p in enumerate(payloads):
                    args = ["file", "write", "s/p", "work", f"/b{i}", "--create", "--from", str(p)]
                    _, c_cpu, c_peak = invoke_timed(exe, env, args)
                    caller_cpu += c_cpu
                    caller_peak = max(caller_peak, c_peak)
                    total_bytes += p.stat().st_size
                    trend_anon.append(proc_anon_mib(pid))
            else:
                p = payloads[0]
                args = ["file", "write", "s/p", "work", "/blob", "--create", "--from", str(p)]
                _, caller_cpu, caller_peak = invoke_timed(exe, env, args)
                total_bytes = p.stat().st_size
            elapsed_ms = (time.perf_counter_ns() - t0) / 1e6
            mf1, wcpu1 = proc_stat_fields(pid)
            cnt1 = read_cnt(cnt_file) if cnt_file else None
            db1, wal1, shm1, tot1 = sqlite_sizes_kb(store_dir)
            out = dict(
                time_ms=elapsed_ms,
                throughput_mib_s=(total_bytes / MIB) / (elapsed_ms / 1000.0) if elapsed_ms else 0.0,
                worker_cpu_ms=wcpu1 - wcpu0,
                caller_cpu_ms=caller_cpu,
                cpu_ms=(wcpu1 - wcpu0) + caller_cpu,
                worker_vmhwm_mib=proc_status_kb(pid, "VmHWM") / 1024.0,
                worker_vmrss_end_mib=proc_status_kb(pid, "VmRSS") / 1024.0,
                worker_anon_end_mib=proc_anon_mib(pid),
                caller_peak_mib=caller_peak,
                disk_db_added_kb=db1 - db0,
                disk_wal_added_kb=wal1 - wal0,
                disk_shm_added_kb=shm1 - shm0,
                disk_total_added_kb=tot1 - tot0,
                worker_threads=float(proc_status_kb(pid, "Threads")),
                minor_faults=float(mf1 - mf0),
            )
            if cnt0 is not None and cnt1 is not None:
                d = [cnt1[i] - cnt0[i] for i in range(8)]
                out["total_requested_mib"] = d[0] / MIB
                out["total_requests"] = float(d[1])
                out["ge16_requested_mib"] = d[2] / MIB
                out["ge16_requests"] = float(d[3])
                out["exact16_mib"] = d[4] / MIB
                out["exact16_count"] = float(d[5])
                out["exact16_calloc_count"] = float(d[6])
                out["exact16_malloc_or_realloc_count"] = float(d[7])
            if trend_anon:
                out["burst_anon_first_mib"] = trend_anon[0]
                out["burst_anon_last_mib"] = trend_anon[-1]
            prev_wait = 0
            for wait_s in idle_waits:
                time.sleep(wait_s - prev_wait)
                prev_wait = wait_s
                out[f"idle_{wait_s}s_rss_mib"] = proc_status_kb(pid, "VmRSS") / 1024.0
                out[f"idle_{wait_s}s_anon_mib"] = proc_anon_mib(pid)
            # Verify Store integrity outside the timer
            verify_raw = call(exe, env, "store", "verify", "s", "--json")
            assert json.loads(verify_raw), "store verify returned falsy"
            # Verify exported bytes match inputs byte-for-byte
            digests = []
            if case == "concurrent_4":
                for i in range(4):
                    dest = root / f"out{i}"
                    call(exe, env, "project", "export", "s/p", str(dest), "--branch", f"w{i}")
                    d_exp = sha256_file(dest / "blob")
                    assert d_exp == sha256_file(payloads[i]), f"mismatch concurrent {i}"
                    digests.append(d_exp)
            elif case == "burst":
                dest = root / "out"
                call(exe, env, "project", "export", "s/p", str(dest), "--branch", "work")
                for i, p in enumerate(payloads):
                    d_exp = sha256_file(dest / f"b{i}")
                    assert d_exp == sha256_file(p), f"mismatch burst {i}"
                    digests.append(d_exp)
            else:
                dest = root / "out"
                call(exe, env, "project", "export", "s/p", str(dest), "--branch", "work")
                d_exp = sha256_file(dest / "blob")
                assert d_exp == sha256_file(payloads[0]), f"mismatch {case}"
                digests.append(d_exp)
            return {k: round(v, 4) for k, v in out.items()}, digests


def make_payloads(folder):
    rng = random.Random(519)

    def write_rand(path, mib):
        with path.open("wb") as f:
            for _ in range(mib):
                f.write(rng.randbytes(MIB))
        return path

    def write_rep(path, mib):
        block = b"\xff" * MIB
        with path.open("wb") as f:
            for _ in range(mib):
                f.write(block)
        return path

    r100 = write_rand(folder / "rand100", 100)
    r1 = folder / "rand1"
    r1.write_bytes(r100.read_bytes()[:MIB])
    z100 = write_rep(folder / "rep100", 100)
    z1 = folder / "rep1"
    z1.write_bytes(b"\xff" * MIB)
    burst = [write_rand(folder / f"burst{i}", NON_16M_PAYLOAD_MIB) for i in range(8)]
    conc = [write_rand(folder / f"conc{i}", NON_16M_PAYLOAD_MIB) for i in range(4)]
    return dict(
        rand_1m=[r1],
        rand_100m=[r100],
        rep_1m=[z1],
        rep_100m=[z100],
        rand_100m_1cpu=[r100],
        burst=burst,
        concurrent_4=conc,
    )


def summarize(pairs):
    shared_keys = sorted(set.intersection(*(set(r) for pair in pairs for r in pair)))
    pair_map = {k: [[a[k], b[k]] for a, b in pairs] for k in shared_keys}
    medians = {k: [round(statistics.median(col), 4) for col in zip(*v)] for k, v in pair_map.items()}
    return medians, pair_map


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("main_exe")
    ap.add_argument("change_exe")
    ap.add_argument("main_commit")
    ap.add_argument("change_commit")
    ap.add_argument("--preload", default=None)
    ap.add_argument(
        "--cases",
        default="rand_1m,rand_100m,rep_1m,rep_100m,rand_100m_1cpu,concurrent_4,burst",
    )
    ap.add_argument("--idle-waits", default="")
    ap.add_argument("--idle60-first-pair", action="store_true")
    ap.add_argument("--out", default=None)
    args = ap.parse_args()
    builds = [Path(args.main_exe).resolve(), Path(args.change_exe).resolve()]
    preload = Path(args.preload).resolve() if args.preload else None
    cases = [c for c in args.cases.split(",") if c]
    idle_waits = [int(x) for x in args.idle_waits.split(",") if x]
    base_tmp = Path.home() / "ext4-tmp"
    base_tmp.mkdir(parents=True, exist_ok=True)
    results = {
        "main": args.main_commit,
        "change": args.change_commit,
        "mode": "trace" if preload else "timing",
        "cache_state": "warm OS page cache (inputs written immediately before timing; no DONTNEED)",
        "cases": {},
    }
    with tempfile.TemporaryDirectory(dir=base_tmp) as folder:
        payload_map = make_payloads(Path(folder))
        for case in cases:
            waits = idle_waits if (preload is None and case in ("burst", "rand_100m")) else []
            pairs = []
            idle60_pair0 = None
            case_digests = None
            orders = [(0, 1)] if preload else [(0, 1), (1, 0), (0, 1)]
            for p_idx, order in enumerate(orders):
                pw = list(waits)
                run_60 = args.idle60_first_pair and p_idx == 0 and preload is None and case in ("burst", "rand_100m")
                if run_60 and 60 not in pw:
                    pw.append(60)
                pair = [None, None]
                digests = [None, None]
                for i in order:
                    pair[i], digests[i] = write_sample(
                        builds[i], case, payload_map[case], preload_so=preload, idle_waits=pw
                    )
                assert digests[0] == digests[1], f"export mismatch on {case}"
                case_digests = digests[0]
                if run_60:
                    idle60_pair0 = {
                        "idle_60s_rss_mib": [pair[0].pop("idle_60s_rss_mib"), pair[1].pop("idle_60s_rss_mib")],
                        "idle_60s_anon_mib": [pair[0].pop("idle_60s_anon_mib"), pair[1].pop("idle_60s_anon_mib")],
                    }
                pairs.append(pair)
            medians, pair_map = summarize(pairs)
            entry = {"median": medians, "pairs": pair_map, "sha256_digests": case_digests}
            if idle60_pair0 is not None:
                entry["idle_60s_pair0"] = idle60_pair0
            results["cases"][case] = entry
            m = medians
            if preload:
                print(
                    f"[TRACE] {case:14s} exact16={m['exact16_count'][0]:5.0f}->{m['exact16_count'][1]:3.0f} "
                    f"(calloc={m['exact16_calloc_count'][0]:3.0f}->{m['exact16_calloc_count'][1]:3.0f}, "
                    f"m/r={m['exact16_malloc_or_realloc_count'][0]:1.0f}->{m['exact16_malloc_or_realloc_count'][1]:1.0f})  "
                    f"total={m['total_requested_mib'][0]:6.1f}->{m['total_requested_mib'][1]:6.1f} MiB"
                )
            else:
                print(
                    f"[TIME ] {case:14s} t={m['time_ms'][0]:7.1f}->{m['time_ms'][1]:7.1f}ms  "
                    f"cpu={m['cpu_ms'][0]:7.1f}->{m['cpu_ms'][1]:7.1f}ms  "
                    f"hwm={m['worker_vmhwm_mib'][0]:5.1f}->{m['worker_vmhwm_mib'][1]:5.1f}MiB  "
                    f"db={m['disk_db_added_kb'][0]:7.0f}->{m['disk_db_added_kb'][1]:7.0f}KB  "
                    f"wal={m['disk_wal_added_kb'][0]:7.0f}->{m['disk_wal_added_kb'][1]:7.0f}KB  "
                    f"thr={m['worker_threads'][0]:.0f}->{m['worker_threads'][1]:.0f}"
                )
    if args.out:
        Path(args.out).write_text(json.dumps(results, indent=2) + "\n")


if __name__ == "__main__":
    main()
