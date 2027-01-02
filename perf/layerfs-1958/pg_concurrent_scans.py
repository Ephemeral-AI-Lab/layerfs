#!/usr/bin/env python3
"""Real Linux FUSE benchmark over scratch PostgreSQL 17.12 (loopback and +10 ms RTT)
for #1958 concurrent scans across Stores and Workspaces.

Usage:
    python3 perf/layerfs-1958/pg_concurrent_scans.py <main_layerfs> <change_layerfs> <main_commit> <change_commit> --rtt-ms 0|10 [--aa-out FILE] [--aa-in FILE] [--skip-write]

Must run as non-root (e.g. bench). Starts an isolated PG 17.12 server on an
ephemeral 127.0.0.1 port (shared_buffers=128MB, jit=off; never port 5432),
proxies TCP with selectors + TCP_NODELAY to measure exact wire bytes and
optionally inject +5 ms each way (+10 ms RTT), and tears everything down in finally.
"""
import argparse
import concurrent.futures
import contextlib
import hashlib
import heapq
import json
import multiprocessing
import os
import platform
import random
import re
import resource
import selectors
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path
from statistics import median

PGBIN = Path("/usr/lib/postgresql/17/bin")
HOT_COUNT = 320
HOT_BYTES = 100 * 1024
SENTINEL_COUNT = 24
SENTINEL_BYTES = 64 * 1024
READ_BYTES = 128 * 1024
MIB = 1024 * 1024
HERE = Path(__file__).resolve().parent
PG_USER = "tester"
PG_PASS = "bench-1958-local"

FUSE_OPS = (
    "lookup forget batch_forget getattr setattr readlink mknod mkdir unlink "
    "rmdir symlink rename link open read write flush release fsync opendir "
    "readdir readdirplus releasedir fsyncdir statfs setxattr getxattr "
    "listxattr removexattr access create getlk setlk bmap ioctl poll "
    "fallocate lseek copy_file_range"
).split()
NO_REPLY = ("forget", "batch_forget")
CACHE_COLS = (
    "cache_hits", "cache_misses", "upstream_batches", "authenticated_bytes",
    "evictions", "charged_cache_bytes", "cached_objects", "seeded_objects",
    "seeded_bytes", "seeded_lengths", "payload_batches", "payload_bytes",
    "speculative_unused_evictions", "metadata_redemands", "metadata_batches",
    "background_read_aheads", "read_ahead_failures",
)

CELLS = {
    "small": {"stores": 1, "ws_per_store": 1, "file_mb": 80, "hot": True, "sentinel": False},
    "large": {"stores": 2, "ws_per_store": 4, "file_mb": 100, "hot": True, "sentinel": False},
    "opposite": {"stores": 1, "ws_per_store": 4, "file_mb": 80, "hot": False, "sentinel": False},
    "2x1x1": {"stores": 2, "ws_per_store": 1, "file_mb": 80, "hot": True, "sentinel": False},
    "1x1x4": {"stores": 1, "ws_per_store": 4, "file_mb": 80, "hot": True, "sentinel": True},
}


def pct(vals, p):
    if not vals:
        return 0.0
    s = sorted(vals)
    idx = min(len(s) - 1, max(0, int(round((p / 100.0) * (len(s) - 1)))))
    return round(s[idx], 3)


