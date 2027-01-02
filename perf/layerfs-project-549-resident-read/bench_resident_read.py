#!/usr/bin/env python3
"""Controlled real Linux FUSE resident small-file read benchmark (#549 PR 2).

Fixes the #2038 benchmark bug: `rg -j6` runs WITHOUT `--sort path` during timing;
output lines are sorted in Python ONLY when verifying SHA-256 parity.
Compares `main` vs `change` in 3 alternating pairs on identical SQLite fixtures:
  1. Exact 64 KiB (65,536 B) whole-file payload workload at 2 sizes 10x apart
     (default 64 files = 4 MiB and 640 files = 40 MiB), cold (s1) vs warm (s2, s3),
     targeting the 23-byte WHOLE_FILE_CANONICAL_OVERHEAD boundary bug on `main`.
  2. General `.rs` code trees at 2 sizes 10x apart (432 and 4,332 files):
     `grep -rn`, `rg -j6`, `find`, `du`, `ls -lR`, `tar`, `read_1000`, ordinary
     Commit latency, and 1-WS / 4-WS daemon RSS, CPU, and threads.
"""
import argparse
import hashlib
import json
import os
import shutil
import signal
import statistics
import subprocess
import tempfile
import time
from pathlib import Path


def parse_args():
    p = argparse.ArgumentParser()
    p.add_argument("main_bin", help="Dir with main layerfs & layerfs-daemon")
    p.add_argument("change_bin", help="Dir with change layerfs & layerfs-daemon")
    p.add_argument("--out", required=True)
    p.add_argument("--pairs", type=int, default=3)
    p.add_argument("--small-files", type=int, default=432)
    p.add_argument("--large-files", type=int, default=4332)
    p.add_argument("--small-64k", type=int, default=64)
    p.add_argument("--large-64k", type=int, default=640)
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


def find_daemon_pids(home: Path):
    pids = set()
    for rec in home.rglob("record.json"):
        try:
            data = json.loads(rec.read_text())
            pid = int(data.get("pid", 0))
            if pid > 0 and Path(f"/proc/{pid}").exists():
                cmd = Path(f"/proc/{pid}/cmdline").read_bytes()
                if b"layerfs-daemon" in cmd:
                    pids.add(pid)
        except Exception:
            pass
    if pids:
        return sorted(pids)
    needle = str(home).encode()
    for p in Path("/proc").iterdir():
        if not p.name.isdigit():
            continue
        try:
            cmd = (p / "cmdline").read_bytes()
            if b"layerfs-daemon" not in cmd:
                continue
            env = (p / "environ").read_bytes()
            if needle in env or needle in cmd:
                pids.add(int(p.name))
        except OSError:
            pass
    return sorted(pids)


def daemon_stats(home: Path):
    rss_kb = hwm_kb = cpu_ms = threads = 0
    for pid in find_daemon_pids(home):
        p = Path(f"/proc/{pid}")
        try:
            status = (p / "status").read_text()
            for line in status.splitlines():
                if line.startswith("VmRSS:"):
                    rss_kb += int(line.split()[1])
                elif line.startswith("VmHWM:"):
                    hwm_kb += int(line.split()[1])
                elif line.startswith("Threads:"):
                    threads += int(line.split()[1])
            stat = (p / "stat").read_text().rsplit(")", 1)[1].split()
            ticks = int(stat[11]) + int(stat[12])
            cpu_ms += ticks * 1000.0 / os.sysconf("SC_CLK_TCK")
        except OSError:
            pass
    return {
        "rss_mb": round(rss_kb / 1024.0, 2),
        "hwm_mb": round(hwm_kb / 1024.0, 2),
        "cpu_ms": round(cpu_ms, 1),
        "threads": threads,
    }


def stop_daemon_home(home: Path, wait_s: float = 1.0):
    for pid in find_daemon_pids(home):
        try:
            os.kill(pid, signal.SIGTERM)
        except OSError:
            pass
    deadline = time.monotonic() + wait_s
    while time.monotonic() < deadline:
        if not find_daemon_pids(home):
            return
        time.sleep(0.05)


