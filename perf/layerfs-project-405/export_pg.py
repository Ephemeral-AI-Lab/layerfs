#!/usr/bin/env python3
"""Mini benchmark for layerfs-project#405 (`project export`).

Usage:
  python3 perf/layerfs-project-405/export_pg.py <main_layerfs> <change_layerfs> <main_commit> <change_commit>
      [--pg-host 127.0.0.1 --pg-port 15480 --pg-user postgres --delay-ms 10]
      [--sqlite-only] [--out perf/layerfs-project-405/result.json]

Runs 3 alternating pairs per size (median reported) with byte, mode, mtime, and
symlink verification between `main` and `change`. Uses a throwaway LayerFS home
and leaves no server/daemon state behind.
"""
import argparse
import contextlib
import hashlib
import json
import os
import platform
import queue
import shutil
import socket
import stat
import statistics
import subprocess
import tempfile
import threading
import time
from pathlib import Path

CASE = "project_export_batch"
GOAL = "time_ms"
SIZES = {
    "opposite": (1, 1, 128, 0, 0, 0),
    "small": (10, 20, 2048, 20, 0, 0),
    "large": (50, 40, 4096, 50, 16, 2 * 1024 * 1024),
    "small_only_2k": (40, 50, 4096, 40, 0, 0),
}


def make_noise(n: int, seed: int) -> bytes:
    x = (0x9E3779B97F4A7C15 ^ ((seed + 1) * 0xBF58476D1CE4E5B9)) & ((1 << 64) - 1)
    out = bytearray()
    while len(out) < n:
        x ^= (x << 13) & ((1 << 64) - 1)
        x ^= (x >> 7)
        x ^= (x << 17) & ((1 << 64) - 1)
        out.extend(x.to_bytes(8, "little"))
    return bytes(out[:n])