def free_port():
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def _proxy_worker(target_port, one_way_s, port_val, c2s_val, s2c_val, ready_evt, stop_evt):
    sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    sock.bind(("127.0.0.1", 0))
    sock.listen(64)
    sock.setblocking(False)
    port_val.value = sock.getsockname()[1]
    ready_evt.set()

    sel = selectors.DefaultSelector()
    sel.register(sock, selectors.EVENT_READ, ("accept", None))
    peers = {}
    queues = {}
    heap = []
    seq = 0
    c2s = 0
    s2c = 0

    def drop_pair(a):
        b = peers.pop(a, None)
        for s in (a, b):
            if s is None:
                continue
            peers.pop(s, None)
            queues.pop(s, None)
            with contextlib.suppress(Exception):
                sel.unregister(s)
            with contextlib.suppress(OSError):
                s.close()

    try:
        while not stop_evt.is_set():
            now = time.monotonic()
            timeout = 0.01
            if heap:
                timeout = max(0.0, min(timeout, heap[0][0] - now))
            for key, _ in sel.select(timeout=timeout):
                kind, direction = key.data
                s_obj = key.fileobj
                if kind == "accept":
                    try:
                        cli, _ = sock.accept()
                    except OSError:
                        continue
                    srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
                    try:
                        srv.connect(("127.0.0.1", target_port))
                    except OSError:
                        cli.close()
                        srv.close()
                        continue
                    for s in (cli, srv):
                        s.setblocking(False)
                        s.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
                    peers[cli] = srv
                    peers[srv] = cli
                    queues[cli] = bytearray()
                    queues[srv] = bytearray()
                    sel.register(cli, selectors.EVENT_READ, ("io", "c2s"))
                    sel.register(srv, selectors.EVENT_READ, ("io", "s2c"))
                else:
                    try:
                        data = s_obj.recv(65536)
                    except BlockingIOError:
                        continue
                    except OSError:
                        drop_pair(s_obj)
                        continue
                    if not data:
                        drop_pair(s_obj)
                        continue
                    peer = peers.get(s_obj)
                    if peer is None:
                        continue
                    if direction == "c2s":
                        c2s += len(data)
                        c2s_val.value = c2s
                    else:
                        s2c += len(data)
                        s2c_val.value = s2c
                    if one_way_s <= 0:
                        queues[peer].extend(data)
                    else:
                        seq += 1
                        heapq.heappush(heap, (time.monotonic() + one_way_s, seq, peer, data))

            now = time.monotonic()
            while heap and heap[0][0] <= now:
                _, _, peer, data = heapq.heappop(heap)
                if peer in queues:
                    queues[peer].extend(data)
            for s in list(queues.keys()):
                buf = queues.get(s)
                if not buf:
                    continue
                try:
                    sent = s.send(buf)
                    if sent > 0:
                        del buf[:sent]
                except BlockingIOError:
                    continue
                except OSError:
                    drop_pair(s)
    finally:
        for s in list(peers.keys()):
            drop_pair(s)
        sel.close()
        with contextlib.suppress(OSError):
            sock.close()


class DelayProxy:
    """Runs TCP delay proxy in its own OS process (separate GIL)."""
    def __init__(self, target_port, one_way_s):
        ctx = multiprocessing.get_context("fork")
        self._port = ctx.Value("i", 0)
        self._c2s = ctx.Value("Q", 0)
        self._s2c = ctx.Value("Q", 0)
        self._ready = ctx.Event()
        self._stop = ctx.Event()
        self._proc = ctx.Process(
            target=_proxy_worker,
            args=(target_port, one_way_s, self._port, self._c2s, self._s2c, self._ready, self._stop),
            daemon=True,
        )
        self._proc.start()
        if not self._ready.wait(timeout=10):
            self.close()
            raise RuntimeError("DelayProxy process failed to start")
        self.port = self._port.value

    def bytes_snapshot(self):
        return self._c2s.value, self._s2c.value

    def close(self):
        self._stop.set()
        self._proc.join(timeout=3)
        if self._proc.is_alive():
            self._proc.terminate()
            self._proc.join(timeout=2)


def run_cmd(*cmd, env=None, timeout=180, input_text=None):
    r = subprocess.run(
        cmd, text=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        env=env, timeout=timeout, input=input_text,
    )
    if r.returncode != 0:
        raise RuntimeError(f"cmd failed ({r.returncode}): {cmd}\nSTDOUT: {r.stdout}\nSTDERR: {r.stderr}")
    return r.stdout


def start_pg(pg_dir, port):
    pwfile = pg_dir.parent / "pgpass.tmp"
    pwfile.write_text(PG_PASS + "\n")
    try:
        run_cmd(str(PGBIN / "initdb"), "-D", str(pg_dir), "-U", PG_USER, "--auth=scram-sha-256", f"--pwfile={pwfile}", "--no-locale", "-E", "UTF8")
    finally:
        pwfile.unlink(missing_ok=True)
    conf = pg_dir / "postgresql.conf"
    with conf.open("a") as f:
        f.write(f"\nlisten_addresses = '127.0.0.1'\nport = {port}\nshared_buffers = 128MB\njit = off\nmax_connections = 64\nunix_socket_directories = '{pg_dir}'\n")
    run_cmd(str(PGBIN / "pg_ctl"), "-D", str(pg_dir), "-l", str(pg_dir / "pg.log"), "-w", "start")


def stop_pg(pg_dir):
    if (pg_dir / "postmaster.pid").exists():
        with contextlib.suppress(Exception):
            run_cmd(str(PGBIN / "pg_ctl"), "-D", str(pg_dir), "-m", "fast", "-w", "stop", timeout=30)


def psql(port, db, sql):
    env = {**os.environ, "PGPASSWORD": PG_PASS}
    return run_cmd(str(PGBIN / "psql"), "-h", "127.0.0.1", "-p", str(port), "-U", PG_USER, "-d", db, "-tA", "-c", sql, env=env).strip()