def build_tree(root: Path, count: int):
    root.mkdir(parents=True, exist_ok=True)
    for i in range(count):
        sub = root / f"d{i // 32:03d}"
        sub.mkdir(exist_ok=True)
        needle = "NEEDLE_RES_549" if i % 19 == 0 else "normal_line"
        body = (
            f"// file {i}\n"
            f"pub fn f_{i}() -> &'static str {{ \"{needle}_{i}\" }}\n"
            + ("let data = 0123456789abcdef0123456789abcdef;\n" * 60)
        )
        (sub / f"f{i:05d}.rs").write_text(body)


def build_64k_tree(root: Path, count: int):
    root.mkdir(parents=True, exist_ok=True)
    unit = b"0123456789abcdef" * 4096  # 65,536 bytes exact
    assert len(unit) == 65536
    for i in range(count):
        header = f"FILE_{i:05d}_".encode()
        (root / f"w{i:05d}.bin").write_bytes(header + unit[len(header):])


def run_cli(bin_dir: Path, home: Path, args, timeout=120):
    env = os.environ.copy()
    env["LAYERFS_ROOT"] = str(home)
    env["LAYERFS_CALLER"] = "bench_res_549"
    env["LAYERFS_LOGS"] = "0"
    env["PATH"] = f"{bin_dir}:{env.get('PATH', '')}"
    p = subprocess.run([str(bin_dir / "layerfs"), *args], env=env, capture_output=True, text=True, timeout=timeout)
    if p.returncode != 0:
        raise RuntimeError(f"failed: {args}\nstderr: {p.stderr}\nstdout: {p.stdout}")
    return p.stdout


def run_scan_cmd(cmd, cwd: Path):
    t0 = time.perf_counter()
    p = subprocess.run(cmd, cwd=cwd, capture_output=True, text=True, timeout=120)
    ms = (time.perf_counter() - t0) * 1000.0
    if p.returncode not in (0, 1):
        raise RuntimeError(f"scan failed ({p.returncode}): {cmd}\n{p.stderr}")
    digest = hashlib.sha256("\n".join(sorted(p.stdout.splitlines())).encode()).hexdigest()
    return round(ms, 2), digest


def read_all_files_ms(mnt: Path, limit: int = 1000):
    files = sorted(p for p in mnt.rglob("*") if p.is_file() and ".git" not in p.parts)[:limit]
    h = hashlib.sha256()
    t0 = time.perf_counter()
    for p in files:
        h.update(p.read_bytes())
    ms = (time.perf_counter() - t0) * 1000.0
    return round(ms, 2), h.hexdigest()


def measure_64k_reads(bin_dir: Path, tree_src: Path, tag: str, repeats: int = 5):
    home = Path(tempfile.mkdtemp(prefix=f"lfs-64k-home-{tag}-", dir="/var/tmp"))
    mnt = Path(tempfile.mkdtemp(prefix=f"lfs-64k-mnt-{tag}-", dir="/var/tmp"))
    try:
        run_cli(bin_dir, home, ["store", "create", "s", "--json"])
        run_cli(bin_dir, home, ["project", "init", "s/repo", str(tree_src), "--json"])
        run_cli(bin_dir, home, ["branch", "fork", "s/repo", "w", "main", "--json"])
        run_cli(bin_dir, home, ["workspace", "mount", "s/repo", "w", "--host", "--path", str(mnt), "--name", "w", "--json"])
        files = sorted(p for p in mnt.iterdir() if p.is_file())
        st_before = daemon_stats(home)
        # Use direct pread (os.open + os.read + os.close) across all files:
        # s1 primes CanonicalCache; s2..s6 exercise warm KernelDataVisit reads!
        def sweep():
            h = hashlib.sha256()
            t0 = time.perf_counter()
            for p in files:
                fd = os.open(p, os.O_RDONLY)
                try:
                    h.update(os.pread(fd, 65536, 0))
                finally:
                    os.close(fd)
            return round((time.perf_counter() - t0) * 1000.0, 2), h.hexdigest()

        s1_ms, h1 = sweep()
        st_cold = daemon_stats(home)
        warm_times = []
        for _ in range(repeats):
            wm, hw = sweep()
            assert hw == h1
            warm_times.append(wm)
        st_warm = daemon_stats(home)
        # Concurrent 16-thread warm pread sweep (10 passes over all 64 KiB files)
        # to expose lock contention and lease overhead when files stay resident.
        import concurrent.futures

        def read_one(p: Path) -> bytes:
            fd = os.open(p, os.O_RDONLY)
            try:
                data = os.pread(fd, 65536, 0)
            finally:
                os.close(fd)
            return hashlib.sha256(data).digest()

        targets = files * 10
        t0 = time.perf_counter()
        with concurrent.futures.ThreadPoolExecutor(max_workers=16) as pool:
            digests = list(pool.map(read_one, targets))
        conc_ms = round((time.perf_counter() - t0) * 1000.0, 2)
        conc_sha = hashlib.sha256(b"".join(sorted(digests))).hexdigest()
        st_after = daemon_stats(home)
        run_cli(bin_dir, home, ["workspace", "unmount", "host:w", "--json"])
        return {
            "s1_ms": s1_ms,
            "warm_med_ms": round(statistics.median(warm_times), 2),
            "warm_all_ms": warm_times,
            "concurrent_16t_warm_ms": conc_ms,
            "concurrent_sha": conc_sha,
            "sha": h1,
            "daemon_cpu_ms": round(st_after["cpu_ms"] - st_before["cpu_ms"], 1),
            "daemon_warm_cpu_ms": round(st_warm["cpu_ms"] - st_cold["cpu_ms"], 1),
            "daemon_conc_cpu_ms": round(st_after["cpu_ms"] - st_warm["cpu_ms"], 1),
            "peak_rss_mb": st_after["rss_mb"],
            "hwm_mb": st_after["hwm_mb"],
            "threads": st_after["threads"],
            "store_kb": dir_kb(home),
        }
    finally:
        if mnt.exists():
            subprocess.run(["fusermount3", "-u", "-z", str(mnt)], capture_output=True)
            shutil.rmtree(mnt, ignore_errors=True)
        stop_daemon_home(home)
        shutil.rmtree(home, ignore_errors=True)


