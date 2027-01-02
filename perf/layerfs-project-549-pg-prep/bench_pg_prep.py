#!/usr/bin/env python3
"""Controlled PostgreSQL reader pre-prepare benchmark (#549 PR 1).

Uses an in-process Python TCP CountingProxy adding configurable RTT (default 10 ms)
per turn without mutating host tc/netem state.
Fixtures include both small whole-pack files and chunked >=128 KiB files so
`project.export`, `file.read`, `file.blame`, and `file.grep` exercise
`open_reader` on control reader 0 (`mount::reader_texts`) and verify that
one-shot `FirstRead::Context` reads (`mount::call_texts`) pay zero extra prepares.

Each sample runs two consecutive fresh CLI processes against the same Store:
`cold_ms` is the first invocation and `warm_ms` is the immediate repeat
(PostgreSQL/OS caches warm; in-process LayerFS caches start fresh per CLI call).
"""
import argparse
import hashlib
import json
import os
import resource
import shutil
import socket
import statistics
import subprocess
import tempfile
import threading
import time
from pathlib import Path


def parse_args():
    p = argparse.ArgumentParser()
    p.add_argument("main_bin", help="Dir with main layerfs & layerfs-daemon")
    p.add_argument("change_bin", help="Dir with change layerfs & layerfs-daemon")
    p.add_argument("--pg-url", required=True)
    p.add_argument("--out", required=True)
    p.add_argument("--pairs", type=int, default=3)
    p.add_argument("--rtt-ms", type=float, default=10.0)
    p.add_argument("--small-files", type=int, default=100)
    p.add_argument("--large-files", type=int, default=1000)
    return p.parse_args()


def dir_kb(path: Path) -> float:
    total = 0
    for root, _, files in os.walk(path):
        for f in files:
            try:
                total += os.path.getsize(os.path.join(root, f))
            except OSError:
                pass
    return round(total / 1024.0, 1)


def build_tree(root: Path, count: int) -> str:
    """Writes deterministic tree containing small files and >=128 KiB chunked files."""
    root.mkdir(parents=True, exist_ok=True)
    chunk_path = "/chunk_000.rs"
    for i in range(count):
        if i % 16 == 0:
            # ~136 KiB file -> stored as chunked mapping (>= 128 KiB threshold)
            fname = root / f"chunk_{i:03d}.rs"
            line = f"// chunk file {i} NEEDLE_PG_549 payload line 0123456789abcdef0123456789abcdef\n"
            fname.write_text(line * 1800)
        else:
            sub = root / f"d{i // 32:03d}"
            sub.mkdir(exist_ok=True)
            tag = "NEEDLE_PG_549" if i % 17 == 0 else "filler_text"
            body = (
                f"// file {i}\n"
                f"pub fn item_{i}() -> &'static str {{ \"{tag}_{i}\" }}\n"
                + ("let padding = 0123456789abcdef;\n" * 60)
            )
            (sub / f"f{i:05d}.rs").write_text(body)
    return chunk_path