def daemons(home):
    found = []
    marker = str(home)
    for path in Path("/proc").glob("[0-9]*/cmdline"):
        try:
            cmdline = path.read_text().replace("\0", " ")
        except OSError:
            continue
        if "layerfs-daemon" in cmdline and marker in cmdline:
            found.append(int(path.parent.name))
    return found


def stop_daemons(home):
    for sig in (signal.SIGTERM, signal.SIGKILL):
        if not daemons(home):
            return
        for pid in daemons(home):
            with contextlib.suppress(ProcessLookupError):
                os.kill(pid, sig)
        for _ in range(100):
            if not daemons(home):
                return
            time.sleep(0.05)


def clear_hwm(home):
    ok = False
    for pid in daemons(home):
        try:
            Path(f"/proc/{pid}/clear_refs").write_text("5\n")
            ok = True
        except OSError:
            pass
    return ok


def proc_stats(home):
    cpu_ms = rss_mb = hwm_mb = 0.0
    threads = 0
    for pid in daemons(home):
        try:
            fields = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
            cpu_ms += (int(fields[11]) + int(fields[12])) * 1000.0 / os.sysconf("SC_CLK_TCK")
            status = Path(f"/proc/{pid}/status").read_text()
            rss_mb += int(re.search(r"VmRSS:\s+(\d+)", status)[1]) / 1000.0
            hwm_mb += int(re.search(r"VmHWM:\s+(\d+)", status)[1]) / 1000.0
            threads += int(re.search(r"Threads:\s+(\d+)", status)[1])
        except (OSError, TypeError):
            pass
    return cpu_ms, rss_mb, hwm_mb, threads


def parse_obs(text):
    lines = [json.loads(line) for line in text.splitlines() if line.startswith('{"layerfs_observation"')]
    if not lines:
        raise RuntimeError("missing layerfs_observation")
    scope = lines[-1]["scope"]
    last = [line for line in lines if line["scope"] == scope]

    def rows(sec, expect_len):
        found = {r["index"]: r["values"] for r in last if r["section"] == sec and r["available"]}
        for vals in found.values():
            if len(vals) != expect_len:
                raise RuntimeError(f"section {sec} row length {len(vals)} != {expect_len}")
        return found

    fuse = {}
    for vals in rows(26, 47).values():
        fuse = {k: v for k, v in zip(FUSE_OPS, vals) if k not in NO_REPLY}
    w_sql = list(rows(13, 61).values())
    r_sql = list(rows(14, 61).values())
    reader_row = next(iter(rows(9, 7).values()), [0] * 7)
    cache_row = next(iter(rows(10, 17).values()), [0] * 17)
    return {
        "fuse": fuse,
        "reader_trips": sum(v[-6] for v in r_sql),
        "writer_trips": sum(v[-6] for v in w_sql),
        "reader_stmts": sum(v[0] for v in r_sql),
        "writer_stmts": sum(v[0] for v in w_sql),
        "pg_kb": (sum(v[-3] for v in r_sql) + sum(v[-3] for v in w_sql)) / 1000.0,
        "lock_wait_ns": reader_row[6],
        "cache": dict(zip(CACHE_COLS, cache_row)),
    }


def delta_obs(a, b, fresh_fuse=False):
    # Section 26 reports the committing mount's own opcodes (not cumulative across unmounted peers).
    fuse_d = (
        {k: v for k, v in b["fuse"].items()}
        if fresh_fuse
        else {k: b["fuse"].get(k, 0) - a["fuse"].get(k, 0) for k in set(a["fuse"]) | set(b["fuse"])}
    )
    fuse_nz = {k: v for k, v in fuse_d.items() if v != 0}
    cache_d = {}
    for k in CACHE_COLS:
        if k in ("charged_cache_bytes", "cached_objects"):
            cache_d[k] = b["cache"][k]
        else:
            cache_d[k] = b["cache"][k] - a["cache"][k]
    return {
        "kernel_requests": sum(fuse_nz.values()),
        "kernel_requests_by_type": fuse_nz,
        "pg_round_trips": (b["reader_trips"] - a["reader_trips"]) + (b["writer_trips"] - a["writer_trips"]),
        "reader_trips": b["reader_trips"] - a["reader_trips"],
        "writer_trips": b["writer_trips"] - a["writer_trips"],
        "pg_statements": (b["reader_stmts"] - a["reader_stmts"]) + (b["writer_stmts"] - a["writer_stmts"]),
        "pg_kb": round(b["pg_kb"] - a["pg_kb"], 2),
        "lock_wait_ns": b["lock_wait_ns"] - a["lock_wait_ns"],
        "immutable_cache": cache_d,
    }


