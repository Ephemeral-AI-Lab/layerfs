#!/usr/bin/env python3
"""Real Linux FUSE (SQLite) benchmark for #1958: hot-set retention across
single and concurrent mounted sequential chunk scans.

Usage:
    python3 perf/layerfs-1958/readahead_probation.py <main_layerfs> <change_layerfs> <main_commit> <change_commit> [--aa-out FILE] [--aa-in FILE] [--skip-write]

Must run as a non-root user on ext4 (/var/tmp). Never touches host daemons or
another home. When <main_layerfs> == <change_layerfs>, prints the A/A noise
table and does not write result.json (writes --aa-out if given).
"""
import argparse
import concurrent.futures
import contextlib
import hashlib
import json
import os
import platform
import random
import re
import resource
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path
from statistics import median

CASE = "readahead_probation"
GOAL = "time_ms"
ITEM = "scan_mb"
SIZES = {"small": 80, "large": 800, "opposite": 80}
HOT_COUNT = 400
HOT_BYTES = 100 * 1024
SENTINEL_COUNT = 24
SENTINEL_BYTES = 64 * 1024
READ_BYTES = 128 * 1024
FILE_MIB = 80
MIB = 1024 * 1024
LIMIT = 300
HERE = Path(__file__).resolve().parent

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


def pct(vals, p):
    if not vals:
        return 0.0
    s = sorted(vals)
    idx = min(len(s) - 1, max(0, int(round((p / 100.0) * (len(s) - 1)))))
    return round(s[idx], 3)


def run_cmd(*cmd, env=None, timeout=120, input_text=None):
    return subprocess.run(
        cmd, check=True, text=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        env=env, timeout=timeout, input=input_text,
    ).stdout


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
        pids = daemons(home)
        if not pids:
            return
        for pid in pids:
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


def disk_kb(store_file):
    side = store_file.with_name(store_file.name + "-wal")
    for _ in range(60):
        if not side.exists() or side.stat().st_size == 0:
            break
        time.sleep(0.05)
    return store_file.stat().st_size / 1000.0 if store_file.exists() else 0.0


def parse_obs(text):
    lines = [json.loads(line) for line in text.splitlines() if line.startswith('{"layerfs_observation"')]
    if not lines:
        raise RuntimeError("missing layerfs_observation records in sandbox log")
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
        "reader_sql_stmts": sum(v[0] for v in r_sql),
        "writer_sql_stmts": sum(v[0] for v in w_sql),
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
        "store_sqlite_statements": (b["reader_sql_stmts"] - a["reader_sql_stmts"]) + (b["writer_sql_stmts"] - a["writer_sql_stmts"]),
        "reader_sqlite_statements": b["reader_sql_stmts"] - a["reader_sql_stmts"],
        "writer_sqlite_statements": b["writer_sql_stmts"] - a["writer_sql_stmts"],
        "lock_wait_ns": b["lock_wait_ns"] - a["lock_wait_ns"],
        "immutable_cache": cache_d,
    }


def write_det(path, length, seed):
    rng = random.Random(seed)
    chunk = 1024 * 1024
    left = length
    with path.open("wb") as f:
        while left > 0:
            n = min(chunk, left)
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
            dt = (time.perf_counter() - t0) * 1000.0
            if not buf:
                break
            lat.append(dt)
            h.update(buf)
    finally:
        os.close(fd)
    return h.hexdigest(), lat


def read_hot(mount, count):
    h = hashlib.sha256()
    lat = []
    for i in range(count):
        p = mount / "hot" / f"h{i:04d}.bin"
        t0 = time.perf_counter()
        data = p.read_bytes()
        lat.append((time.perf_counter() - t0) * 1000.0)
        h.update(data)
    return h.hexdigest(), lat