def measure_mount_scans(bin_dir: Path, tree_src: Path, tag: str, rg_bin: str):
    home = Path(tempfile.mkdtemp(prefix=f"lfs-res-home-{tag}-", dir="/var/tmp"))
    mnt = Path(tempfile.mkdtemp(prefix=f"lfs-res-mnt-{tag}-", dir="/var/tmp"))
    try:
        run_cli(bin_dir, home, ["store", "create", "s", "--json"])
        run_cli(bin_dir, home, ["project", "init", "s/repo", str(tree_src), "--json"])
        run_cli(bin_dir, home, ["branch", "fork", "s/repo", "w", "main", "--json"])
        run_cli(bin_dir, home, ["workspace", "mount", "s/repo", "w", "--host", "--path", str(mnt), "--name", "w", "--json"])
        st_before = daemon_stats(home)
        grep_s1, h_g1 = run_scan_cmd(["grep", "-rn", "NEEDLE_RES_549", "."], mnt)
        grep_s2, h_g2 = run_scan_cmd(["grep", "-rn", "NEEDLE_RES_549", "."], mnt)
        grep_s3, h_g3 = run_scan_cmd(["grep", "-rn", "NEEDLE_RES_549", "."], mnt)
        st_after_grep = daemon_stats(home)
        assert h_g1 == h_g2 == h_g3
        rg_s1, h_r1 = run_scan_cmd([rg_bin, "-j6", "--no-config", "--no-ignore", "--hidden", "--glob", "!.git", "-n", "NEEDLE_RES_549", "."], mnt)
        rg_s2, h_r2 = run_scan_cmd([rg_bin, "-j6", "--no-config", "--no-ignore", "--hidden", "--glob", "!.git", "-n", "NEEDLE_RES_549", "."], mnt)
        rg_s3, h_r3 = run_scan_cmd([rg_bin, "-j6", "--no-config", "--no-ignore", "--hidden", "--glob", "!.git", "-n", "NEEDLE_RES_549", "."], mnt)
        st_after_rg = daemon_stats(home)
        assert h_r1 == h_r2 == h_r3
        t0 = time.perf_counter()
        fp = subprocess.run(["find", ".", "-name", "*.rs"], cwd=mnt, capture_output=True, check=True, timeout=120)
        find_ms = round((time.perf_counter() - t0) * 1000.0, 2)
        find_sha = hashlib.sha256("\n".join(sorted(fp.stdout.decode("utf-8", "replace").splitlines())).encode()).hexdigest()
        t0 = time.perf_counter()
        subprocess.run(["du", "-s", "."], cwd=mnt, capture_output=True, check=True, timeout=120)
        du_ms = round((time.perf_counter() - t0) * 1000.0, 2)
        t0 = time.perf_counter()
        subprocess.run(["ls", "-lR", "."], cwd=mnt, capture_output=True, check=True, timeout=120)
        ls_ms = round((time.perf_counter() - t0) * 1000.0, 2)
        t0 = time.perf_counter()
        subprocess.run(["tar", "-cf", "/dev/null", "."], cwd=mnt, capture_output=True, check=True, timeout=120)
        tar_ms = round((time.perf_counter() - t0) * 1000.0, 2)
        read_ms, h_read = read_all_files_ms(mnt, 1000)

        commit_ms = []
        for i in range(10):
            (mnt / f"c_{i}.txt").write_text(f"commit {i}\n")
            t0 = time.perf_counter()
            run_cli(bin_dir, home, ["workspace", "commit", "host:w", "-m", f"c{i}", "--json"])
            commit_ms.append((time.perf_counter() - t0) * 1000.0)

        st_end = daemon_stats(home)
        run_cli(bin_dir, home, ["workspace", "unmount", "host:w", "--json"])
        return {
            "grep": {"s1": grep_s1, "s2": grep_s2, "s3": grep_s3, "sha": h_g1},
            "rg_j6": {"s1": rg_s1, "s2": rg_s2, "s3": rg_s3, "sha": h_r1},
            "nonreg": {"find_ms": find_ms, "find_sha": find_sha, "du_ms": du_ms, "ls_ms": ls_ms, "tar_ms": tar_ms, "read_1000_ms": read_ms, "read_sha": h_read},
            "commit_med_ms": round(statistics.median(commit_ms), 2),
            "daemon_cpu_ms": round(st_after_rg["cpu_ms"] - st_before["cpu_ms"], 1),
            "daemon_grep_cpu_ms": round(st_after_grep["cpu_ms"] - st_before["cpu_ms"], 1),
            "peak_rss_mb": max(st_after_rg["rss_mb"], st_end["rss_mb"]),
            "hwm_mb": max(st_after_rg["hwm_mb"], st_end["hwm_mb"]),
            "threads": st_after_rg["threads"],
            "store_kb": dir_kb(home),
        }
    finally:
        if mnt.exists():
            subprocess.run(["fusermount3", "-u", "-z", str(mnt)], capture_output=True)
            shutil.rmtree(mnt, ignore_errors=True)
        stop_daemon_home(home)
        shutil.rmtree(home, ignore_errors=True)


