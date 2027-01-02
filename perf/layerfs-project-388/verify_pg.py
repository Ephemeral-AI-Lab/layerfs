#!/usr/bin/env python3
"""Mini benchmark and parity driver for Ephemeral-AI-Lab/layerfs-project#388.

Usage:
  python3 perf/layerfs-project-388/verify_pg.py <main_bin> <change_bin> <main_commit> <change_commit> [options]

Environment (no credentials or host-specific paths are hardcoded):
  LAYERFS_BENCH_PG_URL   PostgreSQL URL template, e.g. postgresql://127.0.0.1:5432/{db}?sslmode=disable
  LAYERFS_BENCH_PG_USER  PostgreSQL role (default: postgres)
  LAYERFS_BENCH_PG_PASS  PostgreSQL password (read from env, passed via --password-stdin, never logged)
  LAYERFS_BENCH_PG_DATA  Optional host PGDATA directory for POSIX_FADV_DONTNEED + mincore cold proof
  LAYERFS_BENCH_PG_CONT  Optional Docker container name for cold restarts and cgroup CPU accounting
  LAYERFS_BENCH_OUT      Optional output directory (default: unique subdirectory beside result.json)

Runs 3 alternating AB/BA/AB pairs per case with a 120 s per-invocation watchdog, exact JSON verdict
equality, 6-axis metrics (wall time, client CPU, optional PG cgroup CPU, peak/last RSS, peak scratch
disk bytes, peak client threads, peak active PG connections), optional cold cache verification, and
optional damaged-Store parity checks (`--damage`). Writes append-only output without recording
hostnames, user names, paths, or credentials.
"""

import argparse
import ctypes
import json
import mmap
import os
import shutil
import statistics
import subprocess
import sys
import tempfile
import threading
import time
import uuid
from pathlib import Path

WATCHDOG_S = 120.0
CASES = [
    ("store_verify_small", "bench_small", ["store", "verify", "b388", "--json"]),
    ("project_bld_small", "bench_small", ["project", "verify", "b388/bld", "--json"]),
    ("project_src_small", "bench_small", ["project", "verify", "b388/src", "--json"]),
    ("store_verify_large", "bench_large", ["store", "verify", "b388", "--json"]),
    ("project_big_large", "bench_large", ["project", "verify", "b388/big", "--json"]),
]
DAMAGES = [
    (
        "flipped_pack_byte",
        "UPDATE layerfs.pack SET body = set_byte(body, octet_length(body) - 1,"
        " (get_byte(body, octet_length(body) - 1) # 1))"
        " WHERE pack_id = (SELECT pack_id FROM layerfs.pack ORDER BY pack_id LIMIT 1)",
    ),
    (
        "missing_pack_row",
        "ALTER TABLE layerfs.object_location DROP CONSTRAINT IF EXISTS object_location_pack_id_fkey;"
        " DELETE FROM layerfs.pack WHERE pack_id = (SELECT pack_id FROM layerfs.pack ORDER BY pack_id DESC LIMIT 1);",
    ),
    (
        "truncated_pack_body",
        "ALTER TABLE layerfs.pack DROP CONSTRAINT IF EXISTS pack_check;"
        " ALTER TABLE layerfs.pack DROP CONSTRAINT IF EXISTS pack_directory_check;"
        " UPDATE layerfs.pack SET body = substring(body FROM 1 FOR greatest(1, octet_length(body) - 4))"
        " WHERE pack_id = (SELECT pack_id FROM layerfs.pack ORDER BY pack_id LIMIT 1)",
    ),
    (
        "bad_pack_digest",
        "UPDATE layerfs.pack SET digest = set_byte(digest, 0, (get_byte(digest, 0) # 1))"
        " WHERE pack_id = (SELECT pack_id FROM layerfs.pack ORDER BY pack_id LIMIT 1)",
    ),
    (
        "missing_child_locator",
        "DELETE FROM layerfs.object_location"
        " WHERE object_id = (SELECT object_id FROM layerfs.object_location WHERE role IN (2, 1) ORDER BY role DESC, object_id LIMIT 1)",
    ),
    (
        "corrupt_ordinal_block",
        "UPDATE layerfs.inode_value_block SET body = set_byte(body, octet_length(body) - 1,"
        " (get_byte(body, octet_length(body) - 1) # 1))"
        " WHERE first_ordinal = (SELECT min(first_ordinal) FROM layerfs.inode_value_block)",
    ),
    (
        "bad_file_digest_hint",
        "INSERT INTO layerfs.file_digest(digest, length, root)"
        " SELECT set_byte(decode(repeat('aa', 32), 'hex'), 0, 1), 123, object_id"
        " FROM layerfs.object_location WHERE role IN (1, 5) LIMIT 1 ON CONFLICT DO NOTHING",
    ),
    (
        "bad_branch_head",
        "UPDATE layerfs.branch SET head_commit_id = set_byte(decode(repeat('bb', 33), 'hex'), 0, 18)"
        " WHERE name <> 'main' AND branch_id = (SELECT branch_id FROM layerfs.branch WHERE name <> 'main' ORDER BY branch_id LIMIT 1)",
    ),
]


