#!/usr/bin/env python3
"""Standalone 3-pair alternating 6-axis mini-benchmark for layerfs#2013.

    python3 perf/layerfs-2013/prefill_mount.py <main's layerfs> <change's layerfs> <main's Commit> <change's Commit> [options]

Measures cold `layerfs workspace mount --host` followed by the first read of
all committed 4 KiB files in a throwaway LayerFS home. Every timed PostgreSQL
run passes through an in-process per-connection RTT-injecting TCP CountingProxy
so `pg_connections`, `pg_round_trips`, and `pg_kb` are recorded during the
timed runs at the target RTT (no host `tc netem`, no separate latency-off pass).
With the same build twice, prints the noise table and writes nothing.
"""
import argparse
import contextlib
import hashlib
import json
import os
import platform
import queue
import re
import resource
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

HERE = Path(__file__).resolve().parent
# SQLite Stores require a disk-backed filesystem (ext4/xfs/btrfs), not tmpfs /tmp.
WORK_DIR = os.environ.get("TMPDIR") or ("/var/tmp" if Path("/var/tmp").is_dir() else None)
PAIRS = 3
LIMIT = 120
FILE_BYTES = 4096

# layerfs-fuse/src/request/accounting.rs, `Opcode::NAMES`
FUSE_NAMES = (
    "lookup forget batch_forget getattr setattr readlink mknod mkdir unlink "
    "rmdir symlink rename link open read write flush release fsync opendir "
    "readdir readdirplus releasedir fsyncdir statfs setxattr getxattr "
    "listxattr removexattr access create getlk setlk bmap ioctl poll "
    "fallocate lseek copy_file_range"
).split()
NO_REPLY = {"forget", "batch_forget"}
FUSE_ROW, SQL_ROW = 47, 61

CASES = [
    ("small", "postgresql", 10, 30.0),
    ("large", "postgresql", 100, 30.0),
    ("opposite", "postgresql", 1, 0.0),
    ("sqlite_control", "sqlite", 100, 0.0),
]


class CountingProxy:
    """Per-connection RTT-injecting TCP proxy to PostgreSQL.

    Models TCP connect handshake (+1 RTT), client->server flight (+RTT/2), and
    server->client reply flight (+RTT/2) with independent threads per socket so
    concurrent connections overlap and pipelined writes share a single flight.
    """

    def __init__(self, host: str, port: int):
        self.server = (host, port)
        self.lock = threading.Lock()
        self.rtt_s = 0.0
        self.trips = 0
        self.c2s = 0
        self.s2c = 0
        self.conns = 0
        self.listener = socket.create_server(("127.0.0.1", 0), backlog=64)
        self.port = self.listener.getsockname()[1]
        self.alive = True
        threading.Thread(target=self._accept_loop, daemon=True).start()

    def set_rtt(self, rtt_ms: float) -> None:
        with self.lock:
            self.rtt_s = max(0.0, rtt_ms / 1000.0)

    def reset(self) -> None:
        with self.lock:
            self.trips = 0
            self.c2s = 0
            self.s2c = 0
            self.conns = 0

    def snap(self) -> dict:
        with self.lock:
            return {
                "pg_connections": self.conns,
                "pg_round_trips": self.trips,
                "pg_c2s_kb": round(self.c2s / 1024.0, 2),
                "pg_s2c_kb": round(self.s2c / 1024.0, 2),
            }

    def close(self) -> None:
        self.alive = False
        with contextlib.suppress(OSError):
            self.listener.close()

    def _accept_loop(self) -> None:
        while self.alive:
            try:
                client, _ = self.listener.accept()
            except OSError:
                break
            threading.Thread(target=self._handle, args=(client,), daemon=True).start()

    def _handle(self, client: socket.socket) -> None:
        with self.lock:
            rtt_s = self.rtt_s
            self.conns += 1
        if rtt_s > 0.0:
            time.sleep(rtt_s)
        try:
            server = socket.create_connection(self.server)
        except OSError:
            client.close()
            return
        for end in (client, server):
            end.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        answered = [True]
        half = rtt_s / 2.0
        threading.Thread(target=self._pump, args=(client, server, True, answered, half), daemon=True).start()
        threading.Thread(target=self._pump, args=(server, client, False, answered, half), daemon=True).start()

    def _pump(self, src: socket.socket, dst: socket.socket, asks: bool, answered: list, half: float) -> None:
        wq = queue.Queue()
        threading.Thread(target=self._send, args=(dst, wq), daemon=True).start()
        last_due = 0.0
        while True:
            try:
                data = src.recv(1 << 18)
            except OSError:
                data = b""
            if data:
                with self.lock:
                    if asks:
                        self.c2s += len(data)
                        if answered[0]:
                            self.trips += 1
                            answered[0] = False
                    else:
                        self.s2c += len(data)
                        answered[0] = True
                if half > 0.0:
                    now = time.monotonic()
                    due = max(last_due, now + half)
                    last_due = due
                else:
                    due = 0.0
                wq.put((due, data))
            else:
                wq.put((last_due, b""))
                break

    @staticmethod
    def _send(dst: socket.socket, wq: queue.Queue) -> None:
        with contextlib.suppress(OSError):
            while True:
                due, data = wq.get()
                if due > 0.0:
                    rem = due - time.monotonic()
                    if rem > 0.0:
                        time.sleep(rem)
                if not data:
                    dst.shutdown(socket.SHUT_WR)
                    return
                dst.sendall(data)


