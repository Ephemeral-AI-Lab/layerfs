#!/usr/bin/env python3
"""Benchmark case: foreground writes, overwrites, and deletes during Commit.

    python3 write_during_commit.py <main's layerfs> <change's layerfs> [<main commit> <change commit>] [options]

Sizes:
  - small: 1 Workspace (1 writer thread doing write/overwrite/delete while Commit runs)
  - large: 4 Workspaces (4 writer threads doing write/overwrite/delete while Commit runs on ws0)

Step 9 additions (#469): the first AFTER_OPS operations of each writer after the
Commit returns (after_p50_ms, after_p95_ms), the bytes written during the Commit
(commit_write_mb), the overlay before the Commit (overlay_base_mb) and its peak
(overlay_peak_mb), and the daemons' threads once idle (idle_threads).

Measured metrics:
  - write_p50_ms, write_p95_ms (across write/overwrite/delete operations during Commit)
  - commit_time_ms (wall time of the concurrent Commit on ws0)
  - cpu_ms, peak_memory_mb, idle_memory_mb
  - store_bytes (and disk_kb delta), overlay_peak_bytes

Supports --store sqlite|postgresql (PG with managed Docker + 10 ms netem delay by default)
and --mount fuse|nfs (auto-selected by platform). No third-party dependencies.
"""
import argparse
import contextlib
import json
import math
import os
import platform
import re
import resource
import secrets
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path
from statistics import median

CASE = "write_during_commit"
GOAL = "write_p95_ms"
SIZES = {"small": 1, "large": 4}
PAIRS = 3
DEFAULT_LIMIT = 120
SEED_FILES = 150
SEED_BYTES = 128 * 1024  # ~19.2 MB deterministic seed per run
AFTER_OPS = 30
WRITE_BYTES = 16 * 1024
HERE = Path(__file__).resolve().parent
MAC = sys.platform == "darwin"

FUSE_OPS = (
    "lookup forget batch_forget getattr setattr readlink mknod mkdir unlink "
    "rmdir symlink rename link open read write flush release fsync opendir "
    "readdir readdirplus releasedir fsyncdir statfs setxattr getxattr "
    "listxattr removexattr access create getlk setlk bmap ioctl poll "
    "fallocate lseek copy_file_range"
).split()
NO_REPLY = ("forget", "batch_forget")
FUSE_ROW, SQL_ROW, OVERLAY_ROW, FAMILIES, COMMIT_IDX = 47, 61, 17, 12, 2


def run_cmd(*command, timeout=120, **options):
    return subprocess.run(
        command, check=True, text=True, stdout=subprocess.PIPE, timeout=timeout, **options
    ).stdout


def daemons(home):
    if MAC:
        lines = run_cmd("ps", "-axo", "pid=,command=").splitlines()
        found = [line.split(None, 1) for line in lines if line.strip()]
    else:
        found = []
        for path in Path("/proc").glob("[0-9]*/cmdline"):
            try:
                found.append((path.parent.name, path.read_text().replace("\0", " ")))
            except OSError:
                pass
    return [int(pid) for pid, cmd in found if "layerfs-daemon" in cmd and str(home) in cmd]


def stop_daemons(home):
    for sent in (signal.SIGTERM, signal.SIGKILL):
        for pid in daemons(home):
            with contextlib.suppress(ProcessLookupError):
                os.kill(pid, sent)
        for _ in range(100):
            if not daemons(home):
                return
            time.sleep(0.05)


def usage(home):
    cpu = now = peak = 0.0
    for pid in daemons(home):
        try:
            if MAC:
                text = run_cmd("ps", "-o", "time=", "-p", str(pid)).strip()
                minutes, seconds = text.rsplit(":", 1)
                cpu += (int(minutes) * 60 + float(seconds)) * 1000
                fp = run_cmd("footprint", "-f", "bytes", "-p", str(pid))
                now += int(re.search(r"phys_footprint: (\d+)", fp)[1]) / 1e6
                peak += int(re.search(r"phys_footprint_peak: (\d+)", fp)[1]) / 1e6
            else:
                fields = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
                cpu += (int(fields[11]) + int(fields[12])) * 1000 / os.sysconf("SC_CLK_TCK")
                st = Path(f"/proc/{pid}/status").read_text()
                now += int(re.search(r"VmRSS:\s+(\d+)", st)[1]) / 1e3
                peak += int(re.search(r"VmHWM:\s+(\d+)", st)[1]) / 1e3
        except (OSError, subprocess.SubprocessError, TypeError, AttributeError, ValueError):
            pass
    return cpu, now, peak