def evict_and_verify_cold(pgdata: Path):
    if sys.platform != "linux" or not pgdata.is_dir():
        return {"verified": False, "reason": "pgdata unavailable or non-linux"}
    libc = ctypes.CDLL("libc.so.6", use_errno=True)
    libc.mmap.argtypes = [
        ctypes.c_void_p,
        ctypes.c_size_t,
        ctypes.c_int,
        ctypes.c_int,
        ctypes.c_int,
        ctypes.c_longlong,
    ]
    libc.mmap.restype = ctypes.c_void_p
    libc.munmap.argtypes = [ctypes.c_void_p, ctypes.c_size_t]
    libc.munmap.restype = ctypes.c_int
    libc.mincore.argtypes = [ctypes.c_void_p, ctypes.c_size_t, ctypes.c_void_p]
    libc.mincore.restype = ctypes.c_int
    page = os.sysconf("SC_PAGE_SIZE")
    map_failed = ctypes.c_void_p(-1).value
    files, total_bytes, resident = 0, 0, 0
    def fail(error):
        raise error

    for dirpath, dirs, filenames in os.walk(pgdata, onerror=fail):
        if any((Path(dirpath) / name).is_symlink() for name in dirs):
            raise RuntimeError("external data directory cannot be certified cold")
        for fn in filenames:
            fd = os.open(os.path.join(dirpath, fn), os.O_RDONLY | os.O_NOFOLLOW)
            try:
                st = os.fstat(fd)
                if not st.st_size:
                    continue
                files += 1
                total_bytes += st.st_size
                os.posix_fadvise(fd, 0, 0, os.POSIX_FADV_DONTNEED)
                addr = libc.mmap(None, st.st_size, mmap.PROT_READ, mmap.MAP_SHARED, fd, 0)
                if addr is None or addr == map_failed:
                    return {"verified": False, "error": f"mmap errno={ctypes.get_errno()}"}
                try:
                    n_pages = (st.st_size + page - 1) // page
                    vec = (ctypes.c_ubyte * n_pages)()
                    if libc.mincore(ctypes.c_void_p(addr), ctypes.c_size_t(st.st_size), vec) != 0:
                        return {"verified": False, "error": f"mincore errno={ctypes.get_errno()}"}
                    resident += sum(page for b in vec if b & 1)
                finally:
                    libc.munmap(ctypes.c_void_p(addr), ctypes.c_size_t(st.st_size))
            finally:
                os.close(fd)
    return {"verified": files > 0 and resident == 0, "files": files, "total_bytes": total_bytes, "resident_bytes_after": resident}


def pg_cpu_us(container):
    if not container:
        return None
    try:
        cid = subprocess.check_output(["docker", "inspect", container, "--format", "{{.Id}}"], text=True).strip()
        for path in (
            Path(f"/sys/fs/cgroup/system.slice/docker-{cid}.scope/cpu.stat"),
            Path(f"/sys/fs/cgroup/docker/{cid}/cpu.stat"),
        ):
            if path.exists():
                for line in path.read_text().splitlines():
                    if line.startswith("usage_usec "):
                        return int(line.split()[1])
        out = subprocess.check_output(["docker", "exec", container, "cat", "/sys/fs/cgroup/cpu.stat"], text=True)
        for line in out.splitlines():
            if line.startswith("usage_usec "):
                return int(line.split()[1])
    except (OSError, subprocess.CalledProcessError, ValueError):
        return None
    return None


