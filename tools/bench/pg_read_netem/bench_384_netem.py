#!/usr/bin/env python3
"""
PR #1286 (#384) Reproducible Single-Host Netem Benchmark Harness.

Models a running LayerFS daemon (`--host`, release build, isolated HOME, Store open)
connected directly to PostgreSQL 17 with NO user-space proxy, using kernel `tc netem`
fixed delay (no jitter, no loss, no rate limit) on loopback (`lo`) filtered strictly
to the PostgreSQL port (and `full_tar_tcp` port).

Reports per row (N=5 paired alternating main vs pr384 after 1 discarded warm-up):
  - Warm mount from daemon `bind.*` spans + attach time
  - Cold start (daemon spawn + Store open) as a separate line
  - Phase wall times: `blob_read` and `make` + verify
  - Round trips from LayerFS `SqlWork` session counters (daemon observation records)
  - Client/server bytes from kernel `nftables` counters (not a relay)
  - PostgreSQL server CPU time (postmaster + backends via /proc) and bytes sent
  - Peak client daemon memory (`VmHWM`)
  - `full_tar_tcp` baseline over the same link and `tc netem` settings
"""
import argparse
import base64
import hashlib
import json
import os
import re
import shutil
import signal
import socket
import statistics
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

PG_HOST = os.environ.get("BENCH_PG_HOST", "127.0.0.1")
PG_PORT = int(os.environ.get("BENCH_PG_PORT", "25432"))
PG_USER = os.environ.get("BENCH_PG_USER", os.environ.get("USER", "postgres"))
PG_DB = os.environ.get("BENCH_PG_DB", "lfs_bench384")
TAR_PORT = int(os.environ.get("BENCH_TAR_PORT", "29431"))
PGBIN = Path(os.environ.get("BENCH_PG_BIN", "/usr/bin"))
PGDATA = Path(os.environ.get("BENCH_PG_DATA", "/var/lib/postgresql/data"))
BUNDLES = Path(os.environ.get("BENCH_BUNDLES", "./bundles"))
OBS_PROBE = Path(os.environ.get("BENCH_OBS_PROBE", "./obs_probe_bin"))
BASE_DIR = Path(os.environ.get("BENCH_BASE_DIR", "./workloads"))
CLK_TCK = os.sysconf(os.sysconf_names["SC_CLK_TCK"])


