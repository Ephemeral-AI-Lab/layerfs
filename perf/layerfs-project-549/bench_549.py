#!/usr/bin/env python3
"""Reproducible benchmark suite for layerfs-project#549 (search, mount, SDK, commit, RSS).

Runs real-machine Linux FUSE (`--host`) and PostgreSQL 17 (10 ms RTT via tc netem
on an isolated PostgreSQL container host veth) comparisons across three matched release builds:
  - main     (baseline eefd62769d)
  - track-a  (gh-549-search-batch)
  - full-549 (gh-549-nfs-cleanup)

Every search/list/glob output is checked for byte-identical SHA-256 parity (after
deterministic line sorting only for parallel tools, never modifying raw timings).
Reports all 6 axes: wall time, RAM (VmRSS/VmHWM), disk (write_bytes + Store size),
cache notes, CPU time (daemon + tool), and daemon thread count.
"""
import argparse
import hashlib
import json
import os
import re
import resource
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path
from statistics import median

NEEDLE_RARE = "LAYERFS_549_RARE_NEEDLE_7f3a"
NEEDLE_COMMON = "process_search_record"
RG_BIN = os.environ.get("RG_BIN") or shutil.which("rg") or "rg"
GREP_BIN = os.environ.get("GREP_BIN") or shutil.which("grep") or "grep"
PG_HOST = os.environ.get("PG_HOST", "127.0.0.1")
PG_PORT = int(os.environ.get("PG_PORT", "5432"))
PG_USER = os.environ.get("PG_USER", "postgres")
PG_PASS = os.environ.get("PG_PASS", "")
PG_CONTAINER = os.environ.get("PG_CONTAINER", "layerfs-pg-bench")
VETH_IFACE = os.environ.get("VETH_IFACE", "eth0")


def p95(values):
    if not values:
        return 0.0
    s = sorted(values)
    idx = min(len(s) - 1, int((len(s) - 1) * 0.95 + 0.5))
    return s[idx]


def sha256_sorted_lines(data: bytes) -> str:
    lines = sorted(data.splitlines(keepends=True))
    h = hashlib.sha256()
    for ln in lines:
        h.update(ln)
    return h.hexdigest()


def run_cmd(cmd, env=None, cwd=None, input_text=None, timeout=600, check=True):
    t0 = time.perf_counter()
    ru0 = resource.getrusage(resource.RUSAGE_CHILDREN)
    p = subprocess.run(
        cmd,
        env=env,
        cwd=cwd,
        input=input_text.encode() if input_text is not None else None,
        capture_output=True,
        timeout=timeout,
    )
    dt_ms = (time.perf_counter() - t0) * 1000.0
    ru1 = resource.getrusage(resource.RUSAGE_CHILDREN)
    cpu_ms = ((ru1.ru_utime - ru0.ru_utime) + (ru1.ru_stime - ru0.ru_stime)) * 1000.0
    if check and p.returncode != 0:
        raise RuntimeError(
            f"cmd failed ({p.returncode}): {cmd}\nstdout={p.stdout.decode(errors='replace')[:1000]}"
            f"\nstderr={p.stderr.decode(errors='replace')[:1000]}"
        )
    return p.stdout, p.stderr, p.returncode, dt_ms, cpu_ms


def find_daemon_pid(home: Path):
    for p in (home / "home").glob("sandbox/*/daemon/*/record.json"):
        try:
            data = json.loads(p.read_text())
            pid = (data.get("process") or {}).get("pid") or data.get("pid")
            if pid and Path(f"/proc/{pid}/status").exists():
                return int(pid)
        except Exception:
            pass
    for p in (home / "home").glob("**/daemon.pid"):
        try:
            pid = int(p.read_text().strip())
            if Path(f"/proc/{pid}/status").exists():
                return pid
        except Exception:
            pass
    # Fallback: match /proc cmdline referencing this throwaway home.
    marker = str(home)
    for entry in Path("/proc").iterdir():
        if not entry.name.isdigit():
            continue
        try:
            cmd = (entry / "cmdline").read_bytes().decode(errors="ignore")
            if "layerfs-daemon" in cmd and marker in cmd:
                return int(entry.name)
        except OSError:
            continue
    return None


def proc_stats(pid):
    out = {"cpu_ms": 0.0, "rss_mb": 0.0, "hwm_mb": 0.0, "threads": 0, "write_kb": 0.0}
    if not pid:
        return out
    try:
        st = Path(f"/proc/{pid}/status").read_text()
        for key, field, div in (
            ("VmRSS", "rss_mb", 1024.0),
            ("VmHWM", "hwm_mb", 1024.0),
            ("Threads", "threads", 1),
        ):
            m = re.search(rf"^{key}:\s+(\d+)", st, re.M)
            if m:
                out[field] = int(m.group(1)) / div if div != 1 else int(m.group(1))
    except OSError:
        pass
    try:
        io = Path(f"/proc/{pid}/io").read_text()
        m = re.search(r"^write_bytes:\s+(\d+)", io, re.M)
        if m:
            out["write_kb"] = int(m.group(1)) / 1000.0
    except OSError:
        pass
    try:
        fields = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
        out["cpu_ms"] = (
            (int(fields[11]) + int(fields[12])) * 1000.0 / os.sysconf("SC_CLK_TCK")
        )
    except Exception:
        pass
    return out