def sum_obs(items):
    out = {
        "kernel_requests": sum(x["kernel_requests"] for x in items),
        "pg_round_trips": sum(x["pg_round_trips"] for x in items),
        "reader_trips": sum(x["reader_trips"] for x in items),
        "writer_trips": sum(x["writer_trips"] for x in items),
        "pg_statements": sum(x["pg_statements"] for x in items),
        "pg_kb": round(sum(x["pg_kb"] for x in items), 2),
        "lock_wait_ns": sum(x["lock_wait_ns"] for x in items),
        "immutable_cache": {},
    }
    for k in CACHE_COLS:
        out["immutable_cache"][k] = sum(x["immutable_cache"][k] for x in items)
    return out


def write_det(path, length, seed):
    rng = random.Random(seed)
    left = length
    with path.open("wb") as f:
        while left > 0:
            n = min(MIB, left)
            f.write(rng.randbytes(n))
            left -= n


def read_seq(path):
    h = hashlib.sha256()
    lat = []
    fd = os.open(path, os.O_RDONLY)
    try:
        while True:
            t0 = time.perf_counter()
            buf = os.read(fd, READ_BYTES)
            lat.append((time.perf_counter() - t0) * 1000.0)
            if not buf:
                break
            h.update(buf)
    finally:
        os.close(fd)
    return h.hexdigest(), lat


def read_rand_4k(path, file_size, count=32):
    rng = random.Random(1958)
    lat = []
    h = hashlib.sha256()
    fd = os.open(path, os.O_RDONLY)
    try:
        for _ in range(count):
            off = rng.randrange(0, file_size - 4096, 4096)
            t0 = time.perf_counter()
            buf = os.pread(fd, 4096, off)
            lat.append((time.perf_counter() - t0) * 1000.0)
            h.update(buf)
    finally:
        os.close(fd)
    return h.hexdigest(), lat


def read_hot(mount):
    h = hashlib.sha256()
    lat = []
    for i in range(HOT_COUNT):
        p = mount / "hot" / f"h{i:04d}.bin"
        t0 = time.perf_counter()
        data = p.read_bytes()
        lat.append((time.perf_counter() - t0) * 1000.0)
        h.update(data)
    return h.hexdigest(), lat


def seed_cell_dbs(build, pg_port, cell, spec, tmp_parent):
    dbs = []
    for si in range(spec["stores"]):
        db = f"lfs_{cell}_{si}"
        run_cmd(str(PGBIN / "createdb"), "-h", "127.0.0.1", "-p", str(pg_port), "-U", PG_USER, db, env={**os.environ, "PGPASSWORD": PG_PASS})
        sdir = Path(tempfile.mkdtemp(prefix=f"lfs-pgseed-{cell}-{si}-", dir=str(tmp_parent))).resolve()
        home = sdir / "home"
        data = sdir / "data"
        sdata = sdir / "sent"
        home.mkdir()
        data.mkdir()
        sdata.mkdir()
        if spec["hot"]:
            (data / "hot").mkdir()
            for i in range(HOT_COUNT):
                write_det(data / "hot" / f"h{i:04d}.bin", HOT_BYTES, 40_000 + si * 1000 + i)
        (data / "scan").mkdir()
        for wi in range(spec["ws_per_store"]):
            write_det(data / "scan" / f"s{wi}.bin", spec["file_mb"] * MIB, 50_000 + si * 100 + wi)
        if spec["sentinel"]:
            for i in range(SENTINEL_COUNT):
                write_det(sdata / f"x{i:02d}.bin", SENTINEL_BYTES, 60_000 + i)
        env = {**os.environ, "LAYERFS_ROOT": str(home), "LAYERFS_CALLER": "user_bench"}
        run_cmd(str(build), "home", "init", env=env)
        run_cmd(str(build), "store", "connect", "t", f"postgresql://127.0.0.1:{pg_port}/{db}", "--user", PG_USER, "--password-stdin", env=env, input_text=PG_PASS + "\n")
        run_cmd(str(build), "project", "init", "t/p", str(data), env=env)
        if spec["sentinel"]:
            run_cmd(str(build), "project", "init", "t/sentinel", str(sdata), env=env)
        stop_daemons(home)
        shutil.rmtree(sdir, ignore_errors=True)
        dbs.append(db)
    return dbs