class CountingProxy:
    """TCP proxy forwarding to PostgreSQL, counting turns and injecting RTT."""

    def __init__(self, target_host: str, target_port: int, rtt_ms: float):
        self.target = (target_host, target_port)
        self.rtt_s = rtt_ms / 1000.0
        self.lock = threading.Lock()
        self.stop_ev = threading.Event()
        self.sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self.sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self.sock.bind(("127.0.0.1", 0))
        self.port = self.sock.getsockname()[1]
        self.sock.listen(64)
        self.sock.settimeout(0.2)
        self.round_trips = 0
        self.c2s_bytes = 0
        self.s2c_bytes = 0
        self.conns = 0
        self.thread = threading.Thread(target=self._accept_loop, daemon=True)
        self.thread.start()

    def reset(self):
        with self.lock:
            self.round_trips = 0
            self.c2s_bytes = 0
            self.s2c_bytes = 0
            self.conns = 0

    def snapshot(self):
        with self.lock:
            return {
                "round_trips": self.round_trips,
                "c2s_bytes": self.c2s_bytes,
                "s2c_bytes": self.s2c_bytes,
                "conns": self.conns,
            }

    def close(self):
        self.stop_ev.set()
        try:
            self.sock.close()
        except OSError:
            pass
        self.thread.join(timeout=2.0)

    def _accept_loop(self):
        while not self.stop_ev.is_set():
            try:
                cli, _ = self.sock.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            try:
                srv = socket.create_connection(self.target, timeout=10.0)
            except OSError:
                cli.close()
                continue
            cli.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            srv.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            with self.lock:
                self.conns += 1
            turn_state = {"awaiting_reply": False}
            t_lock = threading.Lock()
            threading.Thread(target=self._pump_c2s, args=(cli, srv, turn_state, t_lock), daemon=True).start()
            threading.Thread(target=self._pump_s2c, args=(srv, cli, turn_state, t_lock), daemon=True).start()

    def _pump_c2s(self, src, dst, state, t_lock):
        try:
            while not self.stop_ev.is_set():
                data = src.recv(65536)
                if not data:
                    break
                with self.lock:
                    self.c2s_bytes += len(data)
                delay = False
                with t_lock:
                    if not state["awaiting_reply"]:
                        state["awaiting_reply"] = True
                        delay = True
                        with self.lock:
                            self.round_trips += 1
                if delay and self.rtt_s > 0:
                    time.sleep(self.rtt_s / 2.0)
                dst.sendall(data)
        except OSError:
            pass
        finally:
            for s in (src, dst):
                try:
                    s.shutdown(socket.SHUT_RDWR)
                except OSError:
                    pass
                try:
                    s.close()
                except OSError:
                    pass

    def _pump_s2c(self, src, dst, state, t_lock):
        try:
            while not self.stop_ev.is_set():
                data = src.recv(65536)
                if not data:
                    break
                with self.lock:
                    self.s2c_bytes += len(data)
                delay = False
                with t_lock:
                    if state["awaiting_reply"]:
                        state["awaiting_reply"] = False
                        delay = True
                if delay and self.rtt_s > 0:
                    time.sleep(self.rtt_s / 2.0)
                dst.sendall(data)
        except OSError:
            pass
        finally:
            for s in (src, dst):
                try:
                    s.shutdown(socket.SHUT_RDWR)
                except OSError:
                    pass
                try:
                    s.close()
                except OSError:
                    pass


def parse_pg_url(url: str):
    assert url.startswith("postgresql://")
    rest = url[len("postgresql://"):]
    creds, hostdb = rest.split("@", 1)
    user, password = creds.split(":", 1)
    hostport, db = hostdb.split("/", 1)
    db = db.split("?", 1)[0]
    host, port = hostport.rsplit(":", 1)
    return user, password, host, int(port), db


def run_cli(bin_dir: Path, home: Path, args, password: str, json_out=True):
    env = os.environ.copy()
    env["LAYERFS_ROOT"] = str(home)
    env["LAYERFS_CALLER"] = "bench_pg_549"
    env["LAYERFS_LOGS"] = "0"
    env["PATH"] = f"{bin_dir}:{env.get('PATH', '')}"
    cmd = [str(bin_dir / "layerfs"), *args]
    if json_out and "--json" not in args:
        cmd.append("--json")
    r0 = resource.getrusage(resource.RUSAGE_CHILDREN)
    t0 = time.perf_counter()
    p = subprocess.run(
        cmd,
        env=env,
        input=password + "\n" if "--password-stdin" in args else None,
        capture_output=True,
        text=True,
        timeout=120,
    )
    ms = (time.perf_counter() - t0) * 1000.0
    r1 = resource.getrusage(resource.RUSAGE_CHILDREN)
    cpu_ms = ((r1.ru_utime - r0.ru_utime) + (r1.ru_stime - r0.ru_stime)) * 1000.0
    rss_mb = r1.ru_maxrss / 1024.0
    if p.returncode != 0:
        raise RuntimeError(f"cmd failed ({p.returncode}): {cmd}\nstderr: {p.stderr}\nstdout: {p.stdout}")
    return p.stdout, ms, round(cpu_ms, 2), round(rss_mb, 2)


def setup_store_and_projects(main_bin: Path, pg_url: str, user: str, password: str, sizes_trees, store_name: str, home: Path, suffix: str):
    home.mkdir(parents=True, exist_ok=True)
    clean_url = f"postgresql://{pg_url.split('@', 1)[1]}"
    run_cli(main_bin, home, ["store", "connect", store_name, clean_url, "--user", user, "--password-stdin"], password)
    for sname, tdir in sizes_trees:
        run_cli(main_bin, home, ["project", "init", f"{store_name}/repo_{sname}_{suffix}", str(tdir)], password)


def sha_json(text: str) -> str:
    obj = json.loads(text)
    if isinstance(obj, dict):
        for k in ("duration_ms", "elapsed_ms", "timing", "next_offset_proof", "next_cursor"):
            obj.pop(k, None)
    return hashlib.sha256(json.dumps(obj, sort_keys=True).encode()).hexdigest()


