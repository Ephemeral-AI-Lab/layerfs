#!/usr/bin/env python3
"""Standalone 3-pair alternating 6-axis + RTT + read-ratio + proxy benchmark for layerfs-project#384.

Self-contained: embeds the incompressible `multilib_c` / `rr200` fixture generator,
TCP `CountingProxy`, and container runner with zero imports outside the stdlib.
Supports `--seed` to create and populate PostgreSQL databases on demand.
"""
import argparse
import contextlib
import hashlib
import json
import os
import platform
import queue
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path
from statistics import median


class CountingProxy:
    """TCP proxy to PostgreSQL: counts client->server round trips, connections, and wire bytes."""

    def __init__(self, host: str, port: int):
        self.server = (host, port)
        self.lock = threading.Lock()
        self.trips = 0
        self.c2s = 0
        self.s2c = 0
        self.conns = 0
        self.listener = socket.create_server(("127.0.0.1", 0), backlog=64)
        self.port = self.listener.getsockname()[1]
        self.alive = True
        threading.Thread(target=self.accept, daemon=True).start()

    def reset(self) -> None:
        with self.lock:
            self.trips = 0
            self.c2s = 0
            self.s2c = 0
            self.conns = 0

    def snap(self) -> dict:
        with self.lock:
            return {"trips": self.trips, "c2s": self.c2s, "s2c": self.s2c, "conns": self.conns}

    def close(self) -> None:
        self.alive = False
        with contextlib.suppress(OSError):
            self.listener.close()

    def accept(self) -> None:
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

    def pump(self, src, dst, asks: bool, answered: list) -> None:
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
                wq.put(data)
            else:
                wq.put(b"")
                break

    @staticmethod
    def send(dst, wq) -> None:
        with contextlib.suppress(OSError):
            while True:
                data = wq.get()
                if not data:
                    return dst.shutdown(socket.SHUT_WR)
                dst.sendall(data)