def run_sudo(cmd: list[str], check: bool = True) -> subprocess.CompletedProcess:
    p = subprocess.run(["sudo", "-n", *cmd], stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    if check and p.returncode != 0:
        raise RuntimeError(f"sudo cmd failed ({p.returncode}): {cmd}\nstderr: {p.stderr}")
    return p


def set_netem(delay_ms: int):
    run_sudo(["tc", "qdisc", "del", "dev", "lo", "root"], check=False)
    if delay_ms <= 0:
        return
    run_sudo(["tc", "qdisc", "add", "dev", "lo", "root", "handle", "1:", "prio", "bands", "4"])
    run_sudo(["tc", "qdisc", "add", "dev", "lo", "parent", "1:4", "handle", "40:", "netem", "delay", f"{delay_ms}ms", "limit", "100000"])
    # Delay client->PG packets (dport PG_PORT) once -> exact RTT = delay_ms
    run_sudo([
        "tc", "filter", "add", "dev", "lo", "parent", "1:", "protocol", "ip", "prio", "1",
        "u32", "match", "ip", "dst", f"{PG_HOST}/32",
        "match", "ip", "protocol", "6", "0xff",
        "match", "ip", "dport", str(PG_PORT), "0xffff",
        "flowid", "1:4",
    ])
    # Delay full_tar_tcp packets (dport TAR_PORT) once -> exact RTT = delay_ms
    run_sudo([
        "tc", "filter", "add", "dev", "lo", "parent", "1:", "protocol", "ip", "prio", "2",
        "u32", "match", "ip", "dst", f"{PG_HOST}/32",
        "match", "ip", "protocol", "6", "0xff",
        "match", "ip", "dport", str(TAR_PORT), "0xffff",
        "flowid", "1:4",
    ])


def verify_psql_rtt(sslmode: str) -> float:
    """Measure single-query SELECT 1 RTT inside an open psql connection."""
    url = f"postgresql://{PG_USER}@{PG_HOST}:{PG_PORT}/{PG_DB}?sslmode={sslmode}"
    sql = "\\timing on\nSELECT 1;\nSELECT 1;\nSELECT 1;\nSELECT 1;\n"
    p = subprocess.run(
        [str(PGBIN / "psql"), url, "-X", "-q"],
        input=sql, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, check=True,
    )
    times = [float(m) for m in re.findall(r"Time:\s+([0-9.]+)\s+ms", p.stdout)]
    if not times:
        raise RuntimeError(f"Could not parse psql timing from: {p.stdout}")
    return round(statistics.median(times[1:] if len(times) > 1 else times), 3)


def nft_setup():
    run_sudo(["nft", "delete", "table", "inet", "layerfs_bench384"], check=False)
    rules = f"""
table inet layerfs_bench384 {{
    counter pg_c2s {{}}
    counter pg_s2c {{}}
    counter tar_c2s {{}}
    counter tar_s2c {{}}
    chain out {{
        type filter hook output priority 0; policy accept;
        oifname "lo" tcp dport {PG_PORT} counter name "pg_c2s"
        oifname "lo" tcp sport {PG_PORT} counter name "pg_s2c"
        oifname "lo" tcp dport {TAR_PORT} counter name "tar_c2s"
        oifname "lo" tcp sport {TAR_PORT} counter name "tar_s2c"
    }}
}}
"""
    tf = Path(tempfile.mktemp(prefix="lfs_nft_", suffix=".nft"))
    try:
        tf.write_text(rules)
        run_sudo(["nft", "-f", str(tf)])
    finally:
        tf.unlink(missing_ok=True)


def nft_teardown():
    run_sudo(["nft", "delete", "table", "inet", "layerfs_bench384"], check=False)


def nft_read() -> dict[str, int]:
    p = run_sudo(["nft", "-j", "list", "table", "inet", "layerfs_bench384"])
    data = json.loads(p.stdout)
    out = {}
    for item in data.get("nftables", []):
        c = item.get("counter")
        if c:
            out[c["name"]] = int(c["bytes"])
    return out


def read_pg_cpu_ms() -> float:
    """Read cumulative PG server CPU (postmaster utime+stime+cutime+cstime + active children)."""
    pid_file = PGDATA / "postmaster.pid"
    pm_pid = int(pid_file.read_text().splitlines()[0].strip())
    total_ticks = 0

    def stat_ticks(pid: int, include_children: bool = False) -> int:
        try:
            s = Path(f"/proc/{pid}/stat").read_text()
            f = s[s.rfind(")") + 2:].split()
            t = int(f[11]) + int(f[12])
            if include_children:
                t += int(f[13]) + int(f[14])
            return t
        except Exception:
            return 0

    total_ticks += stat_ticks(pm_pid, include_children=True)
    try:
        children = Path(f"/proc/{pm_pid}/task/{pm_pid}/children").read_text().split()
        for c in children:
            if c.isdigit():
                total_ticks += stat_ticks(int(c), include_children=False)
    except Exception:
        pass
    return (total_ticks / CLK_TCK) * 1000.0


def find_daemon_pids(home_dir: Path) -> list[int]:
    rec = home_dir / ".layerfs/home/sandbox/host/daemon/s/record.json"
    if not rec.exists():
        return []
    try:
        pid = int(json.loads(rec.read_text()).get("pid", 0))
        if pid > 0 and Path(f"/proc/{pid}").exists():
            return [pid]
    except Exception:
        pass
    return []


def read_daemon_mem_kb(pids: list[int]) -> dict[str, int]:
    rss = hwm = 0
    for pid in pids:
        try:
            for line in Path(f"/proc/{pid}/status").read_text().splitlines():
                if line.startswith("VmRSS:"):
                    rss += int(line.split()[1])
                elif line.startswith("VmHWM:"):
                    hwm += int(line.split()[1])
        except Exception:
            pass
    return {"rss_kb": rss, "hwm_kb": hwm}


def kill_daemons(home_dir: Path):
    for sig in (signal.SIGTERM, signal.SIGKILL):
        pids = find_daemon_pids(home_dir)
        if not pids:
            return
        for pid in pids:
            try:
                os.kill(pid, sig)
            except Exception:
                pass
        time.sleep(0.15)


def extract_hex(v) -> str:
    if isinstance(v, str):
        return v
    if isinstance(v, dict):
        if "base64" in v:
            return base64.b64decode(v["base64"]).hex()
        if "hex" in v:
            return v["hex"]
    raise ValueError(f"Unsupported key value: {v!r}")


def parse_timing_nodes(telemetry: dict) -> dict[str, float]:
    out = {}
    timing = telemetry.get("timing") or {}
    for node in timing.get("nodes") or []:
        name, _parent, us = node[0], node[1], node[2]
        out[name] = round(us / 1000.0, 3)
    return out


def parse_latest_sql_cumulative(daemon_log: Path) -> dict[str, int]:
    """
    Parse cumulative SqlWork from the latest complete observation call in daemon.log.
    Section 13 = writer (index -1), Section 14 = readers (index >= 0 or -2 for retired).
    In SqlWork SQL_FIELDS order (33 fields):
      index 0 = statements, 27 = round_trips, 28 = prepares, 29 = connects, 30 = returned_bytes.
    """
    if not daemon_log.exists():
        return {"round_trips": 0, "statements": 0, "connects": 0, "prepares": 0}
    groups: dict[tuple, list[dict]] = {}
    order: list[tuple] = []
    for line in daemon_log.read_text(errors="replace").splitlines():
        if not line.startswith('{"layerfs_observation":'):
            continue
        try:
            rec = json.loads(line)
        except Exception:
            continue
        key = (tuple(rec.get("scope") or ()), rec["call"])
        if key not in groups:
            groups[key] = []
            order.append(key)
        groups[key].append(rec)
    if not order:
        return {"round_trips": 0, "statements": 0, "connects": 0, "prepares": 0}
    last_key = order[-1]
    rt = stmts = conns = preps = 0
    for rec in groups[last_key]:
        if rec.get("section") in (13, 14) and rec.get("available") and rec.get("values"):
            vals = rec["values"]
            if len(vals) >= 33:
                stmts += int(vals[0])
                rt += int(vals[-6])
                preps += int(vals[-5])
                conns += int(vals[-4])
    return {"round_trips": rt, "statements": stmts, "connects": conns, "prepares": preps}


def run_layerfs_once(variant: str, sslmode: str, proj: str, branch: str, read_pct: int) -> dict:
    bundle_bin = BUNDLES / variant / "bin"
    cli = str(bundle_bin / "layerfs")
    tmp = Path(tempfile.mkdtemp(prefix=f"lfs384_{variant}_"))
    env = os.environ.copy()
    env["HOME"] = str(tmp)
    env["LAYERFS_CALLER"] = "bench"
    env["PATH"] = f"{bundle_bin}:/usr/bin:/bin:/usr/sbin:/sbin"
    env["SSL_CERT_FILE"] = str(PGDATA / "server.crt")

    def lfs(args, inp=None, check=True):
        t0 = time.perf_counter()
        p = subprocess.run([cli, *args, "--json"], env=env, input=inp,
                           stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        dt = (time.perf_counter() - t0) * 1000.0
        if check and p.returncode != 0:
            raise RuntimeError(f"layerfs {args} failed: {p.stderr[:400]}")
        return (json.loads(p.stdout) if p.stdout.strip() else {}), dt

    try:
        pg_url = f"postgresql://{PG_HOST}:{PG_PORT}/{PG_DB}?sslmode={sslmode}"
        lfs(["home", "init"])
        lfs(["store", "connect", "s", pg_url, "--user", PG_USER, "--password-stdin"], inp="dummy\n")
        lfs(["store", "attach", "s", "--machine", "linux-host"])

        # Cold start (separate metric): spawn daemon + open Store via keepalive mount
        _, cold_start_ms = lfs(["workspace", "mount", "s/keepalive", "alive", "--host", "--name", "ka", "--writeback"])
        lfs(["workspace", "unmount", "host:ka", "--discard"])
        time.sleep(0.05)

        ctrl = json.loads((tmp / ".layerfs/home/sandbox/host/daemon/s/control.json").read_text())
        ep = ctrl["endpoint"]
        sec = extract_hex(ctrl["secret"])
        peer = extract_hex(ctrl["peer"])
        daemon_logs = list((tmp / ".layerfs/home/machine/linux-host/run").rglob("daemon.log"))
        daemon_log = daemon_logs[0] if daemon_logs else Path("/nonexistent")
        pids = find_daemon_pids(tmp)

        target = tmp / "mnt_bench"
        target.mkdir()

        # Baseline snapshots right before warm mount
        nft_0 = nft_read()
        pg_cpu_0 = read_pg_cpu_ms()

        # 1. Warm mount via obs_probe (returns bind.* spans + attach)
        t_m0 = time.perf_counter()
        m_out = subprocess.check_output([
            str(OBS_PROBE), "mount", ep, sec, peer, proj, branch, "w_bench", str(target), "--writeback"
        ], text=True)
        warm_mount_wall_ms = (time.perf_counter() - t_m0) * 1000.0
        m_res = json.loads(m_out)
        ws_id = m_res["workspace_id"]
        ws_ns = str(m_res["namespace"])
        root = Path(m_res["path"])

        bind_spans = parse_timing_nodes(m_res["bind_telemetry"])
        attach_spans = parse_timing_nodes(m_res["attach_telemetry"])
        sql_after_mount = parse_latest_sql_cumulative(daemon_log)
        nft_after_mount = nft_read()
        pg_cpu_after_mount = read_pg_cpu_ms()

        phases = {}
        try:
            if proj == "rr200":
                # Sub-phase A: blob read
                t0 = time.perf_counter()
                h = hashlib.sha256()
                bytes_read = 0
                for k in range(read_pct):
                    data = (root / "deps_blobs" / f"blob_{k:02d}.rlib").read_bytes()
                    bytes_read += len(data)
                    h.update(data)
                blob_ms = (time.perf_counter() - t0) * 1000.0
                subprocess.check_output([str(OBS_PROBE), "status", ep, sec, peer, ws_id, ws_ns], text=True)
                sql_after_blob = parse_latest_sql_cumulative(daemon_log)
                nft_after_blob = nft_read()
                pg_cpu_after_blob = read_pg_cpu_ms()
                phases["blob_read"] = {
                    "wall_ms": round(blob_ms, 2),
                    "bytes_read": bytes_read,
                    "round_trips": sql_after_blob["round_trips"] - sql_after_mount["round_trips"],
                    "client_tx_bytes": nft_after_blob["pg_c2s"] - nft_after_mount["pg_c2s"],
                    "pg_tx_bytes": nft_after_blob["pg_s2c"] - nft_after_mount["pg_s2c"],
                    "pg_cpu_ms": round(pg_cpu_after_blob - pg_cpu_after_mount, 2),
                }

                # Sub-phase B: make + verify
                t0 = time.perf_counter()
                p = subprocess.run(["make", "-j4", "linux"], env=env, cwd=root,
                                   stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, check=True)
                recomp = len(re.findall(r"gcc\s+.*?-c\s+", p.stdout))
                p2 = subprocess.run(["./src/lua", "-e", "print(lfs_probe())"], env=env, cwd=root,
                                    stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, check=True)
                make_ms = (time.perf_counter() - t0) * 1000.0
                subprocess.check_output([str(OBS_PROBE), "status", ep, sec, peer, ws_id, ws_ns], text=True)
                sql_after_make = parse_latest_sql_cumulative(daemon_log)
                nft_after_make = nft_read()
                pg_cpu_after_make = read_pg_cpu_ms()
                phases["make"] = {
                    "wall_ms": round(make_ms, 2),
                    "recompiled": recomp,
                    "probe": p2.stdout.strip(),
                    "round_trips": sql_after_make["round_trips"] - sql_after_blob["round_trips"],
                    "client_tx_bytes": nft_after_make["pg_c2s"] - nft_after_blob["pg_c2s"],
                    "pg_tx_bytes": nft_after_make["pg_s2c"] - nft_after_blob["pg_s2c"],
                    "pg_cpu_ms": round(pg_cpu_after_make - pg_cpu_after_blob, 2),
                }
            elif proj == "multilib_c":
                t0 = time.perf_counter()
                p = subprocess.run(["make"], env=env, cwd=root,
                                   stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, check=True)
                recomp = len(re.findall(r"gcc\s+.*?-c\s+", p.stdout))
                p2 = subprocess.run(["./app_bin"], env=env, cwd=root,
                                    stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, check=True)
                make_ms = (time.perf_counter() - t0) * 1000.0
                subprocess.check_output([str(OBS_PROBE), "status", ep, sec, peer, ws_id, ws_ns], text=True)
                sql_after_make = parse_latest_sql_cumulative(daemon_log)
                nft_after_make = nft_read()
                pg_cpu_after_make = read_pg_cpu_ms()
                phases["make"] = {
                    "wall_ms": round(make_ms, 2),
                    "recompiled": recomp,
                    "probe": p2.stdout.strip(),
                    "round_trips": sql_after_make["round_trips"] - sql_after_mount["round_trips"],
                    "client_tx_bytes": nft_after_make["pg_c2s"] - nft_after_mount["pg_c2s"],
                    "pg_tx_bytes": nft_after_make["pg_s2c"] - nft_after_mount["pg_s2c"],
                    "pg_cpu_ms": round(pg_cpu_after_make - pg_cpu_after_mount, 2),
                }
            mem = read_daemon_mem_kb(pids)
        finally:
            subprocess.run([str(OBS_PROBE), "unmount", ep, sec, peer, ws_id, ws_ns, "--discard"],
                           stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)

        # Mount SQLWork delta from bind_telemetry + attach_telemetry (avoiding keepalive's prior counts)
        bind_sql = m_res["bind_telemetry"].get("sql") or {}
        attach_sql = m_res["attach_telemetry"].get("sql") or {}
        mount_rt = (
            int((bind_sql.get("writer") or {}).get("round_trips", 0))
            + int((bind_sql.get("readers") or {}).get("round_trips", 0))
            + int((attach_sql.get("writer") or {}).get("round_trips", 0))
            + int((attach_sql.get("readers") or {}).get("round_trips", 0))
        )
        total_work_ms = sum(ph["wall_ms"] for ph in phases.values())
        bind_ms = bind_spans.get("store.bind", bind_spans.get("sandbox.mount.bind", 0.0))
        total_ms = round(warm_mount_wall_ms + total_work_ms, 2)
        total_rt = mount_rt + sum(ph["round_trips"] for ph in phases.values())
        total_c2s = (nft_after_mount["pg_c2s"] - nft_0["pg_c2s"]) + sum(ph["client_tx_bytes"] for ph in phases.values())
        total_s2c = (nft_after_mount["pg_s2c"] - nft_0["pg_s2c"]) + sum(ph["pg_tx_bytes"] for ph in phases.values())
        total_pg_cpu = round((pg_cpu_after_mount - pg_cpu_0) + sum(ph["pg_cpu_ms"] for ph in phases.values()), 2)

        return {
            "variant": variant,
            "cold_start_ms": round(cold_start_ms, 2),
            "warm_mount_wall_ms": round(warm_mount_wall_ms, 2),
            "bind_ms": round(bind_ms, 3),
            "bind_spans": bind_spans,
            "attach_spans": attach_spans,
            "mount_rt": mount_rt,
            "phases": phases,
            "total_ms": total_ms,
            "total_rt": total_rt,
            "client_tx_bytes": total_c2s,
            "pg_tx_bytes": total_s2c,
            "pg_cpu_ms": total_pg_cpu,
            "daemon_hwm_mb": round(mem["hwm_kb"] / 1024.0, 2),
        }
    finally:
        kill_daemons(tmp)
        shutil.rmtree(tmp, ignore_errors=True)


def run_full_tar_tcp_once(proj: str, read_pct: int) -> dict:
    src_dir = BASE_DIR / f"base_{proj}"
    dst_dir = Path(tempfile.mkdtemp(prefix=f"tar384_{proj}_"))
    try:
        # Prepare mutated copy of src_dir in memory-like temp or mutate after extract
        nft_0 = nft_read()
        srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        srv.bind((PG_HOST, TAR_PORT))
        srv.listen(1)

        def sender():
            c, _ = srv.accept()
            try:
                p = subprocess.Popen(["tar", "-cf", "-", "-C", str(src_dir), "."], stdout=subprocess.PIPE)
                while True:
                    chunk = p.stdout.read(65536)
                    if not chunk:
                        break
                    c.sendall(chunk)
                p.wait()
            finally:
                c.close()
                srv.close()

        th = threading.Thread(target=sender, daemon=True)
        th.start()

        t_all = time.perf_counter()
        c = socket.create_connection((PG_HOST, TAR_PORT), timeout=10)
        p_ext = subprocess.Popen(["tar", "-xf", "-", "-C", str(dst_dir)], stdin=subprocess.PIPE)
        while True:
            chunk = c.recv(65536)
            if not chunk:
                break
            p_ext.stdin.write(chunk)
        p_ext.stdin.close()
        p_ext.wait()
        c.close()
        th.join()
        transfer_ms = (time.perf_counter() - t_all) * 1000.0
        nft_1 = nft_read()

        # Apply the same 1-file mutation and run the same workload
        blob_ms = 0.0
        if proj == "rr200":
            for idx, rel in enumerate(["src/lbaselib.c", "src/lmathlib.c"]):
                fp = dst_dir / rel
                txt, _ = re.subn(rf"int lfs_tag_{idx}\(void\) \{{ return \d+; \}}", f"int lfs_tag_{idx}(void) {{ return {7 + idx}; }}", fp.read_text(), count=1)
                fp.write_text(txt)
            t0 = time.perf_counter()
            h = hashlib.sha256()
            for k in range(read_pct):
                h.update((dst_dir / "deps_blobs" / f"blob_{k:02d}.rlib").read_bytes())
            blob_ms = (time.perf_counter() - t0) * 1000.0
            t0 = time.perf_counter()
            subprocess.run(["make", "-j4", "linux"], cwd=dst_dir, stdout=subprocess.PIPE, stderr=subprocess.PIPE, check=True)
            subprocess.run(["./src/lua", "-e", "print(lfs_probe())"], cwd=dst_dir, stdout=subprocess.PIPE, stderr=subprocess.PIPE, check=True)
            make_ms = (time.perf_counter() - t0) * 1000.0
        else:
            fp = dst_dir / "app" / "mod_1.c"
            fp.write_text(fp.read_text().replace("10 * COMMON_FACTOR", "17 * COMMON_FACTOR"))
            t0 = time.perf_counter()
            subprocess.run(["make"], cwd=dst_dir, stdout=subprocess.PIPE, stderr=subprocess.PIPE, check=True)
            subprocess.run(["./app_bin"], cwd=dst_dir, stdout=subprocess.PIPE, stderr=subprocess.PIPE, check=True)
            make_ms = (time.perf_counter() - t0) * 1000.0

        return {
            "transfer_ms": round(transfer_ms, 2),
            "blob_ms": round(blob_ms, 2),
            "make_ms": round(make_ms, 2),
            "total_ms": round(transfer_ms + blob_ms + make_ms, 2),
            "tar_bytes": nft_1["tar_s2c"] - nft_0["tar_s2c"],
        }
    finally:
        shutil.rmtree(dst_dir, ignore_errors=True)


def agg(vals: list[float]) -> dict:
    return {
        "median": round(statistics.median(vals), 2),
        "min": round(min(vals), 2),
        "max": round(max(vals), 2),
    }


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--smoke", action="store_true")
    ap.add_argument("--n", type=int, default=5)
    ap.add_argument("--out", default="results_netem.json")
    args = ap.parse_args()

    rows = [
        {"name": "control", "delay_ms": 0, "sslmode": "disable"},
        {"name": "0ms_tls", "delay_ms": 0, "sslmode": "require"},
        {"name": "15ms_tls", "delay_ms": 15, "sslmode": "require"},
        {"name": "30ms_tls", "delay_ms": 30, "sslmode": "require"},
    ]
    workloads = [
        ("multilib_c", "bench_mlib", 0, "multilib_c"),
        ("rr200", "bench_rr200", 10, "rr200_10pct"),
        ("rr200", "bench_rr200", 70, "rr200_70pct"),
        ("rr200", "bench_rr200", 100, "rr200_100pct"),
    ]
    if args.smoke:
        rows = [rows[0], rows[2]]
        workloads = [workloads[0], workloads[1]]
        n_runs = 1
        warmups = 0
    else:
        n_runs = args.n
        warmups = 1

    nft_setup()
    all_results = {
        "host": socket.gethostname(),
        "pg_version": "PostgreSQL 17.12 (single-host 127.0.0.1:25432)",
        "n": n_runs,
        "warmups": warmups,
        "rows": {},
    }
    try:
        for row in rows:
            rname = row["name"]
            delay = row["delay_ms"]
            sslmode = row["sslmode"]
            set_netem(delay)
            psql_rtt = verify_psql_rtt(sslmode)
            print(f"\n=== ROW {rname} (delay={delay}ms, sslmode={sslmode}, psql SELECT 1 = {psql_rtt}ms) ===", flush=True)
            row_data = {"delay_ms": delay, "sslmode": sslmode, "psql_select1_ms": psql_rtt, "workloads": {}}

            for proj, branch, rpct, wtag in workloads:
                print(f"  -- Workload {wtag} --", flush=True)
                # Warm-up (discarded)
                for _ in range(warmups):
                    run_layerfs_once("main", sslmode, proj, branch, rpct)
                    run_layerfs_once("pr384", sslmode, proj, branch, rpct)
                    if rname != "control":
                        run_full_tar_tcp_once(proj, rpct)

                samples = {"main": [], "pr384": [], "full_tar_tcp": []}
                for i in range(n_runs):
                    order = ("main", "pr384") if i % 2 == 0 else ("pr384", "main")
                    for v in order:
                        res = run_layerfs_once(v, sslmode, proj, branch, rpct)
                        samples[v].append(res)
                        print(
                            f"    [{i+1}/{n_runs}] {v:5s}: total={res['total_ms']}ms "
                            f"bind={res['bind_ms']}ms warm_mnt={res['warm_mount_wall_ms']}ms "
                            f"cold={res['cold_start_ms']}ms rt={res['total_rt']} "
                            f"pg_cpu={res['pg_cpu_ms']}ms hwm={res['daemon_hwm_mb']}MB",
                            flush=True,
                        )
                    if rname != "control":
                        tres = run_full_tar_tcp_once(proj, rpct)
                        samples["full_tar_tcp"].append(tres)
                        print(f"    [{i+1}/{n_runs}] tar  : total={tres['total_ms']}ms xfer={tres['transfer_ms']}ms", flush=True)

                summary = {}
                for v in ("main", "pr384"):
                    s = samples[v]
                    summary[v] = {
                        "total_ms": agg([x["total_ms"] for x in s]),
                        "warm_mount_wall_ms": agg([x["warm_mount_wall_ms"] for x in s]),
                        "bind_ms": agg([x["bind_ms"] for x in s]),
                        "cold_start_ms": agg([x["cold_start_ms"] for x in s]),
                        "make_ms": agg([x["phases"]["make"]["wall_ms"] for x in s]),
                        "blob_ms": agg([x["phases"]["blob_read"]["wall_ms"] for x in s]) if proj == "rr200" else None,
                        "total_rt": agg([x["total_rt"] for x in s]),
                        "mount_rt": agg([x["mount_rt"] for x in s]),
                        "client_tx_bytes": agg([x["client_tx_bytes"] for x in s]),
                        "pg_tx_bytes": agg([x["pg_tx_bytes"] for x in s]),
                        "pg_cpu_ms": agg([x["pg_cpu_ms"] for x in s]),
                        "daemon_hwm_mb": agg([x["daemon_hwm_mb"] for x in s]),
                    }
                if samples["full_tar_tcp"]:
                    ts = samples["full_tar_tcp"]
                    summary["full_tar_tcp"] = {
                        "total_ms": agg([x["total_ms"] for x in ts]),
                        "transfer_ms": agg([x["transfer_ms"] for x in ts]),
                        "make_ms": agg([x["make_ms"] for x in ts]),
                        "blob_ms": agg([x["blob_ms"] for x in ts]) if proj == "rr200" else None,
                        "tar_bytes": agg([x["tar_bytes"] for x in ts]),
                    }
                row_data["workloads"][wtag] = {"summary": summary, "samples": samples}
            all_results["rows"][rname] = row_data
    finally:
        set_netem(0)
        nft_teardown()

    Path(args.out).write_text(json.dumps(all_results, indent=2), encoding="utf-8")
    print(f"\nWrote {args.out}", flush=True)


if __name__ == "__main__":
    main()