def store_disk_kb(store_type, home: Path, db_name: str = ""):
    if store_type == "sqlite":
        p = home / "home" / "store" / "s1" / "store.sqlite"
        return round(p.stat().st_size / 1000.0, 1) if p.exists() else 0.0
    out, _, _, _, _ = run_cmd(
        [
            "docker", "exec", PG_CONTAINER,
            "psql", "-U", PG_USER, "-d", "postgres", "-tAc",
            f"SELECT pg_database_size('{db_name}');",
        ]
    )
    return round(int(out.decode().strip()) / 1000.0, 1)


def pg_psql(sql: str):
    run_cmd(
        ["docker", "exec", PG_CONTAINER, "psql", "-v", "ON_ERROR_STOP=1", "-U", PG_USER, "-d", "postgres", "-c", sql]
    )


class PgCountProxy:
    """Lightweight TCP proxy counting PostgreSQL round trips and bytes."""

    def __init__(self, upstream_host=PG_HOST, upstream_port=PG_PORT):
        self.upstream_host = upstream_host
        self.upstream_port = upstream_port
        self.sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self.sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self.sock.bind(("127.0.0.1", 0))
        self.port = self.sock.getsockname()[1]
        self.sock.listen(64)
        self.sock.settimeout(0.2)
        self.stop_ev = threading.Event()
        self.lock = threading.Lock()
        self.reset()
        self.threads = []
        self.accept_thread = threading.Thread(target=self._accept_loop, daemon=True)
        self.accept_thread.start()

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

    def _accept_loop(self):
        while not self.stop_ev.is_set():
            try:
                client, _ = self.sock.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            with self.lock:
                self.conns += 1
            t = threading.Thread(target=self._handle, args=(client,), daemon=True)
            t.start()
            self.threads.append(t)

    def _handle(self, client: socket.socket):
        try:
            upstream = socket.create_connection((self.upstream_host, self.upstream_port), timeout=10)
        except OSError:
            client.close()
            return
        last = {"dir": None}
        dlock = threading.Lock()

        def pipe(src, dst, is_c2s):
            try:
                while not self.stop_ev.is_set():
                    data = src.recv(65536)
                    if not data:
                        break
                    with dlock:
                        if is_c2s and last["dir"] == "s2c":
                            with self.lock:
                                self.round_trips += 1
                        last["dir"] = "c2s" if is_c2s else "s2c"
                    with self.lock:
                        if is_c2s:
                            self.c2s_bytes += len(data)
                        else:
                            self.s2c_bytes += len(data)
                    dst.sendall(data)
            except OSError:
                pass
            finally:
                try:
                    dst.shutdown(socket.SHUT_WR)
                except OSError:
                    pass

        t1 = threading.Thread(target=pipe, args=(client, upstream, True), daemon=True)
        t2 = threading.Thread(target=pipe, args=(upstream, client, False), daemon=True)
        t1.start()
        t2.start()
        t1.join()
        t2.join()
        client.close()
        upstream.close()

    def close(self):
        self.stop_ev.set()
        self.sock.close()
        self.accept_thread.join(timeout=2)