def make_payload(seed: int, size: int = FILE_BYTES) -> bytes:
    """Deterministic incompressible bytes."""
    buf = bytearray()
    block = 0
    while len(buf) < size:
        buf.extend(hashlib.sha256(f"lfs2013:{seed}:{block}".encode()).digest())
        block += 1
    return bytes(buf[:size])


def populate_dir(target: Path, count: int) -> None:
    target.mkdir(parents=True, exist_ok=True)
    for i in range(count):
        (target / f"f{i:03d}.bin").write_bytes(make_payload(i))


def daemons(home: Path) -> list:
    found = []
    marker = str(home)
    for path in Path("/proc").glob("[0-9]*/cmdline"):
        try:
            cmd = path.read_text().replace("\0", " ")
        except OSError:
            continue
        if "layerfs-daemon" in cmd and marker in cmd:
            found.append(int(path.parent.name))
    return found


def home_processes(home: Path) -> list:
    """Any LayerFS daemon or worker process associated with this throwaway home."""
    found = []
    marker = str(home)
    marker_b = marker.encode()
    me = os.getpid()
    for path in Path("/proc").glob("[0-9]*"):
        try:
            pid = int(path.name)
            if pid == me:
                continue
            cmd = (path / "cmdline").read_text().replace("\0", " ")
        except (OSError, ValueError):
            continue
        if "layerfs" not in cmd:
            continue
        if marker in cmd:
            found.append(pid)
            continue
        try:
            if marker_b in (path / "environ").read_bytes():
                found.append(pid)
        except OSError:
            continue
    return found


def stop_only_daemons(home: Path) -> None:
    """Stop only layerfs-daemon processes so an active host worker stays healthy."""
    for sig in (signal.SIGTERM, signal.SIGKILL):
        for pid in daemons(home):
            with contextlib.suppress(ProcessLookupError):
                os.kill(pid, sig)
        for _ in range(100):
            if not daemons(home):
                return
            time.sleep(0.05)


def stop_daemons(home: Path) -> None:
    for sig in (signal.SIGTERM, signal.SIGKILL):
        for pid in home_processes(home):
            with contextlib.suppress(ProcessLookupError):
                os.kill(pid, sig)
        for _ in range(100):
            if not home_processes(home):
                return
            time.sleep(0.05)