def sqlite_store_bytes(home, store_name="t"):
    store = home / "home" / "store" / store_name / "store.sqlite"
    side = store.with_name("store.sqlite-wal")
    for _ in range(60):
        if not side.exists() or side.stat().st_size == 0:
            break
        time.sleep(0.05)
    total = store.stat().st_size if store.exists() else 0
    if side.exists():
        total += side.stat().st_size
    return total


def overlay_bytes(home):
    store_dir = (home / "home" / "store").resolve()
    total = 0
    for pattern in ("*.sqlite", "*.sqlite-wal", "*.sqlite-shm"):
        for path in home.rglob(pattern):
            try:
                if store_dir in path.resolve().parents:
                    continue
                if "overlay" in path.parts and path.name != "template.sqlite":
                    total += path.stat().st_size
            except OSError:
                pass
    return total


def _parse_obs_snapshot(path):
    with open(path, encoding="utf-8") as log:
        lines = [json.loads(line) for line in log if line.startswith('{"layerfs_observation"')]
    if not lines:
        raise RuntimeError("no layerfs_observation records found in sandbox log")
    last_scope = lines[-1]["scope"]
    last = [line for line in lines if line["scope"] == last_scope]

    def rows(section, length):
        found = {r["index"]: r["values"] for r in last if r["section"] == section and r["available"]}
        if any(len(vals) != length for vals in found.values()):
            raise RuntimeError(f"observation section {section} row length changed")
        return found

    counts, kinds = {}, {}
    for values in rows(26, FUSE_ROW).values():
        kinds = {name: n for name, n in zip(FUSE_OPS, values) if name not in NO_REPLY}
    sessions = list(rows(13, SQL_ROW).values()) + list(rows(14, SQL_ROW).values())
    overlay = rows(2, OVERLAY_ROW)
    background = rows(3, OVERLAY_ROW)
    if not sessions or len(overlay) != FAMILIES or len(background) != FAMILIES:
        raise RuntimeError("observation snapshot is incomplete")

    def total(col):
        return sum(vals[col] for vals in sessions)

    if total(-4):
        counts["pg_round_trips"] = total(-6)
        counts["pg_statements"] = total(0)
        counts["pg_kb"] = total(-3) / 1000
    else:
        counts["store_sqlite_statements"] = total(0)
        counts["store_sqlite_write_commits"] = total(12)
        counts["store_sqlite_full_scan_steps"] = total(2)
    both = list(overlay.values()) + list(background.values())
    counts["overlay_sqlite_statements"] = sum(vals[1] for vals in both)
    counts["overlay_sqlite_commits"] = overlay[COMMIT_IDX][1] + background[COMMIT_IDX][1]
    counts["overlay_sqlite_full_scan_steps"] = sum(vals[8] for vals in both)
    return counts, kinds


def _parse_nfsstat(path):
    with open(path, encoding="utf-8") as f:
        calls = json.load(f)["Client Info"]["NFSv3 RPC Counts"]
    return {k.lower(): int(v) for k, v in calls.items()}


def diff_counts(before_log, after_log, before_nfs=None, after_nfs=None):
    counts_py = HERE.parent / "counts.py"
    if counts_py.exists():
        args = [sys.executable, str(counts_py), str(before_log), str(after_log)]
        if before_nfs and after_nfs:
            args += [str(before_nfs), str(after_nfs)]
        return json.loads(run_cmd(*args))
    (cb, kb), (ca, ka) = _parse_obs_snapshot(before_log), _parse_obs_snapshot(after_log)
    if before_nfs and after_nfs:
        kb, ka = _parse_nfsstat(before_nfs), _parse_nfsstat(after_nfs)
    kinds = {k: round(ka[k] - kb.get(k, 0), 1) for k in ka if round(ka[k] - kb.get(k, 0), 1) != 0}
    res = {}
    if ka:
        res = {"kernel_requests": sum(kinds.values()), "kernel_requests_by_type": kinds}
    for k, v in ca.items():
        d = round(v - cb.get(k, 0), 1)
        if d < 0:
            raise RuntimeError(f"counter {k} decreased between snapshots")
        res[k] = d
    return res