def generate_fixture(root: Path, count: int, with_git: bool):
    """Create a deterministic realistic source tree with exact regular file count."""
    if root.exists():
        shutil.rmtree(root)
    root.mkdir(parents=True)
    # 36 files per leaf dir -> neat branching for both 4,332 and 43,324.
    created = 0
    per_dir = 32
    rare_every = max(1, count // 40)
    num_dirs = (count + per_dir - 1) // per_dir
    for d in range(num_dirs):
        pkg = d // 16
        mod = d % 16
        dir_path = root / f"pkg_{pkg:03d}" / f"mod_{mod:02d}"
        dir_path.mkdir(parents=True, exist_ok=True)
        for j in range(per_dir):
            if created >= count:
                break
            idx = created
            created += 1
            ext = "rs" if idx % 3 != 2 else "md"
            fp = dir_path / f"item_{idx:05d}.{ext}"
            lines = [
                f"// Module pkg_{pkg:03d}::mod_{mod:02d} item {idx}",
                f"pub fn {NEEDLE_COMMON}_{idx}(value: u64) -> u64 {{",
                f"    let acc = value.wrapping_mul({idx * 37 + 13});",
                "    acc ^ 0x55aa_1234_5678_9abc",
                "}",
            ]
            if idx % rare_every == 0:
                lines.append(f"// hit marker: {NEEDLE_RARE} id={idx}")
            # Mix realistic file sizes: ~3 KiB average -> 43,324 files ~= 135 MiB (> 8x 16 MiB DecodedPages).
            if idx % 2000 == 0:
                repeat = 3000  # ~192 KiB multi-chunk (> 128 KiB)
            elif idx % 200 == 0:
                repeat = 260   # ~16 KiB
            else:
                repeat = 42    # ~2.7 KiB
            body_line = f"pub const TABLE_{idx:05d}: &str = \"searchable_token_{idx % 97}_payload_padding_0123456789abcdef\";\n"
            text = "\n".join(lines) + "\n" + (body_line * repeat)
            fp.write_text(text)
    if with_git:
        run_cmd(["git", "init", "-q"], cwd=root)
        run_cmd(["git", "config", "user.name", "Bench"], cwd=root)
        run_cmd(["git", "config", "user.email", "bench@local"], cwd=root)
        run_cmd(["git", "add", "-A"], cwd=root)
        run_cmd(["git", "commit", "-q", "-m", "fixture"], cwd=root)
        run_cmd(["git", "gc", "-q"], cwd=root)
    return created


def lfs_env(home: Path):
    return {
        **os.environ,
        "LAYERFS_ROOT": str(home),
        "HOME": str(home.parent),
        "LAYERFS_CALLER": os.environ.get("LAYERFS_BENCH_CALLER", "layerfs_bench_549"),
        "LAYERFS_LOGS_TAG": "gh:layerfs-project:549",
    }


def cli_call(layerfs_bin: Path, home: Path, *args, stdin_text=None, timeout=600):
    out, err, rc, dt_ms, cpu_ms = run_cmd(
        [str(layerfs_bin), *args],
        env=lfs_env(home),
        input_text=stdin_text,
        timeout=timeout,
    )
    return out.decode(), dt_ms, cpu_ms


def prepare(args):
    base = Path(args.work_dir)
    base.mkdir(parents=True, exist_ok=True)
    fix_dir = base / "fixtures"
    stores_dir = base / "stores"
    stores_dir.mkdir(exist_ok=True)
    main_bin = Path(args.main_bin)

    for size_name, count, with_git in [("small", 4332, True), ("large", 43324, False)]:
        src = fix_dir / size_name
        if not src.exists():
            print(f"Generating fixture {size_name} ({count} files, git={with_git})...", flush=True)
            n = generate_fixture(src, count, with_git)
            print(f"  created {n} files in {src}", flush=True)
        else:
            print(f"Fixture {size_name} already exists at {src}", flush=True)

        # SQLite template home
        sq_tpl = stores_dir / f"{size_name}-sqlite"
        if not sq_tpl.exists():
            print(f"Importing SQLite template {size_name}...", flush=True)
            sq_tpl.mkdir(parents=True)
            home = sq_tpl / "root"
            home.mkdir()
            home.chmod(0o711)
            cli_call(main_bin, home, "home", "init")
            cli_call(main_bin, home, "machine", "start", "linux-host")
            cli_call(main_bin, home, "store", "create", "s1", "--machine", "linux-host")
            cli_call(main_bin, home, "project", "init", "s1/proj", str(src), "--progress", timeout=900)
            cli_call(main_bin, home, "branch", "fork", "s1/proj", "bench", "main")
            for b in ("b1", "b2", "b3", "b4"):
                cli_call(main_bin, home, "branch", "fork", "s1/proj", b, "main")
            cli_call(main_bin, home, "machine", "stop", "linux-host", "--force")
            print(f"  SQLite template ready: {store_disk_kb('sqlite', home):.1f} KiB", flush=True)

        # PostgreSQL template DB
        db_tpl = f"lfs549_{size_name}_tpl"
        out, _, _, _, _ = run_cmd(
            ["docker", "exec", PG_CONTAINER, "psql", "-U", PG_USER, "-d", "postgres", "-tAc",
             f"SELECT 1 FROM pg_database WHERE datname='{db_tpl}';"]
        )
        if out.decode().strip() != "1":
            print(f"Importing PG template {db_tpl}...", flush=True)
            pg_psql(f"CREATE DATABASE {db_tpl};")
            tmp_parent = Path(tempfile.mkdtemp(prefix=f"lfs549-pginit-{size_name}-", dir=str(base)))
            try:
                tmp_parent.chmod(0o711)
                home = tmp_parent / "root"
                home.mkdir()
                cli_call(main_bin, home, "home", "init")
                cli_call(main_bin, home, "machine", "start", "linux-host")
                cli_call(
                    main_bin, home, "store", "connect", "s1",
                    f"postgresql://{PG_HOST}:{PG_PORT}/{db_tpl}",
                    "--user", PG_USER, "--password-stdin",
                    stdin_text=PG_PASS + "\n",
                )
                cli_call(main_bin, home, "project", "init", "s1/proj", str(src), "--progress", timeout=900)
                cli_call(main_bin, home, "branch", "fork", "s1/proj", "bench", "main")
                cli_call(main_bin, home, "machine", "stop", "linux-host", "--force")
            finally:
                shutil.rmtree(tmp_parent, ignore_errors=True)
            # Ensure no lingering connections before TEMPLATE use.
            pg_psql(f"SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname='{db_tpl}' AND pid <> pg_backend_pid();")
            print(f"  PG template ready: {store_disk_kb('postgres', Path('.'), db_tpl):.1f} KiB", flush=True)
        else:
            print(f"PG template {db_tpl} already exists", flush=True)


class TempHome:
    def __init__(self, base: Path, layerfs_bin: Path, store_type: str, size_name: str, pg_addr=None, pg_port=PG_PORT):
        self.base = base
        self.layerfs_bin = layerfs_bin
        self.store_type = store_type
        self.size_name = size_name
        self.pg_addr = pg_addr
        self.pg_port = pg_port
        self.parent = Path(tempfile.mkdtemp(prefix=f"lfs549-run-{store_type}-{size_name}-", dir=str(base)))
        self.parent.chmod(0o711)
        self.home = self.parent / "root"
        self.db_name = ""

    def __enter__(self):
        if self.store_type == "sqlite":
            tpl_root = self.base / "stores" / f"{self.size_name}-sqlite" / "root"
            shutil.copytree(tpl_root, self.home)
            tpl_str = str(tpl_root)
            new_str = str(self.home)
            for jp in self.home.rglob("*.json"):
                try:
                    txt = jp.read_text()
                    if tpl_str in txt:
                        jp.write_text(txt.replace(tpl_str, new_str))
                except OSError:
                    pass
            cli_call(self.layerfs_bin, self.home, "machine", "start", "linux-host")
        else:
            self.home.mkdir()
            self.db_name = f"lfs549_run_{self.size_name}_{int(time.time() * 1000)}_{os.getpid()}"
            tpl = f"lfs549_{self.size_name}_tpl"
            pg_psql(f"SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname='{tpl}' AND pid <> pg_backend_pid();")
            pg_psql(f"CREATE DATABASE {self.db_name} TEMPLATE {tpl};")
            cli_call(self.layerfs_bin, self.home, "home", "init")
            cli_call(self.layerfs_bin, self.home, "machine", "start", "linux-host")
            host = self.pg_addr or PG_HOST
            cli_call(
                self.layerfs_bin, self.home, "store", "connect", "s1",
                f"postgresql://{host}:{self.pg_port}/{self.db_name}",
                "--user", PG_USER, "--password-stdin",
                stdin_text=PG_PASS + "\n",
            )
            cli_call(self.layerfs_bin, self.home, "store", "attach", "s1", "--machine", "linux-host")
        return self

    def __exit__(self, *_):
        try:
            cli_call(self.layerfs_bin, self.home, "machine", "stop", "linux-host", "--force", timeout=60)
        except Exception as e:
            print(f"warn: stop failed: {e}", file=sys.stderr)
        shutil.rmtree(self.parent, ignore_errors=True)
        if self.db_name:
            try:
                pg_psql(f"SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname='{self.db_name}' AND pid <> pg_backend_pid();")
                pg_psql(f"DROP DATABASE IF EXISTS {self.db_name};")
            except Exception as e:
                print(f"warn: drop db failed: {e}", file=sys.stderr)


def measure_scan(tool_cmd, mount_path: Path, daemon_pid, timeout=600):
    s0 = proc_stats(daemon_pid)
    out, _, rc, wall_ms, tool_cpu_ms = run_cmd(tool_cmd, cwd=mount_path, timeout=timeout, check=False)
    if rc not in (0, 1):
        raise RuntimeError(f"scan failed rc={rc}: {tool_cmd}")
    s1 = proc_stats(daemon_pid)
    return {
        "wall_ms": round(wall_ms, 2),
        "tool_cpu_ms": round(tool_cpu_ms, 2),
        "daemon_cpu_ms": round(max(0.0, s1["cpu_ms"] - s0["cpu_ms"]), 2),
        "total_cpu_ms": round(tool_cpu_ms + max(0.0, s1["cpu_ms"] - s0["cpu_ms"]), 2),
        "daemon_rss_mb": round(s1["rss_mb"], 2),
        "daemon_hwm_mb": round(s1["hwm_mb"], 2),
        "daemon_threads": s1["threads"],
        "daemon_write_kb": round(max(0.0, s1["write_kb"] - s0["write_kb"]), 2),
        "sha256": sha256_sorted_lines(out),
        "lines": len(out.splitlines()),
    }


def apply_netem():
    run_cmd(["tc", "qdisc", "replace", "dev", VETH_IFACE, "root", "netem", "delay", "10ms"])
    out, _, _, _, _ = run_cmd(["ping", "-c", "5", PG_HOST])
    print(out.decode().strip(), flush=True)
    return out.decode().strip().replace(PG_HOST, "<pg-host>")


def clear_netem():
    run_cmd(["tc", "qdisc", "del", "dev", VETH_IFACE, "root"], check=False)


def parse_builds(spec_list):
    builds = []
    for item in spec_list:
        label, path = item.split("=", 1)
        builds.append((label, Path(path)))
    return builds


def check_parity(seen_map, key, label, sha):
    if key not in seen_map:
        seen_map[key] = sha
    elif seen_map[key] != sha:
        raise AssertionError(f"PARITY MISMATCH on {key}: {label}={sha} vs baseline={seen_map[key]}")


def mount_ws(bpath: Path, th, branch: str, name: str):
    cli_call(bpath, th.home, "workspace", "mount", "s1/proj", branch, "--sandbox", "sb1", "--name", name)
    pid = find_daemon_pid(th.home)
    if not pid:
        raise RuntimeError(f"could not find daemon pid for {th.home}")
    expected_sha = hashlib.sha256((bpath.parent / "layerfs-daemon").read_bytes()).hexdigest()
    actual_sha = hashlib.sha256(Path(f"/proc/{pid}/root/layerfs/daemon/bin/layerfs-daemon").read_bytes()).hexdigest()
    if actual_sha != expected_sha:
        raise RuntimeError(f"daemon sha mismatch: expected={expected_sha} actual={actual_sha}")
    return pid, Path(f"/proc/{pid}/root/layerfs/workspaces/{name}"), actual_sha


def ensure_sandbox(bpath: Path, th, workspaces: int = 16):
    cli_call(bpath, th.home, "sandbox", "create", "sb1", "--machine", "linux-host", "--workspaces", str(workspaces))


def bench_mount_search(base: Path, builds, store_type: str, size_name: str, pairs: int, do_gt70: bool, timeout: int):
    print(f"\n=== MOUNT SEARCH: {store_type} {size_name} pairs={pairs} gt70={do_gt70} ===", flush=True)
    results = {"runs": {lbl: [] for lbl, _ in builds}, "pg_counters": {}}
    parity = {}
    tools = [
        ("grep", [GREP_BIN, "-rn", "--exclude-dir=.git", NEEDLE_RARE, "."]),
        ("rg", [RG_BIN, "-j6", "--no-heading", "--color", "never", "--sort", "path", NEEDLE_RARE, "."]),
    ]

    for p_idx in range(pairs):
        order = builds if p_idx % 2 == 0 else list(reversed(builds))
        for label, bpath in order:
            entry = {"pair": p_idx, "tools": {}}
            for tool_name, tool_cmd in tools:
                # Fresh TempHome + daemon + mount per tool so scan1 is genuinely cold!
                with TempHome(base, bpath, store_type, size_name) as th:
                    ensure_sandbox(bpath, th, 16)
                    entry["store_kb"] = store_disk_kb(store_type, th.home, th.db_name)
                    pid, mnt, dsha = mount_ws(bpath, th, "bench", "bench")
                    entry["daemon_pid"] = pid
                    entry["daemon_sha256"] = dsha
                    scans = {}
                    scans["scan1_cold"] = measure_scan(tool_cmd, mnt, pid, timeout=timeout)
                    scans["scan2_lt60"] = measure_scan(tool_cmd, mnt, pid, timeout=timeout)
                    scans["scan3_lt60"] = measure_scan(tool_cmd, mnt, pid, timeout=timeout)
                    if do_gt70 and p_idx == 0:
                        time.sleep(70)
                        scans["scan4_gt70"] = measure_scan(tool_cmd, mnt, pid, timeout=timeout)
                    cli_call(bpath, th.home, "workspace", "unmount", "sb1:bench")
                    for sk, sv in scans.items():
                        check_parity(parity, f"{store_type}/{size_name}/{tool_name}/{sk}", label, sv["sha256"])
                    entry["tools"][tool_name] = scans
                    print(
                        f"  [{label}] pair={p_idx} {tool_name}: "
                        f"s1={scans['scan1_cold']['wall_ms']:.1f}ms "
                        f"s2={scans['scan2_lt60']['wall_ms']:.1f}ms "
                        f"s3={scans['scan3_lt60']['wall_ms']:.1f}ms"
                        + (f" s4(>70s)={scans['scan4_gt70']['wall_ms']:.1f}ms" if "scan4_gt70" in scans else "")
                        + f" rss={scans['scan1_cold']['daemon_rss_mb']:.1f}MB hwm={scans['scan1_cold']['daemon_hwm_mb']:.1f}MB thr={scans['scan1_cold']['daemon_threads']}",
                        flush=True,
                    )
            results["runs"][label].append(entry)

    # Untimed PG counter pass through proxy (no netem needed here).
    if store_type == "postgres":
        clear_netem()
        proxy = PgCountProxy()
        try:
            for label, bpath in builds:
                results["pg_counters"][label] = {}
                for tool_name, tool_cmd in tools:
                    with TempHome(base, bpath, "postgres", size_name, pg_addr="127.0.0.1", pg_port=proxy.port) as th:
                        ensure_sandbox(bpath, th, 16)
                        pid, mnt, _ = mount_ws(bpath, th, "bench", "bench")
                        proxy.reset()
                        measure_scan(tool_cmd, mnt, pid, timeout=timeout)
                        c1 = proxy.snapshot()
                        proxy.reset()
                        measure_scan(tool_cmd, mnt, pid, timeout=timeout)
                        c2 = proxy.snapshot()
                        cli_call(bpath, th.home, "workspace", "unmount", "sb1:bench")
                        results["pg_counters"][label][tool_name] = {"scan1_cold": c1, "scan2_lt60": c2}
                        print(f"  PG_CNT [{label}] {tool_name}: cold_rt={c1['round_trips']} ({c1['s2c_bytes']}B down) warm_rt={c2['round_trips']}", flush=True)
        finally:
            proxy.close()
    return results


def bench_sdk(base: Path, builds, store_type: str, size_name: str, pairs: int):
    print(f"\n=== SDK SEARCH: {store_type} {size_name} pairs={pairs} ===", flush=True)
    ops = [
        ("file_grep", ["file", "grep", "s1/proj", "main", "--fixed", NEEDLE_RARE, "/", "--limit", "1000", "--json"]),
        ("file_glob", ["file", "glob", "s1/proj", "main", "**/*.rs", "/pkg_000", "--limit", "1000", "--json"]),
        ("file_list_root", ["file", "list", "s1/proj", "main", "/", "--limit", "1000", "--json"]),
        ("file_list_dir", ["file", "list", "s1/proj", "main", "/pkg_000/mod_00", "--limit", "1000", "--json"]),
    ]
    results = {"runs": {lbl: [] for lbl, _ in builds}, "pg_counters": {}}
    parity = {}
    for p_idx in range(pairs):
        order = builds if p_idx % 2 == 0 else list(reversed(builds))
        for label, bpath in order:
            rec = {"pair": p_idx, "ops": {}}
            with TempHome(base, bpath, store_type, size_name) as th:
                for op_name, cmd_args in ops:
                    out1, dt1, cpu1 = cli_call(bpath, th.home, *cmd_args)
                    out2, dt2, cpu2 = cli_call(bpath, th.home, *cmd_args)
                    j1 = json.dumps(json.loads(out1).get("items"), sort_keys=True).encode()
                    j2 = json.dumps(json.loads(out2).get("items"), sort_keys=True).encode()
                    h1 = hashlib.sha256(j1).hexdigest()
                    h2 = hashlib.sha256(j2).hexdigest()
                    check_parity(parity, f"sdk/{store_type}/{size_name}/{op_name}", label, h1)
                    assert h1 == h2, f"repeat mismatch on {op_name}"
                    rec["ops"][op_name] = {
                        "cold_ms": round(dt1, 2),
                        "cold_cpu_ms": round(cpu1, 2),
                        "repeat_ms": round(dt2, 2),
                        "repeat_cpu_ms": round(cpu2, 2),
                        "sha256": h1,
                        "items": len(json.loads(out1).get("items") or []),
                    }
                print(
                    f"  SDK [{label}] pair={p_idx}: "
                    + " ".join(f"{k}={v['cold_ms']:.1f}/{v['repeat_ms']:.1f}ms" for k, v in rec["ops"].items()),
                    flush=True,
                )
            results["runs"][label].append(rec)

    if store_type == "postgres":
        clear_netem()
        proxy = PgCountProxy()
        try:
            for label, bpath in builds:
                results["pg_counters"][label] = {}
                with TempHome(base, bpath, "postgres", size_name, pg_addr="127.0.0.1", pg_port=proxy.port) as th:
                    for op_name, cmd_args in ops:
                        proxy.reset()
                        cli_call(bpath, th.home, *cmd_args)
                        c1 = proxy.snapshot()
                        results["pg_counters"][label][op_name] = c1
                        print(f"  SDK_PG_CNT [{label}] {op_name}: rt={c1['round_trips']} down={c1['s2c_bytes']}B", flush=True)
        finally:
            proxy.close()
    return results


def bench_non_regression(base: Path, builds, pairs: int):
    print(f"\n=== NON-REGRESSION SUITE (sqlite small, pairs={pairs}) ===", flush=True)
    # Only compare main vs full-549 (first and last)
    pair_builds = [builds[0], builds[-1]] if len(builds) > 2 else builds
    results = {"runs": {lbl: [] for lbl, _ in pair_builds}}
    workloads = [
        ("find_name", ["find", ".", "-name", "*.rs"]),
        ("du_s", ["du", "-s", "."]),
        ("ls_lR", ["ls", "-lR", "."]),
        ("tar_null", ["tar", "-cf", "/dev/null", "."]),
    ]
    for p_idx in range(pairs):
        order = pair_builds if p_idx % 2 == 0 else list(reversed(pair_builds))
        for label, bpath in order:
            rec = {"pair": p_idx, "workloads": {}}
            with TempHome(base, bpath, "sqlite", "small") as th:
                ensure_sandbox(bpath, th, 16)
                pid, mnt, _ = mount_ws(bpath, th, "bench", "bench")
                for wname, wcmd in workloads:
                    s0 = proc_stats(pid)
                    _, _, _, wall_ms, t_cpu = run_cmd(wcmd, cwd=mnt, timeout=180)
                    s1 = proc_stats(pid)
                    rec["workloads"][wname] = {
                        "wall_ms": round(wall_ms, 2),
                        "daemon_cpu_ms": round(max(0.0, s1["cpu_ms"] - s0["cpu_ms"]), 2),
                        "tool_cpu_ms": round(t_cpu, 2),
                    }
                s0 = proc_stats(pid)
                _, _, _, wall_ms, t_cpu = run_cmd(
                    ["nsenter", "-m", "-t", str(pid), "--", "git", "-C", "/layerfs/workspaces/bench", "-c", "safe.directory=*", "status", "--short"],
                    timeout=180,
                )
                s1 = proc_stats(pid)
                rec["workloads"]["git_status"] = {
                    "wall_ms": round(wall_ms, 2),
                    "daemon_cpu_ms": round(max(0.0, s1["cpu_ms"] - s0["cpu_ms"]), 2),
                    "tool_cpu_ms": round(t_cpu, 2),
                }
                # 1,000 single files sequential read across the mount (excluding .git)
                files = sorted(
                    str(p) for p in mnt.rglob("*") if p.is_file() and ".git" not in p.parts
                )[:1000]
                s0 = proc_stats(pid)
                t0 = time.perf_counter()
                total_bytes = 0
                for fp in files:
                    total_bytes += len(Path(fp).read_bytes())
                wall_ms = (time.perf_counter() - t0) * 1000.0
                s1 = proc_stats(pid)
                rec["workloads"]["read_1000_files"] = {
                    "wall_ms": round(wall_ms, 2),
                    "daemon_cpu_ms": round(max(0.0, s1["cpu_ms"] - s0["cpu_ms"]), 2),
                    "files": len(files),
                    "bytes": total_bytes,
                }
                cli_call(bpath, th.home, "workspace", "unmount", "sb1:bench")
                print(
                    f"  NONREG [{label}] pair={p_idx}: "
                    + " ".join(f"{k}={v['wall_ms']:.1f}ms" for k, v in rec["workloads"].items()),
                    flush=True,
                )
            results["runs"][label].append(rec)
    return results


def bench_commits(base: Path, builds, rounds: int = 20, pairs: int = 3):
    print(f"\n=== COMMIT LATENCY & CPU (ordinary + 80 nice-19 readers, rounds={rounds}, pairs={pairs}) ===", flush=True)
    pair_builds = [builds[0], builds[-1]] if len(builds) > 2 else builds
    results = {}
    reader_code = (
        "import os, sys, time; root=sys.argv[1]; stop=sys.argv[2]; "
        "paths=[os.path.join(root, 'pkg_000', f'mod_{i:02d}', f'item_{i*32:05d}.rs') for i in range(16)]; "
        "k=0\n"
        "while not os.path.exists(stop):\n"
        "  p=paths[k % len(paths)]; k+=1\n"
        "  try:\n"
        "    os.stat(p)\n"
        "    with open(p,'rb') as f: f.read(256)\n"
        "  except OSError:\n"
        "    pass\n"
    )
    for mode in ("ordinary", "contended_80_nice19"):
        runs = {lbl: [] for lbl, _ in pair_builds}
        for p_idx in range(pairs):
            order = pair_builds if p_idx % 2 == 0 else list(reversed(pair_builds))
            for label, bpath in order:
                with TempHome(base, bpath, "sqlite", "small") as th:
                    ensure_sandbox(bpath, th, 16)
                    pid, mnt, _ = mount_ws(bpath, th, "bench", "bench")
                    stop_file = th.parent / "stop_readers"
                    procs = []
                    if mode == "contended_80_nice19":
                        for _ in range(80):
                            procs.append(
                                subprocess.Popen(
                                    ["nice", "-n", "19", sys.executable, "-c", reader_code, str(mnt), str(stop_file)],
                                    stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                                )
                            )
                        time.sleep(1.0)
                    lats = []
                    s0 = proc_stats(pid)
                    for i in range(rounds):
                        (mnt / "pkg_000" / "mod_00" / "commit_probe.txt").write_text(f"round {i}\n")
                        _, dt_ms, _ = cli_call(bpath, th.home, "workspace", "commit", "sb1:bench", "-m", f"r{i}")
                        lats.append(round(dt_ms, 2))
                    s1 = proc_stats(pid)
                    if procs:
                        stop_file.write_text("stop")
                        for p in procs:
                            p.wait(timeout=15)
                    cli_call(bpath, th.home, "workspace", "unmount", "sb1:bench")
                    rec = {
                        "pair": p_idx,
                        "samples_ms": lats,
                        "median_ms": round(median(lats), 2),
                        "p95_ms": round(p95(lats), 2),
                        "max_ms": round(max(lats), 2),
                        "daemon_cpu_ms": round(max(0.0, s1["cpu_ms"] - s0["cpu_ms"]), 2),
                        "daemon_rss_mb": round(s1["rss_mb"], 2),
                        "daemon_hwm_mb": round(s1["hwm_mb"], 2),
                        "daemon_threads": s1["threads"],
                    }
                    runs[label].append(rec)
                    print(f"  COMMIT [{mode}] [{label}] pair={p_idx}: med={rec['median_ms']}ms p95={rec['p95_ms']}ms max={rec['max_ms']}ms cpu={rec['daemon_cpu_ms']}ms", flush=True)
        summary = {}
        for label, _ in pair_builds:
            pooled = [x for r in runs[label] for x in r["samples_ms"]]
            summary[label] = {
                "runs": runs[label],
                "median_ms": round(median(pooled), 2),
                "p95_ms": round(p95(pooled), 2),
                "max_ms": round(max(pooled), 2),
                "median_of_pair_medians_ms": round(median([r["median_ms"] for r in runs[label]]), 2),
                "median_of_pair_p95_ms": round(median([r["p95_ms"] for r in runs[label]]), 2),
                "median_daemon_cpu_ms": round(median([r["daemon_cpu_ms"] for r in runs[label]]), 2),
                "median_daemon_rss_mb": round(median([r["daemon_rss_mb"] for r in runs[label]]), 2),
                "max_daemon_hwm_mb": round(max([r["daemon_hwm_mb"] for r in runs[label]]), 2),
                "daemon_threads": runs[label][-1]["daemon_threads"],
            }
            s = summary[label]
            print(f"  COMMIT SUMMARY [{mode}] [{label}]: med={s['median_ms']}ms p95={s['p95_ms']}ms max={s['max_ms']}ms cpu={s['median_daemon_cpu_ms']}ms", flush=True)
        results[mode] = summary
    return results


def bench_noise_main_vs_main(base: Path, main_bin: Path, pairs: int = 2):
    print(f"\n=== NOISE CHECK: main vs main (sqlite small, pairs={pairs}) ===", flush=True)
    grep_cmd = [GREP_BIN, "-rn", "--exclude-dir=.git", NEEDLE_RARE, "."]
    arms = {"main_a": [], "main_b": []}
    commit_arms = {"main_a": [], "main_b": []}
    for p_idx in range(pairs):
        order = ("main_a", "main_b") if p_idx % 2 == 0 else ("main_b", "main_a")
        for arm in order:
            with TempHome(base, main_bin, "sqlite", "small") as th:
                ensure_sandbox(bpath=main_bin, th=th, workspaces=16)
                pid, mnt, _ = mount_ws(main_bin, th, "bench", "bench")
                s1 = measure_scan(grep_cmd, mnt, pid, timeout=180)
                s2 = measure_scan(grep_cmd, mnt, pid, timeout=180)
                lats = []
                for i in range(10):
                    (mnt / "pkg_000" / "mod_00" / "noise_probe.txt").write_text(f"noise {i}\n")
                    _, dt_ms, _ = cli_call(main_bin, th.home, "workspace", "commit", "sb1:bench", "-m", f"n{i}")
                    lats.append(round(dt_ms, 2))
                cli_call(main_bin, th.home, "workspace", "unmount", "sb1:bench")
                arms[arm].append({"pair": p_idx, "scan1_cold_ms": s1["wall_ms"], "scan2_lt60_ms": s2["wall_ms"]})
                commit_arms[arm].append({"pair": p_idx, "median_ms": round(median(lats), 2), "p95_ms": round(p95(lats), 2)})
                print(f"  NOISE [{arm}] pair={p_idx}: grep={s1['wall_ms']:.1f}/{s2['wall_ms']:.1f}ms commit_med={median(lats):.1f}ms", flush=True)
    def pct_diff(a, b):
        return round(abs(a - b) / max(1e-6, (a + b) / 2.0) * 100.0, 2)
    a_cold = median([r["scan1_cold_ms"] for r in arms["main_a"]])
    b_cold = median([r["scan1_cold_ms"] for r in arms["main_b"]])
    a_warm = median([r["scan2_lt60_ms"] for r in arms["main_a"]])
    b_warm = median([r["scan2_lt60_ms"] for r in arms["main_b"]])
    a_cmed = median([r["median_ms"] for r in commit_arms["main_a"]])
    b_cmed = median([r["median_ms"] for r in commit_arms["main_b"]])
    return {
        "grep_arms": arms,
        "commit_arms": commit_arms,
        "summary": {
            "grep_cold_ms": [round(a_cold, 2), round(b_cold, 2)],
            "grep_cold_delta_pct": pct_diff(a_cold, b_cold),
            "grep_warm_ms": [round(a_warm, 2), round(b_warm, 2)],
            "grep_warm_delta_pct": pct_diff(a_warm, b_warm),
            "commit_med_ms": [round(a_cmed, 2), round(b_cmed, 2)],
            "commit_med_delta_pct": pct_diff(a_cmed, b_cmed),
        },
    }


def bench_rss_4ws(base: Path, builds):
    print("\n=== 4 CONCURRENT WORKSPACES RSS ===", flush=True)
    pair_builds = [builds[0], builds[-1]] if len(builds) > 2 else builds
    results = {}
    for label, bpath in pair_builds:
        with TempHome(base, bpath, "sqlite", "small") as th:
            ensure_sandbox(bpath, th, 16)
            mounts = []
            pid = None
            for b in ("b1", "b2", "b3", "b4"):
                pid, mp, _ = mount_ws(bpath, th, b, b)
                mounts.append((b, mp))
            before = proc_stats(pid)
            for b, mp in mounts:
                run_cmd([GREP_BIN, "-rn", "--exclude-dir=.git", NEEDLE_RARE, "."], cwd=mp, check=False)
            after = proc_stats(pid)
            for b, _ in mounts:
                cli_call(bpath, th.home, "workspace", "unmount", f"sb1:{b}")
            results[label] = {"before": before, "after": after}
            print(
                f"  RSS4 [{label}]: before={before['rss_mb']:.2f}MB after={after['rss_mb']:.2f}MB "
                f"hwm={after['hwm_mb']:.2f}MB threads={after['threads']}",
                flush=True,
            )
    return results


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--work-dir", default="/var/tmp/lfs549-bench")
    ap.add_argument("--mode", choices=["prepare", "sqlite", "commits", "pg", "pg-small", "pg-large", "all"], required=True)
    ap.add_argument("--main-bin", default="")
    ap.add_argument("--pairs", type=int, default=3)
    ap.add_argument("--pg-large-pairs", type=int, default=1)
    ap.add_argument("--pg-large-timeout", type=int, default=1800)
    ap.add_argument("--out", default="")
    ap.add_argument("builds", nargs="*", metavar="LABEL=LAYERFS")
    args = ap.parse_args()

    if args.mode == "prepare":
        prepare(args)
        return

    builds = parse_builds(args.builds)
    base = Path(args.work_dir)
    out = {
        "builds": {},
        "versions": {},
        "fixtures": {"small_files": 4332, "large_files": 43324},
        "assumptions": {
            "ttl_seconds": 60,
            "decoded_pages_mib": 16,
            "pg_rtt_delay_ms": 10,
            "host_os_page_cache": "not globally dropped across runs; each arm uses fresh mount + fresh daemon process",
        },
    }
    for lbl, p in builds:
        txt, _, _, _, _ = run_cmd([str(p), "--version", "--json"])
        out["versions"][lbl] = json.loads(txt.decode())
        out["builds"][lbl] = out["versions"][lbl].get("commit", lbl)

    if args.mode in ("sqlite", "all"):
        out["mount_sqlite_small"] = bench_mount_search(base, builds, "sqlite", "small", args.pairs, True, 300)
        out["mount_sqlite_large"] = bench_mount_search(base, builds, "sqlite", "large", args.pairs, True, 600)
        out["sdk_sqlite_small"] = bench_sdk(base, builds, "sqlite", "small", args.pairs)
        out["sdk_sqlite_large"] = bench_sdk(base, builds, "sqlite", "large", args.pairs)
        out["non_regression"] = bench_non_regression(base, builds, args.pairs)
        out["commits"] = bench_commits(base, builds, rounds=20, pairs=args.pairs)
        out["noise_main_vs_main"] = bench_noise_main_vs_main(base, builds[0][1], pairs=2)
        out["rss_4ws"] = bench_rss_4ws(base, builds)

    if args.mode == "commits":
        out["non_regression"] = bench_non_regression(base, builds, args.pairs)
        out["commits"] = bench_commits(base, builds, rounds=20, pairs=args.pairs)
        out["noise_main_vs_main"] = bench_noise_main_vs_main(base, builds[0][1], pairs=2)

    if args.mode in ("pg", "pg-small", "all"):
        try:
            ping_out = apply_netem()
            out["pg_netem_ping"] = ping_out
            out["mount_pg_small"] = bench_mount_search(base, builds, "postgres", "small", args.pairs, True, 600)
            # Re-apply netem after proxy counter pass cleared it.
            apply_netem()
            out["sdk_pg_small"] = bench_sdk(base, builds, "postgres", "small", args.pairs)
            apply_netem()
            out["sdk_pg_large"] = bench_sdk(base, builds, "postgres", "large", args.pairs)
            if args.mode in ("pg", "all") and args.pg_large_pairs > 0:
                apply_netem()
                out["mount_pg_large"] = bench_mount_search(base, builds, "postgres", "large", args.pg_large_pairs, False, args.pg_large_timeout)
        finally:
            clear_netem()

    if args.mode == "pg-large":
        try:
            ping_out = apply_netem()
            out["pg_netem_ping"] = ping_out
            out["mount_pg_large"] = bench_mount_search(base, builds, "postgres", "large", args.pg_large_pairs, True, args.pg_large_timeout)
        finally:
            clear_netem()

    if args.out:
        Path(args.out).write_text(json.dumps(out, indent=2) + "\n")
        print(f"\nWROTE {args.out}", flush=True)


if __name__ == "__main__":
    main()