def measure_4ws(bin_dir: Path, tree_src: Path, rg_bin: str):
    home = Path(tempfile.mkdtemp(prefix="lfs-res-4ws-", dir="/var/tmp"))
    mnts = [Path(tempfile.mkdtemp(prefix=f"lfs-res-m{i}-", dir="/var/tmp")) for i in range(4)]
    try:
        run_cli(bin_dir, home, ["store", "create", "s", "--json"])
        run_cli(bin_dir, home, ["project", "init", "s/repo", str(tree_src), "--json"])
        for i, m in enumerate(mnts):
            run_cli(bin_dir, home, ["branch", "fork", "s/repo", f"b{i}", "main", "--json"])
            run_cli(bin_dir, home, ["workspace", "mount", "s/repo", f"b{i}", "--host", "--path", str(m), "--name", f"w{i}", "--json"])
        before = daemon_stats(home)
        shas = []
        for m in mnts:
            _, h_ws = run_scan_cmd([rg_bin, "-j4", "--no-config", "--no-ignore", "--hidden", "--glob", "!.git", "-n", "NEEDLE_RES_549", "."], m)
            shas.append(h_ws)
        assert len(set(shas)) == 1, f"4ws parity mismatch: {shas}"
        after = daemon_stats(home)
        for i in range(4):
            run_cli(bin_dir, home, ["workspace", "unmount", f"host:w{i}", "--json"])
        return {
            "before_rss_mb": before["rss_mb"],
            "after_rss_mb": after["rss_mb"],
            "after_hwm_mb": after["hwm_mb"],
            "cpu_delta_ms": round(after["cpu_ms"] - before["cpu_ms"], 1),
            "threads": after["threads"],
            "sha": shas[0],
        }
    finally:
        for m in mnts:
            if m.exists():
                subprocess.run(["fusermount3", "-u", "-z", str(m)], capture_output=True)
                shutil.rmtree(m, ignore_errors=True)
        stop_daemon_home(home)
        shutil.rmtree(home, ignore_errors=True)


def med(vals):
    return round(statistics.median(vals), 2)