def fetch_latest_obs_log(layerfs, out_path, store_name="t", max_pages=10):
    chunks = []
    cursor = None
    for _ in range(max_pages):
        args = ["sandbox", "log", "host", "--store", store_name, "--limit", "500", "--json"]
        if cursor:
            args += ["--cursor", cursor]
        data = json.loads(layerfs(*args))
        chunks.append([item["text"] for item in data.get("items", [])])
        merged = [ln for page in reversed(chunks) for ln in page]
        obs = []
        for ln in merged:
            if ln.startswith('{"layerfs_observation"'):
                try:
                    obs.append(json.loads(ln))
                except json.JSONDecodeError:
                    pass
        if obs:
            last_scope = obs[-1]["scope"]
            secs = {o["section"] for o in obs if o["scope"] == last_scope and o.get("available")}
            if 2 in secs and 3 in secs and (13 in secs or 14 in secs):
                break
        cursor = data.get("next_cursor")
        if not cursor:
            break
    out_path.write_text("\n".join(merged) + "\n", encoding="utf-8")


def percentile(values, q):
    if not values:
        return 0.0
    s = sorted(values)
    idx = min(len(s) - 1, max(0, int(math.ceil(len(s) * q)) - 1))
    return s[idx]


class PgManager:
    def __init__(self, delay_ms=10, pg_url=None, pg_user=None, pg_password_env=None):
        self.delay_ms = delay_ms
        self.ext_url = pg_url
        self.ext_user = pg_user
        self.ext_password = os.environ.get(pg_password_env, "") if pg_password_env else None
        self.container = None
        self.network = None
        self.ip = None
        self.password = None
        self.user = "postgres"
        self.seq = 0
        self.netem_applied = False

    def start(self):
        if self.ext_url:
            if not self.ext_user:
                raise RuntimeError("--pg-user is required when --pg-url is set")
            self.user = self.ext_user
            self.password = self.ext_password or ""
            return
        if not shutil.which("docker"):
            raise RuntimeError("docker is not available for managed PostgreSQL benchmark")
        token = secrets.token_hex(4)
        self.network = f"lfs-bench-pgnet-{token}"
        self.container = f"lfs-bench-pg-{token}"
        self.password = secrets.token_hex(12)
        run_cmd("docker", "network", "create", self.network, timeout=30)
        try:
            run_cmd(
                "docker", "run", "-d", "--name", self.container,
                "--network", self.network,
                "--cap-add", "NET_ADMIN",
                "-e", f"POSTGRES_PASSWORD={self.password}",
                "-e", "POSTGRES_DB=postgres",
                "postgres:17-bookworm",
                "-c", "fsync=off",
                "-c", "synchronous_commit=off",
                timeout=60,
            )
            for _ in range(80):
                res = subprocess.run(
                    ["docker", "exec", self.container, "pg_isready", "-h", "localhost", "-U", "postgres"],
                    stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=10,
                )
                if res.returncode == 0:
                    break
                time.sleep(0.25)
            else:
                raise RuntimeError("PostgreSQL container did not become ready in time")
            self.ip = run_cmd(
                "docker", "inspect", "-f",
                f"{{{{(index .NetworkSettings.Networks \"{self.network}\").IPAddress}}}}",
                self.container, timeout=15,
            ).strip()
            if self.delay_ms > 0:
                self._apply_netem()
        except Exception:
            self.stop()
            raise

    def _apply_netem(self):
        if not shutil.which("tc"):
            raise RuntimeError("tc is not available to apply PostgreSQL network delay")
        iflink = run_cmd(
            "docker", "exec", self.container, "cat", "/sys/class/net/eth0/iflink", timeout=10
        ).strip()
        veth = None
        for idx_path in Path("/sys/class/net").glob("veth*/ifindex"):
            try:
                if idx_path.read_text().strip() == iflink:
                    veth = idx_path.parent.name
                    break
            except OSError:
                pass
        if not veth:
            raise RuntimeError("could not locate host veth interface for PostgreSQL container")
        run_cmd(
            "sudo", "-n", "tc", "qdisc", "replace", "dev", veth,
            "root", "netem", "delay", f"{self.delay_ms}ms", timeout=15,
        )
        self.netem_applied = True

    def create_db(self):
        self.seq += 1
        db = f"bench_{self.seq}_{secrets.token_hex(2)}"
        run_cmd("docker", "exec", self.container, "createdb", "-U", self.user, db, timeout=30)
        return db, f"postgresql://{self.ip}:5432/{db}?sslmode=disable"

    def db_bytes(self, db):
        if self.ext_url:
            return 0
        out = run_cmd(
            "docker", "exec", self.container, "psql",
            "-U", self.user, "-d", db, "-Atc",
            "SELECT pg_database_size(current_database());", timeout=15,
        ).strip()
        return int(out)

    def stop(self):
        if self.container:
            subprocess.run(
                ["docker", "rm", "-f", self.container],
                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=30,
            )
            self.container = None
        if self.network:
            subprocess.run(
                ["docker", "network", "rm", self.network],
                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=30,
            )
            self.network = None


