#!/usr/bin/env python3
"""Controlled CLI `layerfs file grep` SWAR literal scan benchmark (#549 PR 3).

Compares `main` vs `change` release bundles in alternating pairs (default 5) on
identical SQLite fixtures at two sizes 10x apart (default 1,000 and 10,000 files),
distinguishing first call (cold host worker) from repeat call (warm host worker)
across fixed literal, full-scan absent fixed literal, ASCII case-fold
(`--ignore-case`), `--count`, >256-byte fixed literal (where `main` skips
whole-text pre-rejection and falls back to line-by-line scanning), and
non-literal regex (opposite case).

Stops the Linux host worker (`layerfs machine stop linux-host --force --json`)
before each pair's first call and tracks `/proc/<pid>` CPU, RSS, HWM, and
threads for the `layerfs worker --host` process holding `worker.lock`, plus
per-call CLI CPU via `RUSAGE_CHILDREN` delta.
"""
import argparse
import hashlib
import json
import os
import resource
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
    p.add_argument("--pairs", type=int, default=5)
    p.add_argument("--small-files", type=int, default=1000)
    p.add_argument("--large-files", type=int, default=10000)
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


def find_host_worker_pids(home: Path):
    locks = {str(p.resolve()) for p in home.rglob("worker.lock")}
    if not locks:
        return []
    pids = []
    for proc in Path("/proc").iterdir():
        if not proc.name.isdigit():
            continue
        try:
            cmd = (proc / "cmdline").read_bytes()
            if b"worker\x00--host" not in cmd:
                continue
            fd_dir = proc / "fd"
            matched = False
            for fd in fd_dir.iterdir():
                try:
                    target = os.readlink(fd)
                except OSError:
                    continue
                if target in locks:
                    matched = True
                    break
            if matched:
                pids.append(int(proc.name))
        except OSError:
            pass
    return sorted(pids)


def worker_stats(home: Path):
    rss_kb = hwm_kb = cpu_ms = threads = 0
    for pid in find_host_worker_pids(home):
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


def stop_host_worker(bin_dir: Path, home: Path, wait_s: float = 2.0):
    pids = find_host_worker_pids(home)
    if not pids:
        return
    env = os.environ.copy()
    env["LAYERFS_ROOT"] = str(home)
    env["LAYERFS_CALLER"] = "bench_swar_549"
    env["LAYERFS_LOGS"] = "0"
    env["PATH"] = f"{bin_dir}:{env.get('PATH', '')}"
    try:
        subprocess.run(
            [str(bin_dir / "layerfs"), "machine", "stop", "linux-host", "--force", "--json"],
            env=env,
            capture_output=True,
            text=True,
            timeout=30,
        )
    except Exception:
        pass
    deadline = time.monotonic() + wait_s
    while time.monotonic() < deadline:
        if not find_host_worker_pids(home):
            return
        time.sleep(0.05)
    for pid in find_host_worker_pids(home):
        try:
            os.kill(pid, signal.SIGTERM)
        except OSError:
            pass
    time.sleep(0.1)


def start_host_worker(bin_dir: Path, home: Path):
    run_cli(bin_dir, home, ["machine", "start", "linux-host", "--json"])


def long_needle() -> str:
    return "LONG_FIXED_549_" + ("xYz123_" * 42)  # 309 bytes (> 256 B cliff)


def build_tree(root: Path, count: int):
    root.mkdir(parents=True, exist_ok=True)
    ln = long_needle()
    for i in range(count):
        sub = root / f"d{i // 64:03d}"
        sub.mkdir(exist_ok=True)
        if i % 97 == 0:
            line = f"match: {ln} id={i}\n"
        elif i % 23 == 0:
            line = f"match: NeedleSwar549 id={i}\n"
        elif i % 29 == 0:
            line = f"match: nEeDlEsWaR549 id={i}\n"
        else:
            line = f"filler: abcdef0123456789 row={i}\n"
        (sub / f"f{i:05d}.txt").write_text(
            line + ('const ROW: &str = "0123456789abcdef_payload_padding_row_value";\n' * 160)
        )