WORKER_SCRIPT = r'''
import argparse, hashlib, json, os, re, shutil, subprocess, tempfile, time
from pathlib import Path

def prng_hex_lines(seed: int, n_lines: int) -> str:
    x = (0x9E3779B97F4A7C15 ^ ((seed + 1) * 0xBF58476D1CE4E5B9)) & ((1 << 64) - 1)
    lines = []
    for _ in range(n_lines):
        words = []
        for _ in range(5):
            x ^= (x << 13) & ((1 << 64) - 1)
            x ^= (x >> 7)
            x ^= (x << 17) & ((1 << 64) - 1)
            words.append(f"{x:016x}")
        lines.append("/* " + " ".join(words) + " */\n")
    return "".join(lines)

def build_multilib_c(root: Path) -> None:
    root.mkdir(parents=True, exist_ok=True)
    makefile = ["all: app_bin", ""]
    objs = []
    for lib in range(4):
        ld = root / f"lib{lib}"
        ld.mkdir()
        hdrs = []
        for f in range(12):
            hp = ld / f"h{f:02d}.h"
            pad = prng_hex_lines(1000 + lib * 100 + f, 155)
            hp.write_text(f"#ifndef L{lib}_H{f}\n#define L{lib}_H{f}\nint fn_{lib}_{f}(int x);\n{pad}#endif\n")
            hdrs.append(f"lib{lib}/h{f:02d}.h")
            cp = ld / f"c{f:02d}.c"
            cpad = prng_hex_lines(5000 + lib * 100 + f, 110)
            cp.write_text(f'#include "h{f:02d}.h"\nint fn_{lib}_{f}(int x) {{ return x + {lib * 100 + f}; }}\n{cpad}')
            obj = f"lib{lib}/c{f:02d}.o"
            objs.append(obj)
            makefile.append(f"{obj}: lib{lib}/c{f:02d}.c {' '.join(hdrs)}")
            makefile.append("\tgcc -O0 -c $< -o $@")
    inc = " ".join(f'#include "lib{l}/h00.h"' for l in range(4))
    calls = " + ".join(f"fn_{l}_{f}(1)" for l in range(4) for f in range(12))
    (root / "main.c").write_text(
        f"#include <stdio.h>\n{inc}\n"
        + "".join(f"extern int fn_{l}_{f}(int);\n" for l in range(4) for f in range(12))
        + f'int main(void){{printf("%d\\n",{calls});return 0;}}\n'
    )
    makefile.append(f"app_bin: main.c {' '.join(objs)}")
    makefile.append(f"\tgcc -O0 main.c {' '.join(objs)} -o app_bin")
    (root / "Makefile").write_text("\n".join(makefile) + "\n")

def build_rr200(root: Path, n_blobs: int = 20) -> None:
    root.mkdir(parents=True, exist_ok=True)
    bd = root / "deps_blobs"
    bd.mkdir()
    for i in range(n_blobs):
        x = (0x9E3779B97F4A7C15 ^ ((i + 1) * 0xBF58476D1CE4E5B9)) & ((1 << 64) - 1)
        buf = bytearray()
        while len(buf) < 1024 * 1024:
            x ^= (x << 13) & ((1 << 64) - 1)
            x ^= (x >> 7)
            x ^= (x << 17) & ((1 << 64) - 1)
            buf.extend(x.to_bytes(8, "little"))
        (bd / f"blob_{i:02d}.rlib").write_bytes(bytes(buf[:1024 * 1024]))
    build_multilib_c(root)

def daemon_usage(home: Path):
    cpu = now = peak = 0.0
    threads = 0
    for rf in home.rglob("record.json"):
        try:
            pid = int(json.loads(rf.read_text()).get("pid", 0))
            if pid > 0 and Path(f"/proc/{pid}/status").exists():
                fields = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
                cpu += (int(fields[11]) + int(fields[12])) * 1000.0 / os.sysconf("SC_CLK_TCK")
                st = Path(f"/proc/{pid}/status").read_text()
                now += int(re.search(r"VmRSS:\s+(\d+)", st)[1]) / 1e3
                peak += int(re.search(r"VmHWM:\s+(\d+)", st)[1]) / 1e3
                threads += int(re.search(r"Threads:\s+(\d+)", st)[1])
        except Exception:
            pass
    return cpu, now, peak, threads

def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("cli")
    ap.add_argument("--pg-host", default="127.0.0.1")
    ap.add_argument("--pg-port", type=int, default=15480)
    ap.add_argument("--pg-user", default="postgres")
    ap.add_argument("--db", required=True)
    ap.add_argument("--engine", choices=["postgresql", "sqlite"], default="postgresql")
    ap.add_argument("--workload", choices=["multilib_c", "rr200"], required=True)
    ap.add_argument("--read-pct", type=int, default=0)
    ap.add_argument("--init", action="store_true")
    args = ap.parse_args()
    tmp = Path(tempfile.mkdtemp(prefix=f"b384r_{args.workload}_"))
    mounted = False
    home = tmp / "h"
    mnt = tmp / "m"
    env = {**os.environ, "LAYERFS_ROOT": str(home), "LAYERFS_CALLER": "bench_384"}
    env["PATH"] = f"{Path(args.cli).resolve().parent}:/usr/bin:/bin:/usr/sbin:/sbin"
    def lfs(a, inp=None):
        p = subprocess.run([args.cli, *a], env=env, input=inp, text=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        if p.returncode != 0:
            raise RuntimeError(f"{a}: {p.stderr[:400]}")
        return p.stdout
    try:
        home.mkdir()
        mnt.mkdir()
        lfs(["home", "init"])
        if args.engine == "postgresql":
            lfs(["store", "connect", "s", f"postgresql://{args.pg_host}:{args.pg_port}/{args.db}?sslmode=disable", "--user", args.pg_user, "--password-stdin"], "trust\n")
            lfs(["store", "attach", "s", "--machine", "linux-host"])
        else:
            lfs(["store", "create", "s"])
        if args.init or args.engine == "sqlite":
            src = tmp / "src"
            (build_multilib_c if args.workload == "multilib_c" else build_rr200)(src)
            lfs(["project", "init", "s/p", str(src)])
        branch = f"w_{args.workload}_{int(time.time() * 1000)}"
        lfs(["branch", "fork", "s/p", branch, "main"])
        print("MARK:PRE_MOUNT", flush=True)
        t_m0 = time.perf_counter()
        lfs(["workspace", "mount", "s/p", branch, "--host", "--path", str(mnt), "--name", "w"])
        mounted = True
        mount_ms = (time.perf_counter() - t_m0) * 1000.0
        time.sleep(0.05)
        print("MARK:POST_MOUNT", flush=True)
        cpu0, _, _, _ = daemon_usage(home)
        blob_ms = 0.0
        blob_hash = ""
        if args.workload == "rr200" and args.read_pct > 0:
            t0 = time.perf_counter()
            h = hashlib.sha256()
            n_blobs = max(1, (20 * args.read_pct + 99) // 100) if args.read_pct < 5 else max(1, (20 * args.read_pct) // 100)
            for k in range(n_blobs):
                h.update((mnt / "deps_blobs" / f"blob_{k:02d}.rlib").read_bytes())
            blob_ms = (time.perf_counter() - t0) * 1000.0
            blob_hash = h.hexdigest()[:16]
        print("MARK:POST_BLOB", flush=True)
        t0 = time.perf_counter()
        subprocess.run(["make", "-j4" if args.workload == "rr200" else "-j1"], cwd=mnt, check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        out = subprocess.check_output(["./app_bin"], cwd=mnt, text=True).strip()
        make_ms = (time.perf_counter() - t0) * 1000.0
        print("MARK:POST_MAKE", flush=True)
        cpu1, _, peak, threads = daemon_usage(home)
        lfs(["workspace", "unmount", "host:w"])
        mounted = False
        time.sleep(0.05)
        _, idle, peak2, _ = daemon_usage(home)
        print(json.dumps({
            "engine": args.engine, "workload": args.workload, "read_pct": args.read_pct,
            "mount_ms": round(mount_ms, 2), "blob_ms": round(blob_ms, 2), "make_ms": round(make_ms, 2),
            "total_ms": round(mount_ms + blob_ms + make_ms, 2), "cpu_ms": round(cpu1 - cpu0, 2),
            "peak_mb": round(max(peak, peak2), 2), "idle_mb": round(idle, 2),
            "threads": threads, "out": out, "blob_hash": blob_hash,
        }), flush=True)
    finally:
        if mounted:
            subprocess.run([args.cli, "workspace", "unmount", "host:w"], env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        for rf in home.rglob("record.json"):
            try:
                os.kill(int(json.loads(rf.read_text())["pid"]), 15)
            except Exception:
                pass
        shutil.rmtree(tmp, ignore_errors=True)

if __name__ == "__main__":
    main()
'''