def deterministic_chunk(idx, size):
    base = f"bench-payload-{idx:04d}|".encode()
    reps = (size + len(base) - 1) // len(base)
    return (base * reps)[:size]


def writer_worker(ws_mount, idx, stop_event, latencies, ops_counter, errors):
    """Continuously write, overwrite, and delete files while Commit is running.

    Each latency is recorded as (start, milliseconds, payload bytes)."""
    payload_new = deterministic_chunk(idx * 1000 + 1, 16 * 1024)
    payload_ovr = deterministic_chunk(idx * 1000 + 2, 16 * 1024)
    step = 0
    wdir = ws_mount / "live"
    try:
        wdir.mkdir(exist_ok=True)
        while not stop_event.is_set():
            p = wdir / f"op_{step % 20:02d}.bin"
            # write
            t0 = time.perf_counter()
            p.write_bytes(payload_new)
            latencies.append((t0, (time.perf_counter() - t0) * 1000, WRITE_BYTES))
            ops_counter[0] += 1
            if stop_event.is_set():
                break
            # overwrite
            t0 = time.perf_counter()
            p.write_bytes(payload_ovr)
            latencies.append((t0, (time.perf_counter() - t0) * 1000, WRITE_BYTES))
            ops_counter[0] += 1
            if stop_event.is_set():
                break
            # delete
            t0 = time.perf_counter()
            p.unlink(missing_ok=True)
            latencies.append((t0, (time.perf_counter() - t0) * 1000, 0))
            ops_counter[0] += 1
            step += 1
    except Exception as exc:
        errors.append(f"ws{idx}: {type(exc).__name__}: {exc}")