def sha_tree(path: Path) -> str:
    files = sorted(
        (str(p.relative_to(path)), hashlib.sha256(p.read_bytes()).hexdigest())
        for p in path.rglob("*")
        if p.is_file()
    )
    return hashlib.sha256(json.dumps(files).encode()).hexdigest()


def measure_case(bin_dir: Path, proxy_url: str, user: str, password: str, store_name: str, proxy: CountingProxy,
                 cmd_args, export_tmp: Path = None):
    home = Path(tempfile.mkdtemp(prefix="lfs-pg549-"))
    try:
        run_cli(bin_dir, home, ["store", "connect", store_name, proxy_url, "--user", user, "--password-stdin"], password)
        proxy.reset()
        out1, cold_ms, cold_cpu, cold_rss = run_cli(bin_dir, home, cmd_args, password, json_out=(export_tmp is None))
        cold_wire = proxy.snapshot()
        if export_tmp is not None:
            h1 = sha_tree(export_tmp)
            shutil.rmtree(export_tmp, ignore_errors=True)
        else:
            h1 = sha_json(out1)
        proxy.reset()
        out2, warm_ms, warm_cpu, warm_rss = run_cli(bin_dir, home, cmd_args, password, json_out=(export_tmp is None))
        warm_wire = proxy.snapshot()
        if export_tmp is not None:
            h2 = sha_tree(export_tmp)
            shutil.rmtree(export_tmp, ignore_errors=True)
        else:
            h2 = sha_json(out2)
        assert h1 == h2, "first vs repeat parity mismatch"
        return {
            "cold_ms": round(cold_ms, 2),
            "warm_ms": round(warm_ms, 2),
            "cold_cpu_ms": cold_cpu,
            "warm_cpu_ms": warm_cpu,
            "peak_rss_mb": max(cold_rss, warm_rss),
            "home_kb": dir_kb(home),
            "cold_wire": cold_wire,
            "warm_wire": warm_wire,
            "sha256": h1,
        }
    finally:
        shutil.rmtree(home, ignore_errors=True)


def med(vals):
    return round(statistics.median(vals), 2)