def measure_cell_slot(build, proxy, pg_port, cell, spec, dbs, tmp_parent, slot_tag):
    root = Path(tempfile.mkdtemp(prefix=f"lfs-pg-{cell}-", dir=str(tmp_parent))).resolve()
    homes = [root / f"h{i}" for i in range(spec["stores"])]
    envs = [{**os.environ, "LAYERFS_ROOT": str(h), "LAYERFS_CALLER": "user_bench"} for h in homes]
    mounted = [[] for _ in range(spec["stores"])]

    def lfs(si, *args, input_text=None):
        return run_cmd(str(build), *args, env=envs[si], timeout=180, input_text=input_text)

    def mount_ws(si, proj, br):
        m = root / f"m{si}-{br}"
        m.mkdir()
        lfs(si, "branch", "fork", proj, br, "main")
        lfs(si, "workspace", "mount", proj, br, "--host", "--name", br, "--path", str(m))
        mounted[si].append(br)
        return m

    def unmount_ws(si, br):
        if br in mounted[si]:
            lfs(si, "workspace", "unmount", f"host:{br}")
            mounted[si].remove(br)

    def snap(si, br):
        lfs(si, "workspace", "commit", f"host:{br}", "-m", "counts", "--detail")
        return parse_obs(lfs(si, "sandbox", "log", "host", "--store", "t"))

    stop_samp = threading.Event()
    peak_total = [0.0]

    def sampler():
        while not stop_samp.is_set():
            tot = sum(proc_stats(h)[1] for h in homes)
            if tot > peak_total[0]:
                peak_total[0] = tot
            time.sleep(0.05)

    try:
        db_bytes0 = sum(int(psql(pg_port, db, "SELECT pg_database_size(current_database())")) for db in dbs)
        connect_port = proxy.port if proxy is not None else pg_port
        for si, (h, db) in enumerate(zip(homes, dbs)):
            h.mkdir()
            lfs(si, "home", "init")
            lfs(si, "store", "connect", "t", f"postgresql://127.0.0.1:{connect_port}/{db}", "--user", PG_USER, "--password-stdin", input_text=PG_PASS + "\n")
            lfs(si, "store", "attach", "t", "--machine", "linux-host")

        digests = []
        sent_lat = []
        scan_lat = []
        ret_lat = []
        rand_lat = []
        fill_mounts = []
        sent_mounts = []
        scan_mounts = []
        ret_mounts = []
        for si in range(spec["stores"]):
            if spec["hot"]:
                fill_mounts.append((si, f"wf_{slot_tag}_{si}", mount_ws(si, "t/p", f"wf_{slot_tag}_{si}")))
                if spec["sentinel"]:
                    sent_mounts.append((si, f"wsent_{slot_tag}_{si}", mount_ws(si, "t/sentinel", f"wsent_{slot_tag}_{si}")))
            sm = [mount_ws(si, "t/p", f"ws_{slot_tag}_{si}_{wi}") for wi in range(spec["ws_per_store"])]
            scan_mounts.append(sm)
            if spec["hot"]:
                ret_mounts.append(mount_ws(si, "t/p", f"wr_{slot_tag}_{si}"))

        obs_pre = [
            snap(si, f"wf_{slot_tag}_{si}" if spec["hot"] else f"ws_{slot_tag}_{si}_0")
            for si in range(spec["stores"])
        ]
        for h in homes:
            clear_hwm(h)
        rss_start = sum(proc_stats(h)[1] for h in homes)
        t_samp = threading.Thread(target=sampler, daemon=True)
        t_samp.start()

        # Fill phase (hot set + sentinel warmup)
        fill_ms = 0.0
        fill_cpu_ms = 0.0
        if spec["hot"]:
            cpu_f0 = sum(proc_stats(h)[0] for h in homes)
            t_fill0 = time.perf_counter()
            for si, _, wf in fill_mounts:
                dg, _ = read_hot(wf)
                digests.append((f"warm_{si}", dg))
            for _, _, ms in sent_mounts:
                for i in range(SENTINEL_COUNT):
                    _ = (ms / f"x{i:02d}.bin").read_bytes()
            fill_ms = (time.perf_counter() - t_fill0) * 1000.0
            fill_cpu_ms = sum(proc_stats(h)[0] for h in homes) - cpu_f0
            for si, br, _ in fill_mounts:
                unmount_ws(si, br)

        obs0 = [snap(si, f"ws_{slot_tag}_{si}_0") for si in range(spec["stores"])]
        cpu_s0 = sum(proc_stats(h)[0] for h in homes)
        c2s0, s2c0 = proxy.bytes_snapshot() if proxy is not None else (0, 0)

        # Scan phase across all Stores and Workspaces simultaneously
        stop_sent = threading.Event()
        sent_thread = None
        if spec["sentinel"]:
            ms_path = root / f"m0-wsent_{slot_tag}_0"

            def probe():
                i = 0
                while not stop_sent.is_set():
                    ts = time.perf_counter()
                    _ = (ms_path / f"x{i % SENTINEL_COUNT:02d}.bin").read_bytes()
                    sent_lat.append((time.perf_counter() - ts) * 1000.0)
                    i += 1
                    time.sleep(0.01)

            sent_thread = threading.Thread(target=probe, daemon=True)
            sent_thread.start()

        t_scan0 = time.perf_counter()
        tasks = [(si, wi, scan_mounts[si][wi] / "scan" / f"s{wi}.bin") for si in range(spec["stores"]) for wi in range(spec["ws_per_store"])]
        with concurrent.futures.ThreadPoolExecutor(max_workers=len(tasks)) as ex:
            for (si, wi, _), (dg, lat) in zip(tasks, ex.map(lambda t: read_seq(t[2]), tasks)):
                digests.append((f"scan_{si}_{wi}", dg))
                scan_lat.extend(lat)
        if sent_thread is not None:
            stop_sent.set()
            sent_thread.join(timeout=5)
        if cell == "opposite":
            dg4, rand_lat = read_rand_4k(scan_mounts[0][0] / "scan" / "s0.bin", spec["file_mb"] * MIB)
            digests.append(("rand4k", dg4))
        scan_ms = (time.perf_counter() - t_scan0) * 1000.0
        c2s_scan, s2c_scan = proxy.bytes_snapshot() if proxy is not None else (0, 0)
        cpu_s1 = sum(proc_stats(h)[0] for h in homes)
        threads_max = max(proc_stats(h)[3] for h in homes)
        obs_scan = [snap(si, f"ws_{slot_tag}_{si}_0") for si in range(spec["stores"])]

        for si in range(spec["stores"]):
            for wi in range(spec["ws_per_store"]):
                unmount_ws(si, f"ws_{slot_tag}_{si}_{wi}")
            if spec["sentinel"]:
                unmount_ws(si, f"wsent_{slot_tag}_{si}")

        # Return phase from distinct pre-mounted Workspaces
        ret_ms = 0.0
        ret_cpu_ms = 0.0
        c2s_r0, s2c_r0 = (0, 0)
        c2s_r1, s2c_r1 = (0, 0)
        obs_ret = obs_scan
        if spec["hot"]:
            cpu_r0 = sum(proc_stats(h)[0] for h in homes)
            c2s_r0, s2c_r0 = proxy.bytes_snapshot() if proxy is not None else (0, 0)
            t_ret0 = time.perf_counter()
            with concurrent.futures.ThreadPoolExecutor(max_workers=len(ret_mounts)) as ex:
                for si, (dg, lat) in enumerate(ex.map(read_hot, ret_mounts)):
                    digests.append((f"ret_{si}", dg))
                    ret_lat.extend(lat)
            ret_ms = (time.perf_counter() - t_ret0) * 1000.0
            c2s_r1, s2c_r1 = proxy.bytes_snapshot() if proxy is not None else (0, 0)
            ret_cpu_ms = sum(proc_stats(h)[0] for h in homes) - cpu_r0
            obs_ret = [snap(si, f"wr_{slot_tag}_{si}") for si in range(spec["stores"])]

        # Drain phase (unmount return Workspaces)
        drain_ms = 0.0
        drain_cpu_ms = 0.0
        if spec["hot"]:
            cpu_d0 = sum(proc_stats(h)[0] for h in homes)
            t_drain0 = time.perf_counter()
            for si in range(spec["stores"]):
                unmount_ws(si, f"wr_{slot_tag}_{si}")
            drain_ms = (time.perf_counter() - t_drain0) * 1000.0
            drain_cpu_ms = sum(proc_stats(h)[0] for h in homes) - cpu_d0

        cycle_ms = fill_ms + scan_ms + ret_ms + drain_ms
        scan_cpu_ms = cpu_s1 - cpu_s0
        total_cpu_ms = fill_cpu_ms + scan_cpu_ms + ret_cpu_ms + drain_cpu_ms
        stop_samp.set()
        t_samp.join(timeout=2)
        rss_post = sum(proc_stats(h)[1] for h in homes)
        hwm_end = sum(proc_stats(h)[2] for h in homes)
        time.sleep(0.5)
        rss_idle = sum(proc_stats(h)[1] for h in homes)
        db_bytes1 = sum(int(psql(pg_port, db, "SELECT pg_database_size(current_database())")) for db in dbs)

        d_fill = sum_obs([delta_obs(a, b) for a, b in zip(obs_pre, obs0)]) if spec["hot"] else {}
        d_scan = sum_obs([delta_obs(a, b) for a, b in zip(obs0, obs_scan)])
        d_ret = sum_obs([delta_obs(a, b, fresh_fuse=True) for a, b in zip(obs_scan, obs_ret)]) if spec["hot"] else {}
        d_total = sum_obs([delta_obs(a, b, fresh_fuse=spec["hot"]) for a, b in zip(obs0, obs_ret)])
        if spec["hot"]:
            d_total["kernel_requests"] = d_scan["kernel_requests"] + d_ret["kernel_requests"]
        if spec["hot"] and d_ret["kernel_requests"] <= 0:
            raise RuntimeError(f"{cell}: return phase did not reach daemon")

        wire_kb = (
            ((c2s_scan - c2s0) + (s2c_scan - s2c0) + (c2s_r1 - c2s_r0) + (s2c_r1 - s2c_r0)) / 1000.0
            if proxy is not None
            else d_total["pg_kb"]
        )

        digests.sort()
        return {
            "same": hashlib.sha256(json.dumps(digests).encode()).hexdigest(),
            "time_ms": cycle_ms,
            "fill_time_ms": fill_ms,
            "scan_time_ms": scan_ms,
            "return_time_ms": ret_ms,
            "drain_time_ms": drain_ms,
            "cpu_ms": total_cpu_ms,
            "scan_cpu_ms": scan_cpu_ms,
            "return_cpu_ms": ret_cpu_ms,
            "start_memory_mb": rss_start,
            "peak_memory_mb": max(peak_total[0], hwm_end),
            "post_drain_memory_mb": rss_post,
            "idle_memory_mb": rss_idle,
            "disk_kb": (db_bytes1 - db_bytes0) / 1000.0,
            "threads": threads_max,
            "proxy_wire_kb": wire_kb,
            "scan_p50_ms": pct(scan_lat, 50),
            "scan_p95_ms": pct(scan_lat, 95),
            "scan_p99_ms": pct(scan_lat, 99),
            "ret_p50_ms": pct(ret_lat, 50),
            "ret_p95_ms": pct(ret_lat, 95),
            "ret_p99_ms": pct(ret_lat, 99),
            "rand4k_p50_ms": pct(rand_lat, 50),
            "rand4k_p95_ms": pct(rand_lat, 95),
            "sentinel_p50_ms": pct(sent_lat, 50),
            "sentinel_p95_ms": pct(sent_lat, 95),
            "sentinel_p99_ms": pct(sent_lat, 99),
            "counts": d_total,
            "fill_counts": d_fill,
            "scan_counts": d_scan,
            "return_counts": d_ret,
        }
    finally:
        for si in range(spec["stores"]):
            for br in list(mounted[si]):
                with contextlib.suppress(Exception):
                    lfs(si, "workspace", "unmount", f"host:{br}")
            stop_daemons(homes[si])
        shutil.rmtree(root, ignore_errors=True)