def measure_one(build, ws_count, store_mode, pg_mgr, mount_mode, seed_files=SEED_FILES):
    root = Path(tempfile.mkdtemp(prefix="lfs-bench-wc-", dir="/tmp")).resolve()
    home, data = root / "home", root / "data"
    mounts = [root / f"m{i}" for i in range(ws_count)]
    mounted_names = []
    env = {**os.environ, "LAYERFS_ROOT": str(home), "LAYERFS_CALLER": "user_bench"}

    def layerfs(*words, stdin_text=None):
        return run_cmd(str(build), *words, env=env, input=stdin_text, timeout=180)

    def snapshot(name):
        log_path = root / f"{name}.log"
        fetch_latest_obs_log(layerfs, log_path, store_name="t")
        nfs_path = None
        if mount_mode == "nfs":
            nfs_path = root / f"{name}.json"
            nfs_path.write_text(run_cmd("nfsstat", "-c", "-f", "JSON"))
        return log_path, nfs_path

    db_name = None
    try:
        home.mkdir()
        data.mkdir()
        (data / "base.txt").write_text("seed\n", encoding="utf-8")
        for m in mounts:
            m.mkdir()

        layerfs("home", "init")
        if store_mode == "postgresql":
            db_name, url = pg_mgr.create_db()
            layerfs(
                "store", "connect", "t", url,
                "--user", pg_mgr.user, "--password-stdin",
                stdin_text=pg_mgr.password + "\n",
            )
            host_machine = "macos-host" if MAC else "linux-host"
            layerfs("store", "attach", "t", "--machine", host_machine)
        else:
            layerfs("store", "create", "t")
        layerfs("project", "init", "t/p", str(data))

        for i in range(ws_count):
            br = f"w{i}"
            layerfs("branch", "fork", "t/p", br, "main")
            layerfs("workspace", "mount", "t/p", br, "--host", "--name", br, "--path", str(mounts[i]))
            mounted_names.append(br)

        # Unmeasured setup: stage payload in ws0 so Commit has substantial real work.
        stage_dir = mounts[0] / "bulk"
        stage_dir.mkdir()
        for i in range(seed_files):
            (stage_dir / f"b{i:04d}.bin").write_bytes(deterministic_chunk(i, SEED_BYTES))

        # Take baseline counts via a no-op commit on a separate workspace? No, read before commit on ws0.
        layerfs("workspace", "commit", "host:w0", "-m", "baseline", "--detail")
        # Wait: stage fresh uncommitted payload for the measured commit.
        stage2 = mounts[0] / "bulk2"
        stage2.mkdir()
        for i in range(seed_files):
            (stage2 / f"c{i:04d}.bin").write_bytes(deterministic_chunk(10000 + i, SEED_BYTES))

        s_before = snapshot("before")
        store_before = pg_mgr.db_bytes(db_name) if store_mode == "postgresql" else sqlite_store_bytes(home)
        ov_base = overlay_bytes(home)
        ov_peak = [ov_base]
        cpu0, _, _ = usage(home)
        ru0 = resource.getrusage(resource.RUSAGE_CHILDREN)

        stop_event = threading.Event()
        all_latencies = [[] for _ in range(ws_count)]
        all_ops = [[0] for _ in range(ws_count)]
        errors = []

        def poll_overlay():
            while not stop_event.is_set():
                sz = overlay_bytes(home)
                if sz > ov_peak[0]:
                    ov_peak[0] = sz
                time.sleep(0.015)

        poller = threading.Thread(target=poll_overlay, daemon=True)
        poller.start()

        threads = [
            threading.Thread(
                target=writer_worker,
                args=(mounts[i], i, stop_event, all_latencies[i], all_ops[i], errors),
            )
            for i in range(ws_count)
        ]
        for t in threads:
            t.start()
        time.sleep(0.02)  # let writers start issuing writes before Commit begins

        t0 = time.perf_counter()
        layerfs("workspace", "commit", "host:w0", "-m", "measured", "--detail")
        t_end = time.perf_counter()
        commit_ms = (t_end - t0) * 1000

        # The first AFTER_OPS operations of every writer after the answer,
        # bounded by 10 s.
        deadline = time.perf_counter() + 10
        while time.perf_counter() < deadline and not errors:
            if all(sum(1 for e in list(lst) if e[0] >= t_end) >= AFTER_OPS for lst in all_latencies):
                break
            time.sleep(0.01)

        stop_event.set()
        for t in threads:
            t.join(timeout=30)
        poller.join(timeout=5)
        if errors:
            raise RuntimeError("; ".join(errors))

        ru1 = resource.getrusage(resource.RUSAGE_CHILDREN)
        cpu1, _, peak1 = usage(home)
        time.sleep(0.5)
        idle_threads = 0
        for pid in daemons(home):
            with contextlib.suppress(OSError, TypeError):
                st = Path(f"/proc/{pid}/status").read_text()
                idle_threads += int(re.search(r"Threads:\s+(\d+)", st)[1])
        s_after = snapshot("after")
        store_after = pg_mgr.db_bytes(db_name) if store_mode == "postgresql" else sqlite_store_bytes(home)
        _, idle_mb, peak2 = usage(home)
        ov_peak[0] = max(ov_peak[0], overlay_bytes(home))

        cpu_calls = (ru1.ru_utime + ru1.ru_stime - ru0.ru_utime - ru0.ru_stime) * 1000
        during = [e for lst in all_latencies for e in lst if t0 <= e[0] < t_end]
        flat_lats = [e[1] for e in during]
        after = [v for lst in all_latencies
                 for v in [e[1] for e in lst if e[0] >= t_end][:AFTER_OPS]]
        commit_write = sum(e[2] for e in during)
        counts = diff_counts(s_before[0], s_after[0], s_before[1], s_after[1])
        total_ops = sum(o[0] for o in all_ops)

        # Deterministic correctness check: ws0 bulk2 exists and has exact file count.
        exported = sorted(p.name for p in stage2.iterdir())
        same = (len(exported), exported[0], exported[-1])

        return {
            "same": same,
            "commit_time_ms": commit_ms,
            "write_p50_ms": percentile(flat_lats, 0.50),
            "write_p95_ms": percentile(flat_lats, 0.95),
            "after_p50_ms": percentile(after, 0.50),
            "after_p95_ms": percentile(after, 0.95),
            "after_ops": float(len(after)),
            "commit_write_mb": commit_write / 1e6,
            "overlay_base_mb": ov_base / 1e6,
            "overlay_peak_mb": ov_peak[0] / 1e6,
            "idle_threads": float(idle_threads),
            "write_ops": float(total_ops),
            "cpu_ms": (cpu1 - cpu0) + cpu_calls,
            "peak_memory_mb": max(peak1, peak2),
            "idle_memory_mb": idle_mb,
            "disk_kb": (store_after - store_before) / 1000.0,
            "store_bytes": float(store_after),
            "overlay_peak_bytes": float(ov_peak[0]),
            "counts": counts,
        }
    finally:
        try:
            for br in reversed(mounted_names):
                with contextlib.suppress(subprocess.SubprocessError):
                    layerfs("workspace", "unmount", f"host:{br}")
        finally:
            stop_daemons(home)
            shutil.rmtree(root, ignore_errors=True)