def run_cli(bin_dir: Path, home: Path, args):
    env = os.environ.copy()
    env["LAYERFS_ROOT"] = str(home)
    env["LAYERFS_CALLER"] = "bench_swar_549"
    env["LAYERFS_LOGS"] = "0"
    env["PATH"] = f"{bin_dir}:{env.get('PATH', '')}"
    r0 = resource.getrusage(resource.RUSAGE_CHILDREN)
    t0 = time.perf_counter()
    p = subprocess.run(
        [str(bin_dir / "layerfs"), *args],
        env=env,
        capture_output=True,
        text=True,
        timeout=120,
    )
    ms = (time.perf_counter() - t0) * 1000.0
    r1 = resource.getrusage(resource.RUSAGE_CHILDREN)
    cli_cpu_ms = ((r1.ru_utime - r0.ru_utime) + (r1.ru_stime - r0.ru_stime)) * 1000.0
    if p.returncode != 0:
        raise RuntimeError(f"failed ({p.returncode}): {args}\nstderr: {p.stderr}\nstdout: {p.stdout}")
    return p.stdout, round(ms, 2), round(cli_cpu_ms, 2)


def sha_json(text: str):
    obj = json.loads(text)
    if isinstance(obj, dict):
        for k in ("duration_ms", "elapsed_ms", "timing", "next_cursor", "next_offset_proof"):
            obj.pop(k, None)
    canonical = json.dumps(obj, sort_keys=True)
    return hashlib.sha256(canonical.encode()).hexdigest(), obj


def med(vals):
    return round(statistics.median(vals), 2)