def build_fixtures(base_dir, build):
    fixtures = {}
    for name, scan_mb in SIZES.items():
        fdir = base_dir / f"fix-{name}"
        home = fdir / "home"
        main_data = fdir / "data-main"
        sent_data = fdir / "data-sent"
        for d in (home, main_data, sent_data):
            d.mkdir(parents=True)
        nfiles = scan_mb // FILE_MIB
        if name != "opposite":
            (main_data / "hot").mkdir()
            for i in range(HOT_COUNT):
                write_det(main_data / "hot" / f"h{i:04d}.bin", HOT_BYTES, 10_000 + i)
        (main_data / "scan").mkdir()
        for i in range(nfiles):
            write_det(main_data / "scan" / f"s{i:02d}.bin", FILE_MIB * MIB, 20_000 + (0 if name == "small" else 100 if name == "opposite" else 1000) + i)
        if name == "large":
            for i in range(SENTINEL_COUNT):
                write_det(sent_data / f"x{i:02d}.bin", SENTINEL_BYTES, 30_000 + i)

        env = {**os.environ, "LAYERFS_ROOT": str(home), "LAYERFS_CALLER": "user_bench"}
        run_cmd(str(build), "home", "init", env=env)
        run_cmd(str(build), "store", "create", "t", env=env)
        run_cmd(str(build), "project", "init", "t/p", str(main_data), env=env)
        if name == "large":
            run_cmd(str(build), "project", "init", "t/sentinel", str(sent_data), env=env)
        stop_daemons(home)
        store_src = home / "home" / "store" / "t"
        fixtures[name] = (store_src, nfiles)
    return fixtures