def table(head, rows):
    print("| " + " | ".join(head) + " |\n| --- |" + " ---: |" * (len(head) - 1))
    for row in rows:
        print("| " + " | ".join(row) + " |")
    print()


def fmt_pair(a, b):
    pct = f" ({(b - a) / a * 100:+.1f}%)" if a else ""
    return f"{a:,.1f} -> {b:,.1f}{pct}"


def parse_args(argv):
    p = argparse.ArgumentParser(description="Benchmark #469: write_during_commit")
    p.add_argument("main_bin")
    p.add_argument("change_bin")
    p.add_argument("commits", nargs="*", help="Optional <main_commit> <change_commit>")
    p.add_argument("--store", choices=("sqlite", "postgresql"), default="sqlite")
    p.add_argument("--mount", choices=("fuse", "nfs"), default="nfs" if MAC else "fuse")
    p.add_argument("--pairs", type=int, default=PAIRS)
    p.add_argument("--limit", type=int, default=DEFAULT_LIMIT)
    p.add_argument("--pg-delay-ms", type=int, default=10)
    p.add_argument("--pg-url", default=None)
    p.add_argument("--pg-user", default=None)
    p.add_argument("--pg-password-env", default=None)
    p.add_argument("--out", default=str(HERE / "result.json"))
    p.add_argument("--write-baseline", action="store_true")
    p.add_argument("--seed-files", type=int, default=SEED_FILES,
                   help="files of 128 KiB staged for each Commit (a longer Commit)")
    return p.parse_args(argv)