def set_netem(delay_ms: int, pg_port: int) -> None:
    subprocess.run(["tc", "qdisc", "del", "dev", "lo", "root"], stderr=subprocess.DEVNULL)
    if delay_ms > 0:
        subprocess.run(["tc", "qdisc", "add", "dev", "lo", "root", "handle", "1:", "prio", "bands", "3",
                        "priomap", "0", "0", "0", "0", "0", "0", "0", "0", "0", "0", "0", "0", "0", "0", "0", "0"], check=True)
        subprocess.run(["tc", "qdisc", "add", "dev", "lo", "parent", "1:3", "handle", "30:", "netem", "delay", f"{delay_ms}ms"], check=True)
        subprocess.run(["tc", "filter", "add", "dev", "lo", "protocol", "ip", "parent", "1:0", "prio", "1",
                        "u32", "match", "ip", "dport", str(pg_port), "0xffff", "flowid", "1:3"], check=True)


def run_in_container(bundle_dir: Path, args, workload: str, read_pct: int, engine: str, port: int,
                     init_db: bool = False, proxy: CountingProxy = None) -> tuple[dict, dict]:
    db = args.multilib_db if workload == "multilib_c" else args.rr200_db
    cmd = [
        "docker", "run", "--rm", "--network", "host", "--device", "/dev/fuse",
        "--cap-add", "SYS_ADMIN", "--security-opt", "apparmor=unconfined",
        "-v", "/sys/fs/fuse/connections:/sys/fs/fuse/connections",
        "-u", f"{args.uid}:{args.gid}", "-e", "TMPDIR=/ext4tmp",
        "-v", f"{args.tmp_dir}:/ext4tmp",
        "-v", f"{bundle_dir}:/cli:ro",
        args.image,
        "python3", "-c", WORKER_SCRIPT, "/cli/bin/layerfs",
        "--pg-host", args.pg_host, "--pg-port", str(port), "--pg-user", args.pg_user,
        "--db", db, "--engine", engine, "--workload", workload, "--read-pct", str(read_pct),
    ]
    if init_db:
        cmd.append("--init")
    if proxy is not None:
        proxy.reset()
    p = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    snaps = {}
    row = None
    for line in p.stdout:
        line = line.strip()
        if line.startswith("MARK:") and proxy is not None:
            snaps[line[5:]] = proxy.snap()
        elif line.startswith("{"):
            row = json.loads(line)
    rc = p.wait()
    if rc != 0 or row is None:
        raise RuntimeError(f"container failed rc={rc} {bundle_dir.name} {engine} {workload} {read_pct}: {p.stderr.read()[:400]}")
    proxy_counts = {}
    if proxy is not None:
        for key in ("PRE_MOUNT", "POST_MOUNT", "POST_BLOB", "POST_MAKE"):
            if key not in snaps:
                raise RuntimeError(f"missing proxy marker {key} for {engine} {workload} {read_pct}")
        def delta(a: str, b: str) -> dict:
            return {
                "rt": snaps[b]["trips"] - snaps[a]["trips"],
                "conns": snaps[b]["conns"] - snaps[a]["conns"],
                "s2c_kb": round((snaps[b]["s2c"] - snaps[a]["s2c"]) / 1024, 1),
            }
        proxy_counts = {
            "mount": delta("PRE_MOUNT", "POST_MOUNT"),
            "blob": delta("POST_MOUNT", "POST_BLOB"),
            "make": delta("POST_BLOB", "POST_MAKE"),
        }
    return row, proxy_counts