def measure_slot(build, name, store_src, nfiles, tmp_parent):
    root = Path(tempfile.mkdtemp(prefix=f"lfs1958-{name}-", dir=str(tmp_parent))).resolve()
    home = root / "home"
    env = {**os.environ, "LAYERFS_ROOT": str(home), "LAYERFS_CALLER": "user_bench"}
    mounted = []

    def lfs(*args):
        return run_cmd(str(build), *args, env=env, timeout=180)

    def mount_ws(proj, br):
        m = root / f"m-{br}"
        m.mkdir()
        lfs("branch", "fork", proj, br, "main")
        lfs("workspace", "mount", proj, br, "--host", "--name", br, "--path", str(m))
        mounted.append(br)
        return m

    def unmount_ws(br):
        if br in mounted:
            lfs("workspace", "unmount", f"host:{br}")
            mounted.remove(br)

    def snap(br):
        lfs("workspace", "commit", f"host:{br}", "-m", "counts", "--detail")
        return parse_obs(lfs("sandbox", "log", "host", "--store", "t"))

    stop_sample = threading.Event()
    peak_sampled = [0.0]

    def sampler():
        while not stop_sample.is_set():
            _, rss, _, _ = proc_stats(home)
            if rss > peak_sampled[0]:
                peak_sampled[0] = rss
            time.sleep(0.05)

    try:
        home.mkdir()
        lfs("home", "init")
        store_dir_dst = home / "home" / "store" / "t"
        store_dir_dst.parent.mkdir(parents=True, exist_ok=True)
        shutil.copytree(store_src, store_dir_dst)
        store_dst = store_dir_dst / "store.sqlite"
        for suf in ("-wal", "-shm"):
            side = store_dst.with_name(store_dst.name + suf)
            if side.exists():
                side.unlink()
        os.chmod(store_dir_dst, 0o700)
        # Verify projects exist by re-reading store metadata via a throwaway mount or commit.
        d_start = disk_kb(store_dst)
        n_scanners = 4 if name == "large" else 1
        digests = []
        sent_lat = []
        scan_lat = []
        ret_lat = []
        w_fill = None
        m_sent = None
        m_ret = None

        if name != "opposite":
            w_fill = mount_ws("t/p", "w_fill")
            if name == "large":
                m_sent = mount_ws("t/sentinel", "w_sent")
        scan_mounts = [mount_ws("t/p", f"w_scan_{i}") for i in range(n_scanners)]
        if name != "opposite":
            m_ret = mount_ws("t/p", "w_ret")

        obs_pre = snap("w_fill" if w_fill is not None else "w_scan_0")
        hwm_reset = clear_hwm(home)
        _, rss_start, _, _ = proc_stats(home)
        t_samp = threading.Thread(target=sampler, daemon=True)
        t_samp.start()

        # Fill phase
        fill_ms = 0.0
        fill_cpu_ms = 0.0
        if w_fill is not None:
            cpu_f0, _, _, _ = proc_stats(home)
            t_fill0 = time.perf_counter()
            hot_digest0, _ = read_hot(w_fill, HOT_COUNT)
            digests.append(("warm_hot", hot_digest0))
            if m_sent is not None:
                for i in range(SENTINEL_COUNT):
                    _ = (m_sent / f"x{i:02d}.bin").read_bytes()
            fill_ms = (time.perf_counter() - t_fill0) * 1000.0
            cpu_f1, _, _, _ = proc_stats(home)
            fill_cpu_ms = cpu_f1 - cpu_f0
            unmount_ws("w_fill")

        obs0 = snap("w_scan_0")
        cpu_s0, _, _, _ = proc_stats(home)

        # Scan phase
        t_scan0 = time.perf_counter()
        if name == "large":
            stop_sent = threading.Event()
            m_sent_path = root / "m-w_sent"

            def probe_sentinel():
                i = 0
                while not stop_sent.is_set():
                    p = m_sent_path / f"x{i % SENTINEL_COUNT:02d}.bin"
                    ts = time.perf_counter()
                    _ = p.read_bytes()
                    sent_lat.append((time.perf_counter() - ts) * 1000.0)
                    i += 1
                    time.sleep(0.005)

            tp = threading.Thread(target=probe_sentinel, daemon=True)
            tp.start()
            assignments = [[] for _ in range(n_scanners)]
            for idx in range(nfiles):
                assignments[idx % n_scanners].append(idx)

            def worker(wi):
                out = []
                for idx in assignments[wi]:
                    dg, lat = read_seq(scan_mounts[wi] / "scan" / f"s{idx:02d}.bin")
                    out.append((f"s{idx:02d}", dg, lat))
                return out

            with concurrent.futures.ThreadPoolExecutor(max_workers=n_scanners) as ex:
                for res in ex.map(worker, range(n_scanners)):
                    for tag, dg, lat in res:
                        digests.append((tag, dg))
                        scan_lat.extend(lat)
            stop_sent.set()
            tp.join(timeout=5)
        else:
            dg, lat = read_seq(scan_mounts[0] / "scan" / "s00.bin")
            digests.append(("s00", dg))
            scan_lat.extend(lat)

        scan_ms = (time.perf_counter() - t_scan0) * 1000.0
        cpu_s1, _, hwm_scan, threads_scan = proc_stats(home)
        obs_scan = snap("w_scan_0")
        for i in range(n_scanners):
            unmount_ws(f"w_scan_{i}")
        if name == "large":
            unmount_ws("w_sent")

        # Return phase (distinct pre-mounted Workspace in the same live Store)
        ret_ms = 0.0
        ret_cpu_ms = 0.0
        obs_ret = obs_scan
        if m_ret is not None:
            cpu_r0, _, _, _ = proc_stats(home)
            t_ret0 = time.perf_counter()
            ret_dg, ret_lat = read_hot(m_ret, HOT_COUNT)
            ret_ms = (time.perf_counter() - t_ret0) * 1000.0
            cpu_r1, _, _, _ = proc_stats(home)
            ret_cpu_ms = cpu_r1 - cpu_r0
            digests.append(("ret_hot", ret_dg))
            obs_ret = snap("w_ret")

        # Drain phase
        drain_ms = 0.0
        drain_cpu_ms = 0.0
        if m_ret is not None:
            cpu_d0, _, _, _ = proc_stats(home)
            t_drain0 = time.perf_counter()
            unmount_ws("w_ret")
            drain_ms = (time.perf_counter() - t_drain0) * 1000.0
            cpu_d1, _, _, _ = proc_stats(home)
            drain_cpu_ms = cpu_d1 - cpu_d0

        cycle_ms = fill_ms + scan_ms + ret_ms + drain_ms
        scan_cpu_ms = cpu_s1 - cpu_s0
        total_cpu_ms = fill_cpu_ms + scan_cpu_ms + ret_cpu_ms + drain_cpu_ms
        stop_sample.set()
        t_samp.join(timeout=2)
        _, rss_post, hwm_end, threads_end = proc_stats(home)
        time.sleep(0.5)
        _, rss_idle, _, _ = proc_stats(home)
        d_end = disk_kb(store_dst)

        d_fill = delta_obs(obs_pre, obs0) if name != "opposite" else {}
        d_scan = delta_obs(obs0, obs_scan)
        d_ret = delta_obs(obs_scan, obs_ret, fresh_fuse=True) if name != "opposite" else {}
        d_total = delta_obs(obs0, obs_ret, fresh_fuse=(name != "opposite"))
        if name != "opposite":
            tot_fuse = {k: d_scan["kernel_requests_by_type"].get(k, 0) + d_ret["kernel_requests_by_type"].get(k, 0) for k in set(d_scan["kernel_requests_by_type"]) | set(d_ret["kernel_requests_by_type"])}
            d_total["kernel_requests_by_type"] = tot_fuse
            d_total["kernel_requests"] = sum(tot_fuse.values())
        if name != "opposite" and d_ret["kernel_requests_by_type"].get("read", 0) <= 0:
            raise RuntimeError(f"{name}: return-phase reads did not reach daemon: {d_ret}")

        digests.sort()
        same_hash = hashlib.sha256(json.dumps(digests).encode()).hexdigest()
        return {
            "same": same_hash,
            "time_ms": cycle_ms,
            "fill_time_ms": fill_ms,
            "scan_time_ms": scan_ms,
            "return_time_ms": ret_ms,
            "drain_time_ms": drain_ms,
            "cpu_ms": total_cpu_ms,
            "scan_cpu_ms": scan_cpu_ms,
            "return_cpu_ms": ret_cpu_ms,
            "start_memory_mb": rss_start,
            "peak_memory_mb": max(hwm_end, hwm_scan, peak_sampled[0]),
            "post_drain_memory_mb": rss_post,
            "idle_memory_mb": rss_idle,
            "disk_kb": d_end - d_start,
            "threads": max(threads_scan, threads_end),
            "hwm_reset": hwm_reset,
            "scan_p50_ms": pct(scan_lat, 50),
            "scan_p95_ms": pct(scan_lat, 95),
            "scan_p99_ms": pct(scan_lat, 99),
            "ret_p50_ms": pct(ret_lat, 50),
            "ret_p95_ms": pct(ret_lat, 95),
            "ret_p99_ms": pct(ret_lat, 99),
            "sentinel_p50_ms": pct(sent_lat, 50),
            "sentinel_p95_ms": pct(sent_lat, 95),
            "sentinel_p99_ms": pct(sent_lat, 99),
            "counts": d_total,
            "fill_counts": d_fill,
            "scan_counts": d_scan,
            "return_counts": d_ret,
        }
    finally:
        for br in list(mounted):
            with contextlib.suppress(Exception):
                lfs("workspace", "unmount", f"host:{br}")
        stop_daemons(home)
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
    ap.add_argument("--aa-out")
    ap.add_argument("--aa-in")
    ap.add_argument("--skip-write", action="store_true")
    args = ap.parse_args()

    builds = [Path(args.main_bin).resolve(), Path(args.change_bin).resolve()]
    busy = os.getloadavg()[0] > (os.cpu_count() or 1) / 2
    tmp_parent = Path(tempfile.mkdtemp(prefix="lfs1958-sql-", dir="/var/tmp")).resolve()
    began = time.monotonic()
    result = {}
    try:
        fixtures = build_fixtures(tmp_parent, builds[0])
        metrics = (
            "time_ms", "fill_time_ms", "scan_time_ms", "return_time_ms", "drain_time_ms",
            "cpu_ms", "scan_cpu_ms",
            "return_cpu_ms", "start_memory_mb", "peak_memory_mb", "post_drain_memory_mb",
            "idle_memory_mb", "disk_kb", "threads",
            "scan_p50_ms", "scan_p95_ms", "scan_p99_ms",
            "ret_p50_ms", "ret_p95_ms", "ret_p99_ms",
            "sentinel_p50_ms", "sentinel_p95_ms", "sentinel_p99_ms",
        )
        for name, scan_mb in SIZES.items():
            store_src, nfiles = fixtures[name]
            runs = [[], []]
            for pair in range(3):
                for arm in (0, 1) if pair % 2 == 0 else (1, 0):
                    if time.monotonic() - began > LIMIT:
                        sys.exit(f"stopped: over {LIMIT}s limit")
                    rec = measure_slot(builds[arm], name, store_src, nfiles, tmp_parent)
                    if rec["same"] != (runs[0][0]["same"] if runs[0] else rec["same"]):
                        sys.exit(f"stopped: digest mismatch on {name} pair={pair} arm={arm}")
                    runs[arm].append(rec)
            pairs = {k: [[round(a[k], 2), round(b[k], 2)] for a, b in zip(*runs)] for k in metrics}
            first_c = [runs[0][0]["counts"], runs[1][0]["counts"]]
            first_fc = [runs[0][0]["fill_counts"], runs[1][0]["fill_counts"]]
            first_sc = [runs[0][0]["scan_counts"], runs[1][0]["scan_counts"]]
            first_rc = [runs[0][0]["return_counts"], runs[1][0]["return_counts"]]
            result[name] = {
                f"{ITEM}s": scan_mb,
                **{k: [round(median(p[a] for p in pairs[k]), 2) for a in (0, 1)] for k in metrics},
                "pairs": pairs,
                "counts": {k: [c.get(k) for c in first_c] for k in first_c[0]},
                "fill_counts": {k: [c.get(k) for c in first_fc] for k in first_fc[0]} if first_fc[0] else {},
                "scan_counts": {k: [c.get(k) for c in first_sc] for k in first_sc[0]},
                "return_counts": {k: [c.get(k) for c in first_rc] for k in first_rc[0]} if first_rc[0] else {},
            }
    finally:
        shutil.rmtree(tmp_parent, ignore_errors=True)

    rows = []
    for name in ("large", "small", "opposite"):
        r = result[name]
        rows.append([
            f"{name}: {SIZES[name]} MiB",
            f"{r['time_ms'][0]} -> {r['time_ms'][1]}",
            f"{r['scan_time_ms'][0]} -> {r['scan_time_ms'][1]}",
            f"{r['return_time_ms'][0]} -> {r['return_time_ms'][1]}",
            f"{r['cpu_ms'][0]} -> {r['cpu_ms'][1]}",
            f"{r['peak_memory_mb'][0]} -> {r['peak_memory_mb'][1]}",
            f"{r['idle_memory_mb'][0]} -> {r['idle_memory_mb'][1]}",
            f"{r['counts']['store_sqlite_statements'][0]} -> {r['counts']['store_sqlite_statements'][1]}",
        ])
    table([CASE, "Cycle ms", "Scan ms", "Return ms", "CPU ms", "Peak MB", "Idle MB", "SQL stmts"], rows)
    print(f"All digests matched. Took {time.monotonic() - began:.1f}s. busy={busy}")

    if args.aa_out:
        Path(args.aa_out).write_text(json.dumps(result, indent=2) + "\n")
    if builds[0] == builds[1] or args.skip_write:
        print("A/A or --skip-write: result.json not written.")
        return

    entry = {
        "goal": GOAL,
        "env": {
            "os": platform.platform(terse=True),
            "cpu": f"{platform.machine()}, {os.cpu_count()} cores",
            "store": "sqlite",
            "warnings": ["the machine was busy"] if busy else [],
        },
        **result,
    }
    if args.aa_in:
        entry["aa_noise"] = json.loads(Path(args.aa_in).read_text())
    out_path = HERE / "result.json"
    whole = json.loads(out_path.read_text()) if out_path.exists() else {"cases": {}}
    whole["main"], whole["change"] = args.main_commit, args.change_commit
    whole["cases"].setdefault(CASE, {})["fuse"] = entry
    out_path.write_text(json.dumps(whole, indent=2) + "\n")


if __name__ == "__main__":
    main()