def table(head, rows):
    print("| " + " | ".join(head) + " |\n| --- |" + " ---: |" * (len(head) - 1))
    for row in rows:
        print("| " + " | ".join(row) + " |")
    print()


def main():
    if os.geteuid() == 0:
        sys.exit("must run as non-root user (e.g. bench)")
    ap = argparse.ArgumentParser()
    ap.add_argument("main_bin")
    ap.add_argument("change_bin")
    ap.add_argument("main_commit")
    ap.add_argument("change_commit")
    ap.add_argument("--rtt-ms", type=int, default=0, choices=(0, 10))
    ap.add_argument("--aa-out")
    ap.add_argument("--aa-in")
    ap.add_argument("--skip-write", action="store_true")
    args = ap.parse_args()

    case = f"pg_concurrent_scans_{'loopback' if args.rtt_ms == 0 else '10ms_rtt'}"
    builds = [Path(args.main_bin).resolve(), Path(args.change_bin).resolve()]
    busy = os.getloadavg()[0] > (os.cpu_count() or 1) / 2
    tmp_parent = Path(tempfile.mkdtemp(prefix="lfs1958-pg-", dir="/var/tmp")).resolve()
    pg_dir = tmp_parent / "pgdata"
    pg_port = free_port()
    proxy = None
    began = time.monotonic()
    result = {}
    metrics = (
        "time_ms", "fill_time_ms", "scan_time_ms", "return_time_ms", "drain_time_ms",
        "cpu_ms", "scan_cpu_ms",
        "return_cpu_ms", "start_memory_mb", "peak_memory_mb", "post_drain_memory_mb",
        "idle_memory_mb", "disk_kb", "threads", "proxy_wire_kb",
        "scan_p50_ms", "scan_p95_ms", "scan_p99_ms",
        "ret_p50_ms", "ret_p95_ms", "ret_p99_ms",
        "rand4k_p50_ms", "rand4k_p95_ms",
        "sentinel_p50_ms", "sentinel_p95_ms", "sentinel_p99_ms",
    )
    try:
        start_pg(pg_dir, pg_port)
        proxy = DelayProxy(pg_port, (args.rtt_ms / 2.0) / 1000.0) if args.rtt_ms > 0 else None
        slot_seq = 0
        for cell, spec in CELLS.items():
            dbs = seed_cell_dbs(builds[0], pg_port, cell, spec, tmp_parent)
            runs = [[], []]
            for pair in range(3):
                for arm in (0, 1) if pair % 2 == 0 else (1, 0):
                    slot_seq += 1
                    rec = measure_cell_slot(builds[arm], proxy, pg_port, cell, spec, dbs, tmp_parent, f"s{slot_seq}")
                    if rec["same"] != (runs[0][0]["same"] if runs[0] else rec["same"]):
                        sys.exit(f"stopped: digest mismatch on {cell} pair={pair} arm={arm}")
                    runs[arm].append(rec)
            pairs = {k: [[round(a[k], 2), round(b[k], 2)] for a, b in zip(*runs)] for k in metrics}
            c0, c1 = runs[0][0]["counts"], runs[1][0]["counts"]
            fc0, fc1 = runs[0][0]["fill_counts"], runs[1][0]["fill_counts"]
            sc0, sc1 = runs[0][0]["scan_counts"], runs[1][0]["scan_counts"]
            rc0, rc1 = runs[0][0]["return_counts"], runs[1][0]["return_counts"]
            result[cell] = {
                "scan_mbs": spec["stores"] * spec["ws_per_store"] * spec["file_mb"],
                **{k: [round(median(p[a] for p in pairs[k]), 2) for a in (0, 1)] for k in metrics},
                "pairs": pairs,
                "counts": {k: [c0.get(k), c1.get(k)] for k in c0},
                "fill_counts": {k: [fc0.get(k), fc1.get(k)] for k in fc0} if fc0 else {},
                "scan_counts": {k: [sc0.get(k), sc1.get(k)] for k in sc0},
                "return_counts": {k: [rc0.get(k), rc1.get(k)] for k in rc0} if rc0 else {},
            }
    finally:
        if proxy is not None:
            proxy.close()
        stop_pg(pg_dir)
        shutil.rmtree(tmp_parent, ignore_errors=True)

    rows = []
    for cell in ("large", "small", "2x1x1", "1x1x4", "opposite"):
        r = result[cell]
        rows.append([
            f"{cell} ({r['scan_mbs']} MiB)",
            f"{r['time_ms'][0]} -> {r['time_ms'][1]}",
            f"{r['scan_time_ms'][0]} -> {r['scan_time_ms'][1]}",
            f"{r['return_time_ms'][0]} -> {r['return_time_ms'][1]}",
            f"{r['peak_memory_mb'][0]} -> {r['peak_memory_mb'][1]}",
            f"{r['counts']['pg_round_trips'][0]} -> {r['counts']['pg_round_trips'][1]}",
            f"{r['proxy_wire_kb'][0]} -> {r['proxy_wire_kb'][1]}",
        ])
    table([case, "Cycle ms", "Scan ms", "Return ms", "Peak MB", "PG trips", "Wire KB"], rows)
    print(f"All digests matched. Took {time.monotonic() - began:.1f}s. busy={busy}")

    if args.aa_out:
        Path(args.aa_out).write_text(json.dumps(result, indent=2) + "\n")
    if builds[0] == builds[1] or args.skip_write:
        print("A/A or --skip-write: result.json not written.")
        return

    entry = {
        "goal": "time_ms",
        "env": {
            "os": platform.platform(terse=True),
            "cpu": f"{platform.machine()}, {os.cpu_count()} cores",
            "store": "postgresql 17.12",
            "rtt_ms": args.rtt_ms,
            "shared_buffers": "128MB",
            "jit": "off",
            "warnings": ["the machine was busy"] if busy else [],
        },
        "small": result["small"],
        "large": result["large"],
        "opposite": result["opposite"],
        "topology_cells": {"2x1x1": result["2x1x1"], "1x1x4": result["1x1x4"]},
    }
    if args.aa_in:
        entry["aa_noise"] = json.loads(Path(args.aa_in).read_text())
    out_path = HERE / "result.json"
    whole = json.loads(out_path.read_text()) if out_path.exists() else {"cases": {}}
    whole["main"], whole["change"] = args.main_commit, args.change_commit
    whole["cases"].setdefault(case, {})["fuse"] = entry
    out_path.write_text(json.dumps(whole, indent=2) + "\n")


if __name__ == "__main__":
    main()