def restart_cold(container, pgdata, user):
    if not pgdata or not pgdata.is_dir():
        raise ValueError("cold comparison requires a readable PGDATA directory")
    quiet = dict(stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    subprocess.run(["docker", "exec", container, "psql", "-U", user, "-d", "postgres",
                    "-v", "ON_ERROR_STOP=1", "-c", "CHECKPOINT;"], check=True, **quiet)
    subprocess.run(["docker", "stop", "-t", "15", container], check=True, **quiet)
    try:
        proof = evict_and_verify_cold(pgdata)
        if not proof["verified"]:
            raise RuntimeError(f"cold cache verification failed: {proof}")
        return proof
    finally:
        subprocess.run(["docker", "start", container], check=True, **quiet)
        for _ in range(60):
            ready = subprocess.run(["docker", "exec", container, "pg_isready", "-U", user,
                                    "-h", "127.0.0.1"], **quiet)
            if ready.returncode == 0:
                break
            time.sleep(0.25)
        else:
            raise RuntimeError(f"container {container} did not become ready after cold restart")


def poll_pg_conns(container, user, db):
    if not container:
        return None
    try:
        out = subprocess.check_output(
            [
                "docker",
                "exec",
                container,
                "psql",
                "-U",
                user,
                "-d",
                "postgres",
                "-t",
                "-A",
                "-c",
                f"SELECT count(*) FROM pg_stat_activity WHERE datname = '{db}' AND pid <> pg_backend_pid();",
            ],
            text=True,
            stderr=subprocess.DEVNULL,
            timeout=3,
        ).strip()
        return int(out)
    except (OSError, subprocess.CalledProcessError, subprocess.TimeoutExpired, ValueError):
        return None


def proc_temp_bytes(pid, tmp_prefix):
    total = 0
    seen = set()
    try:
        fds = os.listdir(f"/proc/{pid}/fd")
    except OSError:
        return 0
    for fd in fds:
        fp = f"/proc/{pid}/fd/{fd}"
        try:
            target = os.readlink(fp)
        except OSError:
            continue
        if target.startswith(("socket:", "pipe:", "anon_inode:", "memfd:")):
            continue
        if target.startswith(tmp_prefix) or "etilqs_" in target:
            try:
                st = os.stat(fp)
            except OSError:
                continue
            key = (st.st_dev, st.st_ino)
            if key not in seen:
                seen.add(key)
                total += st.st_size
    return total


def make_home(base, url, user, password, binary):
    home = tempfile.mkdtemp(prefix="lfs-perf-388-", dir=base)
    tmp = tempfile.mkdtemp(prefix="lfs-tmp-388-", dir=base)
    env = os.environ.copy()
    env["LAYERFS_ROOT"] = home
    env["LAYERFS_CALLER"] = "perf_388"
    env["TMPDIR"] = tmp
    p = subprocess.run(
        [binary, "store", "connect", "b388", url, "--user", user, "--password-stdin"],
        input=password + "\n",
        text=True,
        capture_output=True,
        env=env,
        timeout=30,
    )
    assert p.returncode == 0, p.stderr
    return home, tmp


def run_cli(binary, home, tmp, args, container, user, db, expect_ok=True):
    env = os.environ.copy()
    env["LAYERFS_ROOT"] = home
    env["LAYERFS_CALLER"] = "perf_388"
    env["LAYERFS_LOGS"] = "0"
    env["TMPDIR"] = tmp
    cpu_before = pg_cpu_us(container)
    max_rss_kb, last_rss_kb, max_threads, peak_scratch, peak_conns = 0, 0, 0, 0, 0
    stop = threading.Event()
    t0 = time.perf_counter()
    p = subprocess.Popen([binary] + args, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)

    def poll():
        nonlocal max_rss_kb, last_rss_kb, max_threads, peak_scratch
        while not stop.is_set():
            try:
                for line in Path(f"/proc/{p.pid}/status").read_text().splitlines():
                    if line.startswith("VmHWM:"):
                        max_rss_kb = max(max_rss_kb, int(line.split()[1]))
                    elif line.startswith("VmRSS:"):
                        last_rss_kb = int(line.split()[1])
                    elif line.startswith("Threads:"):
                        max_threads = max(max_threads, int(line.split()[1]))
                peak_scratch = max(peak_scratch, proc_temp_bytes(p.pid, tmp))
            except OSError:
                pass
            time.sleep(0.005)

    def poll_conns():
        nonlocal peak_conns
        while not stop.is_set():
            c = poll_pg_conns(container, user, db)
            if c is not None:
                peak_conns = max(peak_conns, c)
            time.sleep(0.05)

    t = threading.Thread(target=poll, daemon=True)
    tc = threading.Thread(target=poll_conns, daemon=True)
    t.start()
    tc.start()
    out_buf, err_buf = [], []
    to = threading.Thread(target=lambda: out_buf.extend(p.stdout), daemon=True)
    te = threading.Thread(target=lambda: err_buf.extend(p.stderr), daemon=True)
    to.start()
    te.start()
    timed_out = False
    # poll() would reap the child and discard its CPU and peak RSS.
    while True:
        pid, status, rusage = os.wait4(p.pid, os.WNOHANG)
        if pid:
            break
        if time.perf_counter() - t0 > WATCHDOG_S:
            timed_out = True
            p.kill()
            _, status, rusage = os.wait4(p.pid, 0)
            break
        time.sleep(0.002)
    p.returncode = os.waitstatus_to_exitcode(status)
    wall_ms = (time.perf_counter() - t0) * 1000.0
    stop.set()
    to.join(timeout=5)
    te.join(timeout=5)
    p.stdout.close()
    p.stderr.close()
    t.join(timeout=2)
    tc.join(timeout=2)
    cpu_after = pg_cpu_us(container)
    pg_cpu_ms = round((cpu_after - cpu_before) / 1000.0, 1) if cpu_before is not None and cpu_after is not None else None
    rc = -1 if timed_out else p.returncode
    stdout = "".join(out_buf)
    if expect_ok and rc != 0:
        raise RuntimeError(f"{args} failed (rc={rc}, timed_out={timed_out}): {''.join(err_buf)}")
    parsed = json.loads(stdout) if stdout.strip().startswith("{") else None
    if timed_out or not isinstance(parsed, dict) or "status" not in parsed:
        raise RuntimeError(f"{args} did not return a verdict (rc={rc}, timed_out={timed_out})")
    if expect_ok and parsed["status"] != "ok":
        raise RuntimeError(f"{args} returned unsuccessful status {parsed['status']!r}")
    return {
        "rc": rc,
        "parsed": parsed,
        "time_ms": round(wall_ms, 1),
        "cpu_ms": round((rusage.ru_utime + rusage.ru_stime) * 1000.0, 1),
        "pg_cpu_ms": pg_cpu_ms,
        "peak_rss_mib": round(max(rusage.ru_maxrss, max_rss_kb) / 1024.0, 1),
        "last_rss_mib": round(last_rss_kb / 1024.0, 1),
        "scratch_peak_bytes": peak_scratch,
        "threads": max_threads,
        "pg_conns": peak_conns if container else None,
    }


def norm_problem(problem):
    return json.dumps(problem, sort_keys=True, separators=(",", ":"))


def run_damage_parity(bin_a, bin_c, url_tpl, user, password, container, base):
    results, exact, semantic = [], 0, 0
    scopes = [
        ("store", ["store", "verify", "b388", "--json"]),
        ("project:src", ["project", "verify", "b388/src", "--json"]),
        ("project:bld", ["project", "verify", "b388/bld", "--json"]),
    ]
    for dmg_name, dmg_sql in DAMAGES:
        db = f"dmg_{uuid.uuid4().hex}"
        subprocess.run(
            ["docker", "exec", container, "psql", "-U", user, "-d", "postgres", "-v", "ON_ERROR_STOP=1",
             "-c", f"CREATE DATABASE {db} TEMPLATE bench_small OWNER {user};"],
            check=True, stdout=subprocess.DEVNULL,
        )
        url = url_tpl.format(db=db)
        try:
            mutation = subprocess.run(
                ["docker", "exec", container, "psql", "-U", user, "-d", db, "-v", "ON_ERROR_STOP=1",
                 "-c", "SET session_replication_role = replica; " + dmg_sql],
                check=True, capture_output=True, text=True,
            )
            if not mutation.stdout.strip().endswith(" 1"):
                raise RuntimeError(f"{dmg_name} must damage exactly one row: {mutation.stdout}")
            for scope_name, args in scopes:
                ha, ta = make_home(base, url, user, password, bin_a)
                hc, tc = make_home(base, url, user, password, bin_c)
                try:
                    ra = run_cli(bin_a, ha, ta, args, container, user, db, expect_ok=False)
                    rc = run_cli(bin_c, hc, tc, args, container, user, db, expect_ok=False)
                finally:
                    for d in (ha, ta, hc, tc):
                        shutil.rmtree(d, ignore_errors=True)
                same = ra["rc"] == rc["rc"] and ra["parsed"] == rc["parsed"]
                sem = same
                if not same and ra["rc"] == rc["rc"] and isinstance(ra["parsed"], dict) and isinstance(rc["parsed"], dict):
                    pa, pc = dict(ra["parsed"]), dict(rc["parsed"])
                    la, lc = pa.pop("problems", None), pc.pop("problems", None)
                    if pa == pc and isinstance(la, list) and isinstance(lc, list):
                        sem = sorted(norm_problem(p) for p in la) == sorted(norm_problem(p) for p in lc)
                exact += int(same)
                semantic += int(sem)
                results.append(
                    {
                        "case": f"{dmg_name}/{scope_name}",
                        "exact": same,
                        "semantic_match": sem,
                        "rc": [ra["rc"], rc["rc"]],
                        "problems_count": [
                            ra["parsed"].get("problems_count") if ra["parsed"] else None,
                            rc["parsed"].get("problems_count") if rc["parsed"] else None,
                        ],
                    }
                )
        finally:
            subprocess.run(
                ["docker", "exec", container, "psql", "-U", user, "-d", "postgres",
                 "-c", f"DROP DATABASE {db};"],
                check=True, stdout=subprocess.DEVNULL,
            )
    return {"total": len(results), "exact_json_match": exact, "semantic_match": semantic, "details": results}


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("main_bin")
    ap.add_argument("change_bin")
    ap.add_argument("main_commit")
    ap.add_argument("change_commit")
    ap.add_argument("--case", default=None)
    ap.add_argument("--pairs", type=int, default=3)
    ap.add_argument("--damage", action="store_true")
    args = ap.parse_args()

    url_tpl = os.environ["LAYERFS_BENCH_PG_URL"]
    user = os.environ.get("LAYERFS_BENCH_PG_USER", "postgres")
    password = os.environ["LAYERFS_BENCH_PG_PASS"]
    pgdata = Path(os.environ["LAYERFS_BENCH_PG_DATA"]) if os.environ.get("LAYERFS_BENCH_PG_DATA") else None
    container = os.environ.get("LAYERFS_BENCH_PG_CONT")
    out_root = Path(os.environ["LAYERFS_BENCH_OUT"]) if os.environ.get("LAYERFS_BENCH_OUT") else Path(__file__).parent / "runs"
    out_dir = out_root / time.strftime("%Y%m%d_%H%M%S")
    out_dir.mkdir(parents=True, exist_ok=False)

    out = {"main": args.main_commit, "change": args.change_commit, "cases": {}}
    selected = [c for c in CASES if args.case is None or c[0] == args.case]
    with tempfile.TemporaryDirectory(prefix="lfs-perf-388-root-") as base:
        if args.damage:
            if not container:
                raise SystemExit("--damage requires LAYERFS_BENCH_PG_CONT")
            out["damaged_parity"] = run_damage_parity(args.main_bin, args.change_bin, url_tpl, user, password, container, base)
        else:
            for name, db, cmd in selected:
                url = url_tpl.format(db=db)
                pairs = []
                verdict = None
                for i in range(args.pairs):
                    order = [(0, args.main_bin), (1, args.change_bin)] if i % 2 == 0 else [(1, args.change_bin), (0, args.main_bin)]
                    slot = [None, None]
                    for idx, binary in order:
                        cold = restart_cold(container, pgdata, user) if container else {"verified": False}
                        home, tmp = make_home(base, url, user, password, binary)
                        try:
                            res = run_cli(binary, home, tmp, cmd, container, user, db)
                            res["cold_proof"] = cold
                            slot[idx] = res
                        finally:
                            shutil.rmtree(home, ignore_errors=True)
                            shutil.rmtree(tmp, ignore_errors=True)
                    if verdict is None:
                        verdict = slot[0]["parsed"]
                    if any(item["parsed"] != verdict for item in slot):
                        raise RuntimeError(f"{name}: verdict mismatch")
                    pairs.append([{k: v for k, v in s.items() if k != "parsed"} for s in slot])
                keys = ("time_ms", "cpu_ms", "pg_cpu_ms", "peak_rss_mib", "last_rss_mib", "scratch_peak_bytes", "threads", "pg_conns")
                med = lambda idx, k: round(statistics.median(p[idx][k] for p in pairs if p[idx][k] is not None), 1) if any(p[idx][k] is not None for p in pairs) else None
                out["cases"][name] = {
                    "verdict": verdict,
                    "median_main": {k: med(0, k) for k in keys},
                    "median_change": {k: med(1, k) for k in keys},
                    "pairs": pairs,
                }
                print(
                    f"{name}: {out['cases'][name]['median_main']['time_ms']} -> {out['cases'][name]['median_change']['time_ms']} ms"
                    f" | rss {out['cases'][name]['median_main']['peak_rss_mib']} -> {out['cases'][name]['median_change']['peak_rss_mib']} MiB"
                )
    out_path = out_dir / "result.json"
    out_path.write_text(json.dumps(out, indent=2) + "\n")
    print(f"Saved: {out_path}")
    if args.damage and out["damaged_parity"]["semantic_match"] != out["damaged_parity"]["total"]:
        raise SystemExit("damaged verdict mismatch")


if __name__ == "__main__":
    main()