def build_fixture(root: Path, spec: tuple[int, ...]) -> None:
    dirs, per_dir, fbytes, symlinks, large_n, large_bytes = spec
    root.mkdir(parents=True, exist_ok=True)
    base_mtime = 1700000000
    idx = 0
    for d in range(dirs):
        dp = root / f"d{d:03d}"
        dp.mkdir()
        for f in range(per_dir):
            fp = dp / f"f{f:03d}.dat"
            if idx % 3 == 0:
                data = (f"line-{idx}-" * ((fbytes // 10) + 1))[:fbytes].encode()
            else:
                data = make_noise(fbytes, idx)
            fp.write_bytes(data)
            os.chmod(fp, 0o755 if idx % 10 == 0 else 0o644)
            os.utime(fp, (base_mtime + idx, base_mtime + idx))
            idx += 1
        os.utime(dp, (base_mtime + d, base_mtime + d))
    if symlinks > 0:
        lp = root / "links"
        lp.mkdir()
        for s in range(symlinks):
            os.symlink(f"../d{s % dirs:03d}/f{s % per_dir:03d}.dat", lp / f"l{s:03d}")
    if large_n > 0:
        bp = root / "big"
        bp.mkdir()
        for i in range(large_n):
            fp = bp / f"b{i:03d}.bin"
            if i % 2 == 0:
                data = make_noise(65536, 10000 + i) * (large_bytes // 65536)
            else:
                data = make_noise(large_bytes, 20000 + i)
            fp.write_bytes(data)
            os.chmod(fp, 0o644)
            os.utime(fp, (base_mtime + 5000 + i, base_mtime + 5000 + i))


def snapshot_tree(root: Path) -> str:
    h = hashlib.sha256()
    entries = []
    for dirpath, dirnames, filenames in os.walk(root, followlinks=False):
        dirnames.sort()
        filenames.sort()
        for name in dirnames + filenames:
            p = Path(dirpath) / name
            rel = os.path.relpath(p, root)
            st = os.lstat(p)
            mode = stat.S_IMODE(st.st_mode)
            if stat.S_ISLNK(st.st_mode):
                entries.append((rel, "L", mode, 0, os.readlink(p)))
            elif stat.S_ISDIR(st.st_mode):
                entries.append((rel, "D", mode, st.st_mtime_ns, ""))
            elif stat.S_ISREG(st.st_mode):
                entries.append((rel, "F", mode, st.st_mtime_ns, hashlib.sha256(p.read_bytes()).hexdigest()))
    entries.sort()
    for e in entries:
        h.update(repr(e).encode() + b"\n")
    return h.hexdigest()


class CountingProxy:
    def __init__(self, host: str, port: int):
        self.server = (host, port)
        self.delay = 0.0
        self.lock = threading.Lock()
        self.trips = self.c2s = self.s2c = self.conns = 0
        self.listener = socket.create_server(("127.0.0.1", 0), backlog=64)
        self.port = self.listener.getsockname()[1]
        self.alive = True
        threading.Thread(target=self.accept, daemon=True).start()

    def reset(self, delay_ms: float):
        with self.lock:
            self.delay = delay_ms / 1000.0
            self.trips = self.c2s = self.s2c = self.conns = 0

    def snap(self) -> dict:
        with self.lock:
            return {"trips": self.trips, "c2s": self.c2s, "s2c": self.s2c, "conns": self.conns}

    def close(self):
        self.alive = False
        with contextlib.suppress(OSError):
            self.listener.close()

    def accept(self):
        while self.alive:
            try:
                client, _ = self.listener.accept()
            except OSError:
                break
            try:
                server = socket.create_connection(self.server)
            except OSError:
                client.close()
                continue
            for end in (client, server):
                end.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            with self.lock:
                self.conns += 1
            answered = [True]
            threading.Thread(target=self.pump, args=(client, server, True, answered), daemon=True).start()
            threading.Thread(target=self.pump, args=(server, client, False, answered), daemon=True).start()

    def pump(self, src, dst, asks, answered):
        wq = queue.Queue()
        threading.Thread(target=self.send, args=(dst, wq), daemon=True).start()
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
                    delay = 0.0 if asks else self.delay
                wq.put((time.monotonic() + delay, data))
            else:
                wq.put((time.monotonic(), b""))
                break

    @staticmethod
    def send(dst, wq):
        with contextlib.suppress(OSError):
            while True:
                at, data = wq.get()
                rem = at - time.monotonic()
                if rem > 0:
                    time.sleep(rem)
                if not data:
                    return dst.shutdown(socket.SHUT_WR)
                dst.sendall(data)


_LAUNCH = (
    "import json,os,subprocess,sys,time;"
    "cmd=json.loads(sys.argv[1]);inp=sys.argv[2] if len(sys.argv)>2 else None;"
    "t0=time.perf_counter();"
    "p=subprocess.Popen(cmd,stdin=subprocess.PIPE if inp is not None else subprocess.DEVNULL,"
    "stdout=subprocess.PIPE,stderr=subprocess.PIPE,text=True);"
    "(p.stdin.write(inp), p.stdin.close()) if inp is not None else None;"
    "_,st,ru=os.wait4(p.pid,0);w=(time.perf_counter()-t0)*1000.0;"
    "print(json.dumps({\"rc\":os.waitstatus_to_exitcode(st),\"time_ms\":w,"
    "\"cpu_ms\":(ru.ru_utime+ru.ru_stime)*1000.0,\"peak_memory_mb\":ru.ru_maxrss/1024.0,"
    "\"stdout\":p.stdout.read(),\"stderr\":p.stderr.read()}))"
)


def run_cli(cli: str, args: list[str], env: dict, stdin_data: str | None = None) -> dict:
    # Spawn via a clean minimal Python process (~10 MB RSS) so os.wait4 ru_maxrss
    # reflects the real layerfs child RSS rather than the fixture-building parent.
    cmd = ["python3", "-c", _LAUNCH, json.dumps([cli, *args])]
    if stdin_data is not None:
        cmd.append(stdin_data)
    res = json.loads(subprocess.check_output(cmd, env=env, text=True))
    if res["rc"] != 0:
        rc, err = res["rc"], res["stderr"][:400]
        raise RuntimeError(f"CLI {args} failed ({rc}): {err}")
    return {
        "time_ms": res["time_ms"],
        "cpu_ms": res["cpu_ms"],
        "peak_memory_mb": res["peak_memory_mb"],
        "stdout": res["stdout"],
    }


def psql(host: str, port: int, user: str, db: str, sql: str) -> str:
    return subprocess.check_output(
        ["psql", "-h", host, "-p", str(port), "-U", user, "-d", db, "-Atc", sql],
        text=True,
        stderr=subprocess.DEVNULL,
    ).strip()


def measure_pg(main_cli: str, chg_cli: str, args, workdir: Path) -> dict:
    proxy = CountingProxy(args.pg_host, args.pg_port)
    out = {}
    try:
        for name, spec in SIZES.items():
            src = workdir / f"src_{name}"
            if not src.exists():
                build_fixture(src, spec)
            db = f"bench405_mini_{name}"
            subprocess.run(["psql", "-h", args.pg_host, "-p", str(args.pg_port), "-U", args.pg_user, "-d", "postgres", "-c", f"DROP DATABASE IF EXISTS {db};"], check=True, stdout=subprocess.DEVNULL)
            subprocess.run(["psql", "-h", args.pg_host, "-p", str(args.pg_port), "-U", args.pg_user, "-d", "postgres", "-c", f"CREATE DATABASE {db};"], check=True, stdout=subprocess.DEVNULL)
            ihome = workdir / f"ihome_{name}"
            ihome.mkdir(exist_ok=True)
            ienv = os.environ.copy()
            ienv["HOME"] = str(ihome)
            ienv["LAYERFS_CALLER"] = "mini_bench_405"
            ienv["PATH"] = f"{Path(main_cli).resolve().parent}:/usr/bin:/bin:/usr/sbin:/sbin"
            run_cli(main_cli, ["home", "init", "--json"], ienv)
            run_cli(main_cli, ["store", "connect", "s", f"postgresql://{args.pg_host}:{args.pg_port}/{db}?sslmode=disable", "--user", args.pg_user, "--password-stdin", "--json"], ienv, "trust\n")
            run_cli(main_cli, ["project", "init", "s/p", str(src), "--json"], ienv)
            disk_kb = int(psql(args.pg_host, args.pg_port, args.pg_user, db, f"SELECT pg_database_size('{db}');")) / 1024.0
            shutil.rmtree(ihome, ignore_errors=True)

            purl = f"postgresql://127.0.0.1:{proxy.port}/{db}?sslmode=disable"
            pairs = {"time_ms": [], "cpu_ms": [], "peak_memory_mb": []}
            first_counts = {}
            for pair in range(3):
                order = [("main", main_cli), ("change", chg_cli)] if pair % 2 == 0 else [("change", chg_cli), ("main", main_cli)]
                res = {}
                hashes = {}
                for label, cli in order:
                    home = workdir / f"h_{name}_{pair}_{label}"
                    dest = workdir / f"o_{name}_{pair}_{label}"
                    home.mkdir()
                    env = os.environ.copy()
                    env["HOME"] = str(home)
                    env["LAYERFS_CALLER"] = "mini_bench_405"
                    env["PATH"] = f"{Path(cli).resolve().parent}:/usr/bin:/bin:/usr/sbin:/sbin"
                    run_cli(cli, ["home", "init", "--json"], env)
                    proxy.reset(0)
                    run_cli(cli, ["store", "connect", "s", purl, "--user", args.pg_user, "--password-stdin", "--json"], env, "trust\n")
                    proxy.reset(args.delay_ms)
                    r = run_cli(cli, ["project", "export", "s/p", str(dest), "--json"], env)
                    sn = proxy.snap()
                    hashes[label] = snapshot_tree(dest)
                    res[label] = {**r, **sn}
                    shutil.rmtree(dest, ignore_errors=True)
                    shutil.rmtree(home, ignore_errors=True)
                if hashes["main"] != hashes["change"]:
                    raise RuntimeError(f"Export mismatch on {name} pair {pair}!")
                for k in pairs:
                    pairs[k].append([round(res["main"][k], 2), round(res["change"][k], 2)])
                if pair == 0:
                    first_counts = {
                        "pg_round_trips": [res["main"]["trips"], res["change"]["trips"]],
                        "pg_connections": [res["main"]["conns"], res["change"]["conns"]],
                        "pg_c2s_kb": [round(res["main"]["c2s"] / 1024.0, 1), round(res["change"]["c2s"] / 1024.0, 1)],
                        "pg_s2c_kb": [round(res["main"]["s2c"] / 1024.0, 1), round(res["change"]["s2c"] / 1024.0, 1)],
                    }
            out[name] = {
                "files": spec[0] * spec[1] + spec[4],
                "time_ms": [round(statistics.median(p[0] for p in pairs["time_ms"]), 2), round(statistics.median(p[1] for p in pairs["time_ms"]), 2)],
                "cpu_ms": [round(statistics.median(p[0] for p in pairs["cpu_ms"]), 2), round(statistics.median(p[1] for p in pairs["cpu_ms"]), 2)],
                "peak_memory_mb": [round(statistics.median(p[0] for p in pairs["peak_memory_mb"]), 2), round(statistics.median(p[1] for p in pairs["peak_memory_mb"]), 2)],
                "idle_memory_mb": [0.0, 0.0],
                "disk_kb": [round(disk_kb, 1), round(disk_kb, 1)],
                "pairs": pairs,
                "counts": first_counts,
            }
            print(f"PG {args.delay_ms}ms {name:14s}: time_ms={out[name]['time_ms']} RT={first_counts['pg_round_trips']} conns={first_counts['pg_connections']}", flush=True)
            subprocess.run(["psql", "-h", args.pg_host, "-p", str(args.pg_port), "-U", args.pg_user, "-d", "postgres", "-c", f"DROP DATABASE IF EXISTS {db};"], check=True, stdout=subprocess.DEVNULL)
    finally:
        proxy.close()
    return out


def measure_sqlite(main_cli: str, chg_cli: str, workdir: Path) -> dict:
    out = {}
    for name, spec in SIZES.items():
        src = workdir / f"src_{name}"
        if not src.exists():
            build_fixture(src, spec)
        pairs = {"time_ms": [], "cpu_ms": [], "peak_memory_mb": []}
        disk_pair = [0.0, 0.0]
        for pair in range(3):
            order = [("main", main_cli), ("change", chg_cli)] if pair % 2 == 0 else [("change", chg_cli), ("main", main_cli)]
            res = {}
            hashes = {}
            for label, cli in order:
                home = workdir / f"sh_{name}_{pair}_{label}"
                dest = workdir / f"so_{name}_{pair}_{label}"
                home.mkdir()
                env = os.environ.copy()
                env["HOME"] = str(home)
                env["LAYERFS_CALLER"] = "mini_bench_405"
                env["PATH"] = f"{Path(cli).resolve().parent}:/usr/bin:/bin:/usr/sbin:/sbin"
                run_cli(cli, ["home", "init", "--json"], env)
                run_cli(cli, ["store", "create", "s", "--json"], env)
                run_cli(cli, ["project", "init", "s/p", str(src), "--json"], env)
                disk_kb = sum(f.stat().st_size for f in home.rglob("*.sqlite")) / 1024.0
                r = run_cli(cli, ["project", "export", "s/p", str(dest), "--json"], env)
                hashes[label] = snapshot_tree(dest)
                res[label] = {**r, "disk_kb": disk_kb}
                shutil.rmtree(dest, ignore_errors=True)
                shutil.rmtree(home, ignore_errors=True)
            if hashes["main"] != hashes["change"]:
                raise RuntimeError(f"SQLite export mismatch on {name} pair {pair}!")
            disk_pair = [round(res["main"]["disk_kb"], 1), round(res["change"]["disk_kb"], 1)]
            for k in pairs:
                pairs[k].append([round(res["main"][k], 2), round(res["change"][k], 2)])
        out[name] = {
            "files": spec[0] * spec[1] + spec[4],
            "time_ms": [round(statistics.median(p[0] for p in pairs["time_ms"]), 2), round(statistics.median(p[1] for p in pairs["time_ms"]), 2)],
            "cpu_ms": [round(statistics.median(p[0] for p in pairs["cpu_ms"]), 2), round(statistics.median(p[1] for p in pairs["cpu_ms"]), 2)],
            "peak_memory_mb": [round(statistics.median(p[0] for p in pairs["peak_memory_mb"]), 2), round(statistics.median(p[1] for p in pairs["peak_memory_mb"]), 2)],
            "idle_memory_mb": [0.0, 0.0],
            "disk_kb": disk_pair,
            "pairs": pairs,
            "counts": {},
        }
        print(f"SQLite {name:14s}: time_ms={out[name]['time_ms']} rss={out[name]['peak_memory_mb']}", flush=True)
    return out


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("main_cli")
    ap.add_argument("change_cli")
    ap.add_argument("main_commit")
    ap.add_argument("change_commit")
    ap.add_argument("--pg-host", default="127.0.0.1")
    ap.add_argument("--pg-port", type=int, default=15480)
    ap.add_argument("--pg-user", default="postgres")
    ap.add_argument("--delay-ms", type=int, default=10)
    ap.add_argument("--sqlite-only", action="store_true")
    ap.add_argument("--out", default="")
    args = ap.parse_args()
    wd = Path(tempfile.mkdtemp(prefix="minib405_", dir="/var/tmp"))
    try:
        env_meta = {"os": platform.system().lower(), "cpu": f"{platform.machine()}, {os.cpu_count()} cores", "warnings": []}
        result = {"main": args.main_commit, "change": args.change_commit, "cases": {CASE: {}}}
        result["cases"][CASE]["sqlite"] = {"goal": GOAL, "env": {**env_meta, "store": "sqlite"}, **measure_sqlite(args.main_cli, args.change_cli, wd)}
        if not args.sqlite_only:
            result["cases"][CASE]["postgresql"] = {"goal": GOAL, "env": {**env_meta, "store": f"postgresql (delay {args.delay_ms}ms)"}, **measure_pg(args.main_cli, args.change_cli, args, wd)}
        if args.out:
            Path(args.out).write_text(json.dumps(result, indent=2) + "\n")
    finally:
        shutil.rmtree(wd, ignore_errors=True)


if __name__ == "__main__":
    main()