def main():
    args = parse_args()
    main_bin = Path(args.main_bin).resolve()
    chg_bin = Path(args.change_bin).resolve()
    work = Path(tempfile.mkdtemp(prefix="lfs-swar-work-", dir="/var/tmp"))
    out = {"pairs": args.pairs, "sizes": {}, "noise": {}}
    ln = long_needle()

    all_homes = []
    try:
        for sname, count in [("small", args.small_files), ("large", args.large_files)]:
            tdir = work / sname
            build_tree(tdir, count)
            homes = {}
            for arm, bdir in [("main", main_bin), ("change", chg_bin)]:
                h = work / f"home_{sname}_{arm}"
                h.mkdir(parents=True)
                all_homes.append((bdir, h))
                run_cli(bdir, h, ["store", "create", "s", "--json"])
                run_cli(bdir, h, ["project", "init", "s/repo", str(tdir), "--json"])
                stop_host_worker(bdir, h)
                homes[arm] = h

            cases = [
                ("fixed_literal", ["file", "grep", "s/repo", "main", "NeedleSwar549", "--fixed", "--json"]),
                ("fixed_absent_full_scan", ["file", "grep", "s/repo", "main", "NeverPresentSwarNeedle549", "--fixed", "--json"]),
                ("case_fold_absent_full", ["file", "grep", "s/repo", "main", "neverpresentswarneedle549", "--fixed", "--ignore-case", "--json"]),
                ("case_fold", ["file", "grep", "s/repo", "main", "needleswar549", "--fixed", "--ignore-case", "--json"]),
                ("count_fixed", ["file", "grep", "s/repo", "main", "NeedleSwar549", "--fixed", "--count", "--json"]),
                ("long_fixed_309b", ["file", "grep", "s/repo", "main", ln, "--fixed", "--limit", "1000", "--json"]),
                ("regex_opposite", ["file", "grep", "s/repo", "main", "Needle[A-Z][a-z]+549", "--json"]),
            ]
            s_res = {"files": count, "store_kb": {a: dir_kb(homes[a]) for a in homes}, "cases": {}}
            for cname, cargs in cases:
                raw = {"main": [], "change": []}
                shas = {"main": set(), "change": set()}
                for p_idx in range(args.pairs):
                    order = [("main", main_bin), ("change", chg_bin)] if p_idx % 2 == 0 else [("change", chg_bin), ("main", main_bin)]
                    for arm, bdir in order:
                        stop_host_worker(bdir, homes[arm])
                        start_host_worker(bdir, homes[arm])
                        w0 = worker_stats(homes[arm])
                        o1, ms1, ccpu1 = run_cli(bdir, homes[arm], cargs)
                        w1 = worker_stats(homes[arm])
                        assert w1["rss_mb"] > 0, f"host worker not detected for {sname}/{cname}/{arm}"
                        h1, obj1 = sha_json(o1)
                        o2, ms2, ccpu2 = run_cli(bdir, homes[arm], cargs)
                        w2 = worker_stats(homes[arm])
                        h2, _ = sha_json(o2)
                        assert h1 == h2, f"{sname}/{cname}/{arm} cold!=warm"
                        shas[arm].add(h1)
                        matches = obj1.get("total", len(obj1.get("items", obj1.get("matches", [])))) if isinstance(obj1, dict) else 0
                        raw[arm].append({
                            "first_ms": ms1,
                            "repeat_ms": ms2,
                            "first_worker_cpu_ms": round(max(0.0, w1["cpu_ms"] - w0["cpu_ms"]), 1),
                            "repeat_worker_cpu_ms": round(max(0.0, w2["cpu_ms"] - w1["cpu_ms"]), 1),
                            "first_cli_cpu_ms": ccpu1,
                            "repeat_cli_cpu_ms": ccpu2,
                            "worker_peak_rss_mb": max(w1["rss_mb"], w2["rss_mb"]),
                            "worker_hwm_mb": max(w1["hwm_mb"], w2["hwm_mb"]),
                            "worker_threads": max(w1["threads"], w2["threads"]),
                            "sha256": h1,
                            "count_hint": matches,
                        })
                assert shas["main"] == shas["change"], f"parity mismatch on {sname}/{cname}: {shas}"
                parity = "exact"
                s_res["cases"][cname] = {
                    "parity": parity,
                    "main_first_ms": med([r["first_ms"] for r in raw["main"]]),
                    "change_first_ms": med([r["first_ms"] for r in raw["change"]]),
                    "main_repeat_ms": med([r["repeat_ms"] for r in raw["main"]]),
                    "change_repeat_ms": med([r["repeat_ms"] for r in raw["change"]]),
                    "main_first_worker_cpu_ms": med([r["first_worker_cpu_ms"] for r in raw["main"]]),
                    "change_first_worker_cpu_ms": med([r["first_worker_cpu_ms"] for r in raw["change"]]),
                    "main_repeat_worker_cpu_ms": med([r["repeat_worker_cpu_ms"] for r in raw["main"]]),
                    "change_repeat_worker_cpu_ms": med([r["repeat_worker_cpu_ms"] for r in raw["change"]]),
                    "main_first_cli_cpu_ms": med([r["first_cli_cpu_ms"] for r in raw["main"]]),
                    "change_first_cli_cpu_ms": med([r["first_cli_cpu_ms"] for r in raw["change"]]),
                    "main_repeat_cli_cpu_ms": med([r["repeat_cli_cpu_ms"] for r in raw["main"]]),
                    "change_repeat_cli_cpu_ms": med([r["repeat_cli_cpu_ms"] for r in raw["change"]]),
                    "main_worker_peak_rss_mb": med([r["worker_peak_rss_mb"] for r in raw["main"]]),
                    "change_worker_peak_rss_mb": med([r["worker_peak_rss_mb"] for r in raw["change"]]),
                    "main_worker_hwm_mb": med([r["worker_hwm_mb"] for r in raw["main"]]),
                    "change_worker_hwm_mb": med([r["worker_hwm_mb"] for r in raw["change"]]),
                    "main_worker_threads": med([r["worker_threads"] for r in raw["main"]]),
                    "change_worker_threads": med([r["worker_threads"] for r in raw["change"]]),
                    "raw": raw,
                }
                c = s_res["cases"][cname]
                print(
                    f"[{sname:5s} {count:5d}f] {cname:22s} cold {c['main_first_ms']:6.1f} -> {c['change_first_ms']:6.1f} ms "
                    f"(wcpu {c['main_first_worker_cpu_ms']:5.1f}->{c['change_first_worker_cpu_ms']:5.1f}, "
                    f"rss {c['main_worker_peak_rss_mb']:4.1f}->{c['change_worker_peak_rss_mb']:4.1f}) | "
                    f"warm {c['main_repeat_ms']:6.1f} -> {c['change_repeat_ms']:6.1f} ms "
                    f"(wcpu {c['main_repeat_worker_cpu_ms']:5.1f}->{c['change_repeat_worker_cpu_ms']:5.1f}) | {parity}"
                )
            out["sizes"][sname] = s_res

        h = work / "home_small_main"
        na_cold, na_warm, nb_cold, nb_warm = [], [], [], []
        for target_c, target_w in [(na_cold, na_warm), (nb_cold, nb_warm)]:
            for _ in range(3):
                stop_host_worker(main_bin, h)
                start_host_worker(main_bin, h)
                _, mc, _ = run_cli(main_bin, h, ["file", "grep", "s/repo", "main", "NeedleSwar549", "--fixed", "--json"])
                _, mw, _ = run_cli(main_bin, h, ["file", "grep", "s/repo", "main", "NeedleSwar549", "--fixed", "--json"])
                target_c.append(mc)
                target_w.append(mw)
        out["noise"] = {
            "small_fixed_cold_ms": [med(na_cold), med(nb_cold)],
            "small_fixed_warm_ms": [med(na_warm), med(nb_warm)],
        }

        out_path = Path(args.out)
        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_text(json.dumps(out, indent=2) + "\n")
        print(f"Wrote {out_path}")
    finally:
        for bdir, h in all_homes:
            stop_host_worker(bdir, h)
        shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    main()