def main(argv):
    args = parse_args(argv)
    if len(args.commits) not in (0, 2):
        sys.exit("expected 2 or 4 positional arguments")
    builds = [Path(args.main_bin).resolve(), Path(args.change_bin).resolve()]
    busy = os.getloadavg()[0] > (os.cpu_count() or 1) / 2
    warnings = ["the machine was busy"] if busy else []

    pg_mgr = None
    if args.store == "postgresql":
        pg_mgr = PgManager(
            delay_ms=args.pg_delay_ms,
            pg_url=args.pg_url,
            pg_user=args.pg_user,
            pg_password_env=args.pg_password_env,
        )
        pg_mgr.start()

    result, began = {}, time.monotonic()
    try:
        for name, ws_count in SIZES.items():
            runs = [[], []]
            for pair in range(args.pairs):
                order = (0, 1) if pair % 2 == 0 else (1, 0)
                for arm in order:
                    if time.monotonic() - began > args.limit:
                        sys.exit(f"stopped: over {args.limit} seconds; adjust --limit")
                    rec = measure_one(builds[arm], ws_count, args.store, pg_mgr, args.mount,
                                      args.seed_files)
                    runs[arm].append(rec)
                    if rec["same"] != runs[0][0]["same"]:
                        sys.exit(f"stopped: {name} returned different results between builds")
            num_keys = [k for k in runs[0][0] if k not in ("counts", "same")]
            pairs = {
                k: [[round(a[k], 3) + 0.0, round(b[k], 3) + 0.0] for a, b in zip(*runs)]
                for k in num_keys
            }
            first_c = [arm[0]["counts"] for arm in runs]
            all_ck = list({**first_c[0], **first_c[1]}.keys())
            result[name] = {
                "workspaces": ws_count,
                **{k: [median(pair[arm] for pair in pairs[k]) for arm in (0, 1)] for k in num_keys},
                "pairs": pairs,
                "counts": {k: [c.get(k) for c in first_c] for k in all_ck},
            }
    finally:
        if pg_mgr:
            pg_mgr.stop()

    cols = ["write_p50_ms", "write_p95_ms", "after_p50_ms", "after_p95_ms", "commit_time_ms",
            "write_ops", "commit_write_mb", "overlay_base_mb", "overlay_peak_mb",
            "peak_memory_mb", "idle_memory_mb", "idle_threads", "cpu_ms"]
    headers = [CASE, "p50 ms", "p95 ms", "after p50", "after p95", "Commit ms", "Ops",
               "Commit MB", "Overlay base MB", "Overlay peak MB", "Peak MB", "Idle MB",
               "Threads", "CPU ms"]
    rows = [
        [f"{name}: {SIZES[name]} ws"] + [fmt_pair(*result[name][c]) for c in cols]
        for name in ("small", "large")
    ]
    table(headers, rows)

    ck_show = [k for k in result["large"]["counts"] if k != "kernel_requests_by_type"]
    table(
        ["Count", "1 ws", "4 ws"],
        [
            [k] + [
                f"{result[sz]['counts'].get(k, [0, 0])[0]} -> {result[sz]['counts'].get(k, [0, 0])[1]}"
                for sz in ("small", "large")
            ]
            for k in ck_show
        ],
    )
    print(f"Same results on both builds. Store={args.store}, Mount={args.mount}. Took {time.monotonic() - began:.1f} s.")
    if busy:
        print("Warning: the machine was busy during this run.")

    if builds[0] == builds[1] and not args.write_baseline:
        print("Same build twice: noise check only. result.json not written.")
        return

    out_path = Path(args.out)
    whole = json.loads(out_path.read_text(encoding="utf-8")) if out_path.exists() else {"cases": {}}
    if args.commits:
        whole["main"], whole["change"] = args.commits
    else:
        vers = [json.loads(run_cmd(str(b), "--version", "--json"))["commit"] for b in builds]
        whole["main"], whole["change"] = vers
    entry_key = args.mount if args.store == "sqlite" else f"{args.mount}_pg"
    if args.seed_files != SEED_FILES:
        entry_key += f"_seed{args.seed_files}"
    env_info = {
        "os": f"{platform.system()}-{platform.release()}-{platform.machine()}",
        "cpu": f"{platform.machine()}, {os.cpu_count()} cores",
        "mount": args.mount,
        "store": args.store,
        "warnings": warnings,
    }
    if args.store == "postgresql":
        env_info["pg_delay_ms"] = args.pg_delay_ms if pg_mgr and pg_mgr.netem_applied else 0
    whole["cases"].setdefault(CASE, {})[entry_key] = {
        "goal": GOAL,
        "env": env_info,
        **result,
    }
    out_path.write_text(json.dumps(whole, indent=2) + "\n", encoding="utf-8")


if __name__ == "__main__":
    main(sys.argv[1:])