def daemon_usage(home: Path) -> tuple[float, float, float, int]:
    cpu = now = peak = 0.0
    threads = 0
    clk = os.sysconf("SC_CLK_TCK")
    for pid in daemons(home):
        try:
            fields = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
            cpu += (int(fields[11]) + int(fields[12])) * 1000.0 / clk
            st = Path(f"/proc/{pid}/status").read_text()
            now += int(re.search(r"VmRSS:\s+(\d+)", st)[1]) / 1000.0
            peak += int(re.search(r"VmHWM:\s+(\d+)", st)[1]) / 1000.0
            threads += int(re.search(r"Threads:\s+(\d+)", st)[1])
        except (OSError, TypeError, AttributeError, IndexError):
            pass
    return cpu, now, peak, threads


def parse_obs_counts(log_text: str) -> dict:
    lines = [json.loads(line) for line in log_text.splitlines() if line.startswith('{"layerfs_observation"')]
    if not lines:
        return {}
    scope = lines[-1]["scope"]
    last = [line for line in lines if line["scope"] == scope]
    out = {}
    for line in last:
        if line.get("section") == 26 and line.get("available"):
            vals = line.get("values", [])
            if len(vals) == FUSE_ROW:
                kinds = {n: v for n, v in zip(FUSE_NAMES, vals) if n not in NO_REPLY and v}
                out["kernel_requests"] = sum(kinds.values())
                out["kernel_requests_by_type"] = kinds
    sessions = [
        line["values"]
        for line in last
        if line.get("section") in (13, 14) and line.get("available") and len(line.get("values", [])) == SQL_ROW
    ]
    if sessions:
        total = lambda col: sum(v[col] for v in sessions)
        if total(-4):
            out["daemon_pg_round_trips"] = total(-6)
            out["daemon_pg_statements"] = total(0)
            out["daemon_pg_kb"] = round(total(-3) / 1000.0, 2)
        else:
            out["store_sqlite_statements"] = total(0)
            out["store_sqlite_write_commits"] = total(12)
    return out


def pg_db_size_kb(host: str, port: int, user: str, db: str) -> float:
    out = subprocess.run(
        ["psql", "-h", host, "-p", str(port), "-U", user, "-d", db, "-Atc", "SELECT pg_database_size(current_database());"],
        check=True,
        text=True,
        stdout=subprocess.PIPE,
        timeout=30,
    ).stdout.strip()
    return int(out) / 1000.0


def sqlite_size_kb(home: Path, store: str = "t") -> float:
    db = home / "home" / "store" / store / "store.sqlite"
    if not db.exists():
        return 0.0
    wal = db.with_name("store.sqlite-wal")
    for _ in range(40):
        if not wal.exists() or wal.stat().st_size == 0:
            break
        time.sleep(0.05)
    return db.stat().st_size / 1000.0


def run_cmd(cli: Path, env: dict, *words: str, inp: str = None) -> str:
    p = subprocess.run(
        [str(cli), *words],
        env=env,
        input=inp,
        text=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        timeout=LIMIT,
    )
    if p.returncode != 0:
        raise RuntimeError(f"{words}: rc={p.returncode} stderr={p.stderr[:500]}")
    return p.stdout


def seed_pg(cli: Path, pg_host: str, pg_port: int, pg_user: str, db: str, count: int) -> None:
    for sql in (f'DROP DATABASE IF EXISTS "{db}";', f'CREATE DATABASE "{db}";'):
        subprocess.run(
            ["psql", "-h", pg_host, "-p", str(pg_port), "-U", pg_user, "-d", "postgres", "-c", sql],
            check=True,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
            timeout=30,
        )
    root = Path(tempfile.mkdtemp(prefix="lfs2013-seed-", dir=WORK_DIR)).resolve()
    home, data = root / "home", root / "data"
    env = {**os.environ, "LAYERFS_ROOT": str(home), "LAYERFS_CALLER": "bench_2013"}
    try:
        home.mkdir()
        populate_dir(data, count)
        run_cmd(cli, env, "home", "init")
        url = f"postgresql://{pg_host}:{pg_port}/{db}?sslmode=disable"
        run_cmd(cli, env, "store", "connect", "t", url, "--user", pg_user, "--password-stdin", inp="trust\n")
        run_cmd(cli, env, "project", "init", "t/p", str(data))
    finally:
        stop_daemons(home)
        shutil.rmtree(root, ignore_errors=True)