def main():
    args = parse_args()
    main_bin = Path(args.main_bin).resolve()
    chg_bin = Path(args.change_bin).resolve()
    user, password, host, port, db = parse_pg_url(args.pg_url)

    work = Path(tempfile.mkdtemp(prefix="lfs-pg549-work-"))
    results = {
        "rtt_ms": args.rtt_ms,
        "pairs": args.pairs,
        "small_files": args.small_files,
        "large_files": args.large_files,
        "main_bin": str(main_bin),
        "change_bin": str(chg_bin),
        "workloads": {},
        "noise_main_vs_main": {},
    }
    try:
        sizes = [("small", args.small_files), ("large", args.large_files)]
        setup_home = work / "setup_home"
        suffix = str(int(time.time()) % 100000)
        st = f"pg549p{suffix}"
        sizes_trees = []
        chunk_paths = {}
        for sname, count in sizes:
            tdir = work / f"tree_{sname}"
            chunk_paths[sname] = build_tree(tdir, count)
            sizes_trees.append((sname, tdir))
        setup_store_and_projects(main_bin, args.pg_url, user, password, sizes_trees, st, setup_home, suffix)

        proxy_10 = CountingProxy(host, port, args.rtt_ms)
        proxy_0 = CountingProxy(host, port, 0.0)
        url_10 = f"postgresql://127.0.0.1:{proxy_10.port}/{db}"
        url_0 = f"postgresql://127.0.0.1:{proxy_0.port}/{db}"

        try:
            cases = []
            for sname, _ in sizes:
                proj = f"{st}/repo_{sname}_{suffix}"
                exp_dir = work / f"exp_{sname}"
                cases.append((f"{sname}_10ms_export", url_10, proxy_10, st, ["project", "export", proj, str(exp_dir)], exp_dir))
                cases.append((f"{sname}_10ms_read_chunk", url_10, proxy_10, st, ["file", "read", proj, "main", chunk_paths[sname]], None))
                cases.append((f"{sname}_10ms_blame_chunk", url_10, proxy_10, st, ["file", "blame", proj, "main", chunk_paths[sname]], None))
                cases.append((f"{sname}_10ms_grep", url_10, proxy_10, st, ["file", "grep", proj, "main", "NEEDLE_PG_549", "--fixed"], None))
            exp_0 = work / "exp_0ms"
            cases.append(("small_0ms_export_opposite", url_0, proxy_0, st, ["project", "export", f"{st}/repo_small_{suffix}", str(exp_0)], exp_0))
            cases.append(("small_0ms_grep_opposite", url_0, proxy_0, st, ["file", "grep", f"{st}/repo_small_{suffix}", "main", "NEEDLE_PG_549", "--fixed"], None))

            for cname, purl, prx, stn, cargs, exp_dir in cases:
                raw = {"main": [], "change": []}
                hashes = set()
                for p_idx in range(args.pairs):
                    order = [("main", main_bin), ("change", chg_bin)] if p_idx % 2 == 0 else [("change", chg_bin), ("main", main_bin)]
                    for arm, bdir in order:
                        row = measure_case(bdir, purl, user, password, stn, prx, cargs, exp_dir)
                        hashes.add(row["sha256"])
                        raw[arm].append(row)
                assert len(hashes) == 1, f"SHA-256 parity mismatch on {cname}: {hashes}"
                results["workloads"][cname] = {
                    "parity_ok": True,
                    "main_cold_ms": med([r["cold_ms"] for r in raw["main"]]),
                    "change_cold_ms": med([r["cold_ms"] for r in raw["change"]]),
                    "main_cold_rt": med([r["cold_wire"]["round_trips"] for r in raw["main"]]),
                    "change_cold_rt": med([r["cold_wire"]["round_trips"] for r in raw["change"]]),
                    "main_warm_ms": med([r["warm_ms"] for r in raw["main"]]),
                    "change_warm_ms": med([r["warm_ms"] for r in raw["change"]]),
                    "main_warm_rt": med([r["warm_wire"]["round_trips"] for r in raw["main"]]),
                    "change_warm_rt": med([r["warm_wire"]["round_trips"] for r in raw["change"]]),
                    "main_cold_cpu_ms": med([r["cold_cpu_ms"] for r in raw["main"]]),
                    "change_cold_cpu_ms": med([r["cold_cpu_ms"] for r in raw["change"]]),
                    "main_peak_rss_mb": med([r["peak_rss_mb"] for r in raw["main"]]),
                    "change_peak_rss_mb": med([r["peak_rss_mb"] for r in raw["change"]]),
                    "main_home_kb": med([r["home_kb"] for r in raw["main"]]),
                    "change_home_kb": med([r["home_kb"] for r in raw["change"]]),
                    "main_c2s_bytes": med([r["cold_wire"]["c2s_bytes"] for r in raw["main"]]),
                    "change_c2s_bytes": med([r["cold_wire"]["c2s_bytes"] for r in raw["change"]]),
                    "main_s2c_bytes": med([r["cold_wire"]["s2c_bytes"] for r in raw["main"]]),
                    "change_s2c_bytes": med([r["cold_wire"]["s2c_bytes"] for r in raw["change"]]),
                    "raw": raw,
                }
                w = results["workloads"][cname]
                print(f"{cname:26s} cold {w['main_cold_ms']:8.1f}({w['main_cold_rt']:.0f}rt) -> {w['change_cold_ms']:8.1f}({w['change_cold_rt']:.0f}rt) ms | "
                      f"warm {w['main_warm_ms']:7.1f}({w['main_warm_rt']:.0f}rt) -> {w['change_warm_ms']:7.1f}({w['change_warm_rt']:.0f}rt) ms | "
                      f"cpu {w['main_cold_cpu_ms']:.1f}->{w['change_cold_cpu_ms']:.1f} | c2s {w['main_c2s_bytes']:.0f}->{w['change_c2s_bytes']:.0f} | parity=OK")

            nraw = {"a": [], "b": []}
            for _ in range(2):
                nraw["a"].append(measure_case(main_bin, url_10, user, password, st, proxy_10, ["project", "export", f"{st}/repo_small_{suffix}", str(work / "exp_na")], work / "exp_na"))
                nraw["b"].append(measure_case(main_bin, url_10, user, password, st, proxy_10, ["project", "export", f"{st}/repo_small_{suffix}", str(work / "exp_nb")], work / "exp_nb"))
            results["noise_main_vs_main"] = {
                "a_cold_ms": med([r["cold_ms"] for r in nraw["a"]]),
                "b_cold_ms": med([r["cold_ms"] for r in nraw["b"]]),
                "a_cold_rt": med([r["cold_wire"]["round_trips"] for r in nraw["a"]]),
                "b_cold_rt": med([r["cold_wire"]["round_trips"] for r in nraw["b"]]),
            }
        finally:
            proxy_10.close()
            proxy_0.close()

        out_path = Path(args.out)
        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_text(json.dumps(results, indent=2) + "\n")
        print(f"Wrote {out_path}")
    finally:
        shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    main()