def main():
    args = parse_args()
    main_bin = Path(args.main_bin).resolve()
    chg_bin = Path(args.change_bin).resolve()
    rg_bin = shutil.which("rg") or ("/var/tmp/lfs-res-bins/rg" if os.path.exists("/var/tmp/lfs-res-bins/rg") else "/root/.pi/agent/bin/rg")
    if not os.path.exists(rg_bin):
        raise RuntimeError("rg binary not found")

    work = Path(tempfile.mkdtemp(prefix="lfs-res-work-", dir="/var/tmp"))
    out = {"pairs": args.pairs, "rg_bin": rg_bin, "rg_sort_flag": False, "whole_64k": {}, "sizes": {}, "four_ws": {}, "noise": {}}
    try:
        for sname, count in [("small_64k", args.small_64k), ("large_64k", args.large_64k)]:
            tdir = work / sname
            build_64k_tree(tdir, count)
            raw = {"main": [], "change": []}
            for p_idx in range(args.pairs):
                order = [("main", main_bin), ("change", chg_bin)] if p_idx % 2 == 0 else [("change", chg_bin), ("main", main_bin)]
                for arm, bdir in order:
                    raw[arm].append(measure_64k_reads(bdir, tdir, f"{sname}-{arm}-{p_idx}"))
            assert {r["sha"] for r in raw["main"]} == {r["sha"] for r in raw["change"]}, f"{sname} parity mismatch"
            assert {r["concurrent_sha"] for r in raw["main"]} == {r["concurrent_sha"] for r in raw["change"]}, f"{sname} concurrent parity mismatch"
            out["whole_64k"][sname] = {
                "files": count,
                "parity_ok": True,
                "summary": {
                    arm: {
                        "s1_ms": med([r["s1_ms"] for r in raw[arm]]),
                        "warm_med_ms": med([r["warm_med_ms"] for r in raw[arm]]),
                        "concurrent_16t_warm_ms": med([r["concurrent_16t_warm_ms"] for r in raw[arm]]),
                        "daemon_cpu_ms": med([r["daemon_cpu_ms"] for r in raw[arm]]),
                        "daemon_warm_cpu_ms": med([r["daemon_warm_cpu_ms"] for r in raw[arm]]),
                        "daemon_conc_cpu_ms": med([r["daemon_conc_cpu_ms"] for r in raw[arm]]),
                        "peak_rss_mb": med([r["peak_rss_mb"] for r in raw[arm]]),
                        "hwm_mb": med([r["hwm_mb"] for r in raw[arm]]),
                        "threads": raw[arm][0]["threads"],
                        "store_kb": med([r["store_kb"] for r in raw[arm]]),
                    }
                    for arm in ("main", "change")
                },
                "raw": raw,
            }
            sm, sc = out["whole_64k"][sname]["summary"]["main"], out["whole_64k"][sname]["summary"]["change"]
            print(f"[{sname} {count}x64KiB] s1 {sm['s1_ms']} -> {sc['s1_ms']} ms | "
                  f"warm {sm['warm_med_ms']} -> {sc['warm_med_ms']} ms | "
                  f"conc16t {sm['concurrent_16t_warm_ms']} -> {sc['concurrent_16t_warm_ms']} ms | "
                  f"warm_cpu {sm['daemon_warm_cpu_ms']} -> {sc['daemon_warm_cpu_ms']} ms | "
                  f"conc_cpu {sm['daemon_conc_cpu_ms']} -> {sc['daemon_conc_cpu_ms']} ms | "
                  f"rss {sm['peak_rss_mb']} -> {sc['peak_rss_mb']} MB | hwm {sm['hwm_mb']} -> {sc['hwm_mb']} MB | thr {sm['threads']} -> {sc['threads']}")

        for sname, count in [("small", args.small_files), ("large", args.large_files)]:
            tdir = work / sname
            build_tree(tdir, count)
            raw = {"main": [], "change": []}
            for p_idx in range(args.pairs):
                order = [("main", main_bin), ("change", chg_bin)] if p_idx % 2 == 0 else [("change", chg_bin), ("main", main_bin)]
                for arm, bdir in order:
                    raw[arm].append(measure_mount_scans(bdir, tdir, f"{sname}-{arm}-{p_idx}", rg_bin))
            assert {r["grep"]["sha"] for r in raw["main"]} == {r["grep"]["sha"] for r in raw["change"]}, "grep parity mismatch"
            assert {r["rg_j6"]["sha"] for r in raw["main"]} == {r["rg_j6"]["sha"] for r in raw["change"]}, "rg parity mismatch"
            assert {r["nonreg"]["find_sha"] for r in raw["main"]} == {r["nonreg"]["find_sha"] for r in raw["change"]}, "find parity mismatch"
            assert {r["nonreg"]["read_sha"] for r in raw["main"]} == {r["nonreg"]["read_sha"] for r in raw["change"]}, "read parity mismatch"
            out["sizes"][sname] = {
                "files": count,
                "parity_ok": True,
                "summary": {
                    arm: {
                        "grep_s1": med([r["grep"]["s1"] for r in raw[arm]]),
                        "grep_s2": med([r["grep"]["s2"] for r in raw[arm]]),
                        "grep_s3": med([r["grep"]["s3"] for r in raw[arm]]),
                        "rg_s1": med([r["rg_j6"]["s1"] for r in raw[arm]]),
                        "rg_s2": med([r["rg_j6"]["s2"] for r in raw[arm]]),
                        "rg_s3": med([r["rg_j6"]["s3"] for r in raw[arm]]),
                        "find_ms": med([r["nonreg"]["find_ms"] for r in raw[arm]]),
                        "du_ms": med([r["nonreg"]["du_ms"] for r in raw[arm]]),
                        "ls_ms": med([r["nonreg"]["ls_ms"] for r in raw[arm]]),
                        "tar_ms": med([r["nonreg"]["tar_ms"] for r in raw[arm]]),
                        "read_1000_ms": med([r["nonreg"]["read_1000_ms"] for r in raw[arm]]),
                        "commit_med_ms": med([r["commit_med_ms"] for r in raw[arm]]),
                        "daemon_cpu_ms": med([r["daemon_cpu_ms"] for r in raw[arm]]),
                        "peak_rss_mb": med([r["peak_rss_mb"] for r in raw[arm]]),
                        "hwm_mb": med([r["hwm_mb"] for r in raw[arm]]),
                        "threads": raw[arm][0]["threads"],
                        "store_kb": med([r["store_kb"] for r in raw[arm]]),
                    }
                    for arm in ("main", "change")
                },
                "raw": raw,
            }
            sm, sc = out["sizes"][sname]["summary"]["main"], out["sizes"][sname]["summary"]["change"]
            print(f"[{sname} {count}f] grep s1/s2/s3 {sm['grep_s1']}/{sm['grep_s2']}/{sm['grep_s3']} -> {sc['grep_s1']}/{sc['grep_s2']}/{sc['grep_s3']} | "
                  f"rg -j6 s1/s2/s3 {sm['rg_s1']}/{sm['rg_s2']}/{sm['rg_s3']} -> {sc['rg_s1']}/{sc['rg_s2']}/{sc['rg_s3']} | "
                  f"r1k {sm['read_1000_ms']} -> {sc['read_1000_ms']} | find {sm['find_ms']} -> {sc['find_ms']} | "
                  f"cpu {sm['daemon_cpu_ms']} -> {sc['daemon_cpu_ms']} | rss {sm['peak_rss_mb']} -> {sc['peak_rss_mb']} | hwm {sm['hwm_mb']} -> {sc['hwm_mb']} | thr {sm['threads']} -> {sc['threads']}")

        out["four_ws"] = {
            "main": measure_4ws(main_bin, work / "small", rg_bin),
            "change": measure_4ws(chg_bin, work / "small", rg_bin),
        }
        assert out["four_ws"]["main"]["sha"] == out["four_ws"]["change"]["sha"], "4ws main vs change mismatch"
        na = [measure_64k_reads(main_bin, work / "small_64k", f"noise-64k-a-{i}") for i in range(2)]
        nb = [measure_64k_reads(main_bin, work / "small_64k", f"noise-64k-b-{i}") for i in range(2)]
        out["noise"] = {
            "64k_warm_ms": [med([r["warm_med_ms"] for r in na]), med([r["warm_med_ms"] for r in nb])],
            "64k_s1_ms": [med([r["s1_ms"] for r in na]), med([r["s1_ms"] for r in nb])],
        }
        out_path = Path(args.out)
        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_text(json.dumps(out, indent=2) + "\n")
        print(f"Wrote {out_path}")
    finally:
        shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    main()