def run_once(
    cli: Path,
    engine: str,
    count: int,
    rtt_ms: float,
    pg_host: str,
    pg_port: int,
    pg_user: str,
    db: str,
    proxy: CountingProxy,
    tag: str,
) -> dict:
    root = Path(tempfile.mkdtemp(prefix="lfs2013-run-", dir=WORK_DIR)).resolve()
    home, data, mount = root / "home", root / "data", root / "mount"
    env = {**os.environ, "LAYERFS_ROOT": str(home), "LAYERFS_CALLER": "bench_2013"}
    mounted = False
    try:
        home.mkdir()
        mount.mkdir()
        run_cmd(cli, env, "home", "init")
        if engine == "postgresql":
            proxy.set_rtt(0.0)
            url = f"postgresql://127.0.0.1:{proxy.port}/{db}?sslmode=disable"
            run_cmd(cli, env, "store", "connect", "t", url, "--user", pg_user, "--password-stdin", inp="trust\n")
            run_cmd(cli, env, "store", "attach", "t", "--machine", "linux-host")
        else:
            populate_dir(data, count)
            run_cmd(cli, env, "store", "create", "t")
            run_cmd(cli, env, "project", "init", "t/p", str(data))
        branch = f"w-{tag.replace('_', '-')}-{time.time_ns() % 1_000_000_000}"
        run_cmd(cli, env, "branch", "fork", "t/p", branch, "main")
        stop_only_daemons(home)

        disk0 = pg_db_size_kb(pg_host, pg_port, pg_user, db) if engine == "postgresql" else sqlite_size_kb(home)
        if engine == "postgresql":
            proxy.set_rtt(rtt_ms)
            proxy.reset()

        ch0 = resource.getrusage(resource.RUSAGE_CHILDREN)
        t0 = time.perf_counter()
        run_cmd(cli, env, "workspace", "mount", "t/p", branch, "--host", "--name", "w", "--path", str(mount))
        mounted = True
        t_mount = time.perf_counter()
        digest = hashlib.sha256()
        for i in range(count):
            digest.update((mount / f"f{i:03d}.bin").read_bytes())
        t_end = time.perf_counter()
        ch1 = resource.getrusage(resource.RUSAGE_CHILDREN)

        px = proxy.snap() if engine == "postgresql" else {}
        cpu_d, _, peak_mb, threads = daemon_usage(home)
        cpu_calls = (ch1.ru_utime + ch1.ru_stime - ch0.ru_utime - ch0.ru_stime) * 1000.0

        obs = {}
        try:
            run_cmd(cli, env, "workspace", "commit", "host:w", "-m", "counts", "--detail")
            obs = parse_obs_counts(run_cmd(cli, env, "sandbox", "log", "host", "--store", "t"))
        except RuntimeError:
            obs = {}

        if mounted:
            run_cmd(cli, env, "workspace", "unmount", "host:w")
            mounted = False
        time.sleep(0.05)
        _, idle_mb, peak_mb2, _ = daemon_usage(home)
        disk1 = pg_db_size_kb(pg_host, pg_port, pg_user, db) if engine == "postgresql" else sqlite_size_kb(home)

        counts = {**px, **obs}
        return {
            "digest": digest.hexdigest(),
            "time_ms": round((t_end - t0) * 1000.0, 2),
            "mount_ms": round((t_mount - t0) * 1000.0, 2),
            "read_ms": round((t_end - t_mount) * 1000.0, 2),
            "cpu_ms": round(cpu_d + cpu_calls, 2),
            "peak_memory_mb": round(max(peak_mb, peak_mb2), 2),
            "idle_memory_mb": round(idle_mb, 2),
            "disk_kb": round(disk1 - disk0, 2),
            "threads": threads,
            "counts": counts,
        }
    finally:
        if engine == "postgresql":
            proxy.set_rtt(0.0)
        try:
            if mounted:
                with contextlib.suppress(RuntimeError):
                    run_cmd(cli, env, "workspace", "unmount", "host:w")
        finally:
            stop_daemons(home)
            shutil.rmtree(root, ignore_errors=True)