def ensure_db(args, main_b: Path, db: str, workload: str) -> None:
    subprocess.run(["psql", "-h", args.pg_host, "-p", str(args.pg_port), "-U", args.pg_user,
                    "-d", "postgres", "-c", f"DROP DATABASE IF EXISTS {db};"], check=True, stdout=subprocess.DEVNULL)
    subprocess.run(["psql", "-h", args.pg_host, "-p", str(args.pg_port), "-U", args.pg_user,
                    "-d", "postgres", "-c", f"CREATE DATABASE {db};"], check=True, stdout=subprocess.DEVNULL)
    run_in_container(main_b, args, workload, 0, "postgresql", args.pg_port, init_db=True)


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("main_bundle")
    ap.add_argument("chg_bundle")
    ap.add_argument("main_commit")
    ap.add_argument("chg_commit")
    ap.add_argument("--out", required=True)
    ap.add_argument("--image", default="layerfs-rust-1.85:local")
    ap.add_argument("--tmp-dir", default="/var/tmp/lfs-ext4-480")
    ap.add_argument("--pg-host", default="127.0.0.1")
    ap.add_argument("--pg-port", type=int, default=15480)
    ap.add_argument("--pg-user", default="postgres")
    ap.add_argument("--multilib-db", default="bench384r_multilib_c")
    ap.add_argument("--rr200-db", default="bench384r_rr200")
    ap.add_argument("--uid", type=int, default=1000)
    ap.add_argument("--gid", type=int, default=1000)
    ap.add_argument("--pairs", type=int, default=3)
    ap.add_argument("--seed", action="store_true", help="Drop, create, and populate both PG databases first.")
    args = ap.parse_args()
    main_b, chg_b = Path(args.main_bundle), Path(args.chg_bundle)
    if args.seed:
        ensure_db(args, main_b, args.multilib_db, "multilib_c")
        ensure_db(args, main_b, args.rr200_db, "rr200")
    axes = ("mount_ms", "blob_ms", "make_ms", "total_ms", "cpu_ms", "peak_mb", "idle_mb", "threads")
    cases = [
        ("pg_0ms_multilib_c", "postgresql", 0, "multilib_c", 0),
        ("pg_15ms_multilib_c", "postgresql", 15, "multilib_c", 0),
        ("pg_30ms_multilib_c", "postgresql", 30, "multilib_c", 0),
        ("pg_30ms_rr200_2", "postgresql", 30, "rr200", 2),
        ("pg_30ms_rr200_10", "postgresql", 30, "rr200", 10),
        ("pg_30ms_rr200_30", "postgresql", 30, "rr200", 30),
        ("pg_30ms_rr200_70", "postgresql", 30, "rr200", 70),
        ("pg_30ms_rr200_100", "postgresql", 30, "rr200", 100),
        ("sqlite_rr200_100", "sqlite", 0, "rr200", 100),
    ]
    out = {
        "main": args.main_commit,
        "change": args.chg_commit,
        "env": {"os": platform.system().lower(), "cpu": f"{platform.machine()}, {os.cpu_count()} cores"},
        "cases": {},
    }
    proxy = CountingProxy(args.pg_host, args.pg_port)
    try:
        for name, engine, delay, workload, pct in cases:
            set_netem(delay if engine == "postgresql" else 0, args.pg_port)
            pairs = {k: [] for k in axes}
            for p in range(args.pairs):
                order = [("main", main_b), ("chg", chg_b)] if p % 2 == 0 else [("chg", chg_b), ("main", main_b)]
                r = {}
                for lbl, bd in order:
                    r[lbl], _ = run_in_container(bd, args, workload, pct, engine, args.pg_port)
                assert r["main"]["out"] == r["chg"]["out"] and r["main"]["blob_hash"] == r["chg"]["blob_hash"], f"mismatch at {name} pair {p}"
                for k in axes:
                    pairs[k].append([r["main"][k], r["chg"][k]])
            entry = {k: [round(median(x[0] for x in pairs[k]), 2), round(median(x[1] for x in pairs[k]), 2)] for k in axes}
            entry["pairs"] = pairs
            if engine == "postgresql":
                set_netem(0, args.pg_port)
                _, main_px = run_in_container(main_b, args, workload, pct, "postgresql", proxy.port, proxy=proxy)
                _, chg_px = run_in_container(chg_b, args, workload, pct, "postgresql", proxy.port, proxy=proxy)
                entry["proxy_counts"] = {"main": main_px, "change": chg_px}
            out["cases"][name] = entry
            print(name, "total=", entry["total_ms"], "mount=", entry["mount_ms"], "blob=", entry["blob_ms"], "make=", entry["make_ms"], "cpu=", entry["cpu_ms"], "peak=", entry["peak_mb"], "thr=", entry["threads"], flush=True)
    finally:
        set_netem(0, args.pg_port)
        proxy.close()
    Path(args.out).write_text(json.dumps(out, indent=2) + "\n")
    print(f"wrote {args.out}")


if __name__ == "__main__":
    main()