def start_temp_pg(base: Path) -> tuple[Path, int]:
    initdb = shutil.which("initdb") or "/usr/lib/postgresql/17/bin/initdb"
    pg_ctl = shutil.which("pg_ctl") or "/usr/lib/postgresql/17/bin/pg_ctl"
    sock = socket.socket()
    sock.bind(("127.0.0.1", 0))
    port = sock.getsockname()[1]
    sock.close()
    data = base / "pgdata"
    subprocess.run([initdb, "-D", str(data), "--auth=trust", "--encoding=UTF8", "--no-locale"], check=True, stdout=subprocess.DEVNULL)
    with open(data / "postgresql.conf", "a", encoding="utf-8") as fh:
        fh.write(f"\nlisten_addresses = '127.0.0.1'\nport = {port}\nunix_socket_directories = '{base}'\nmax_connections = 64\n")
    subprocess.run([pg_ctl, "-D", str(data), "-l", str(base / "pg.log"), "start"], check=True, stdout=subprocess.DEVNULL)
    return base, port


def stop_temp_pg(base: Path) -> None:
    pg_ctl = shutil.which("pg_ctl") or "/usr/lib/postgresql/17/bin/pg_ctl"
    with contextlib.suppress(Exception):
        subprocess.run([pg_ctl, "-D", str(base / "pgdata"), "stop", "-m", "immediate"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


def fmt_cell(a: float, b: float, show_pct: bool = True) -> str:
    if show_pct and a:
        return f"{a:.2f} → {b:.2f} ({(b - a) / a * 100:+.1f}%)"
    return f"{a:.2f} → {b:.2f}"


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("main_layerfs")
    ap.add_argument("change_layerfs")
    ap.add_argument("main_commit")
    ap.add_argument("change_commit")
    ap.add_argument("--pg-host", default="127.0.0.1")
    ap.add_argument("--pg-port", type=int, default=0)
    ap.add_argument("--pg-user", default="postgres")
    ap.add_argument("--db-prefix", default="bench2013")
    ap.add_argument("--out", default="")
    ap.add_argument("--seed", action="store_true")
    args = ap.parse_args()

    main_cli = Path(args.main_layerfs).resolve()
    chg_cli = Path(args.change_layerfs).resolve()
    noise_mode = main_cli == chg_cli

    pg_dir = None
    pg_port = args.pg_port
    if pg_port == 0:
        pg_dir = Path(tempfile.mkdtemp(prefix="lfs2013-pg-", dir=WORK_DIR)).resolve()
        _, pg_port = start_temp_pg(pg_dir)
        args.seed = True

    proxy = CountingProxy(args.pg_host, pg_port)
    axes = ("time_ms", "mount_ms", "read_ms", "cpu_ms", "peak_memory_mb", "idle_memory_mb", "disk_kb", "threads")
    started_all = time.perf_counter()
    try:
        dbs = {}
        for name, engine, count, _ in CASES:
            if engine == "postgresql":
                db = f"{args.db_prefix}_{name}"
                dbs[name] = db
                if args.seed:
                    seed_pg(main_cli, args.pg_host, pg_port, args.pg_user, db, count)

        result = {
            "main": args.main_commit,
            "change": args.change_commit,
            "cases": {"prefill_mount": {"fuse": {
                "goal": "time_ms",
                "env": {
                    "os": f"{platform.system().lower()} {platform.release()}",
                    "cpu": f"{platform.machine()}, {os.cpu_count()} cores",
                    "store": "postgresql+sqlite_control",
                    "warnings": [],
                },
            }}},
        }
        fuse_out = result["cases"]["prefill_mount"]["fuse"]
        rows = []
        count_rows = []
        for name, engine, count, rtt_ms in CASES:
            db = dbs.get(name, "")
            pairs = {k: [] for k in axes}
            first_counts = None
            for p in range(PAIRS):
                order = [("main", main_cli), ("chg", chg_cli)] if p % 2 == 0 else [("chg", chg_cli), ("main", main_cli)]
                res = {}
                for lbl, cli in order:
                    res[lbl] = run_once(cli, engine, count, rtt_ms, args.pg_host, pg_port, args.pg_user, db, proxy, f"{name}_p{p}_{lbl}")
                if res["main"]["digest"] != res["chg"]["digest"]:
                    sys.exit(f"MISMATCH in {name} pair {p}: {res['main']['digest']} != {res['chg']['digest']}")
                for k in axes:
                    pairs[k].append([res["main"][k], res["chg"][k]])
                if first_counts is None:
                    keys = sorted(set(res["main"]["counts"]) | set(res["chg"]["counts"]))
                    first_counts = {
                        k: [res["main"]["counts"].get(k, 0), res["chg"]["counts"].get(k, 0)]
                        for k in keys
                        if k != "kernel_requests_by_type"
                    }
                    mk = res["main"]["counts"].get("kernel_requests_by_type") or {}
                    ck = res["chg"]["counts"].get("kernel_requests_by_type") or {}
                    if mk or ck:
                        first_counts["kernel_requests_by_type"] = {
                            k: [mk.get(k, 0), ck.get(k, 0)]
                            for k in sorted(set(mk) | set(ck))
                        }
            entry = {
                "files": count,
                "engine": engine,
                "rtt_ms": rtt_ms,
                **{k: [round(median(x[0] for x in pairs[k]), 2), round(median(x[1] for x in pairs[k]), 2)] for k in axes},
                "pairs": pairs,
                "counts": first_counts,
            }
            fuse_out[name] = entry
            rows.append((name, entry))
            count_rows.append((name, first_counts))

        elapsed_s = round(time.perf_counter() - started_all, 1)
        label = "NOISE (main vs main)" if noise_mode else "RESULT (main vs change)"
        print(f"\n=== {label} ({elapsed_s} s, same results: yes) ===")
        print("| Case | Time, ms | Mount, ms | Read, ms | CPU, ms | Peak MB | Idle MB | Disk KB | Threads |")
        print("| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |")
        for name, e in rows:
            print(
                f"| {name} | {fmt_cell(*e['time_ms'])} | {fmt_cell(*e['mount_ms'])} | {fmt_cell(*e['read_ms'])} "
                f"| {fmt_cell(*e['cpu_ms'])} | {fmt_cell(*e['peak_memory_mb'])} | {fmt_cell(*e['idle_memory_mb'])} "
                f"| {fmt_cell(*e['disk_kb'], False)} | {int(e['threads'][0])} → {int(e['threads'][1])} |"
            )
        print("\n| Case | PG conns | PG RTs | PG s2c KB | Daemon PG RTs | Daemon PG stmts | Kernel reqs |")
        print("| --- | ---: | ---: | ---: | ---: | ---: | ---: |")
        for name, c in count_rows:
            g = lambda k: f"{c[k][0]} → {c[k][1]}" if k in c else "—"
            print(f"| {name} | {g('pg_connections')} | {g('pg_round_trips')} | {g('pg_s2c_kb')} | {g('daemon_pg_round_trips')} | {g('daemon_pg_statements')} | {g('kernel_requests')} |")

        if not noise_mode:
            out_path = Path(args.out) if args.out else HERE / "result.json"
            out_path.write_text(json.dumps(result, indent=2) + "\n", encoding="utf-8")
            print(f"\nwrote {out_path}")
    finally:
        proxy.close()
        if pg_dir is not None:
            stop_temp_pg(pg_dir)
            shutil.rmtree(pg_dir, ignore_errors=True)


if __name__ == "__main__":
    main()
