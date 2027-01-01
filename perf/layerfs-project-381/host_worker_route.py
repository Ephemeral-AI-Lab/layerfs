#!/usr/bin/env python3
"""Mini benchmark for layerfs-project#381: host Workspace calls via host worker (ws.sock).

    python3 perf/layerfs-project-381/host_worker_route.py <main's layerfs> <change's layerfs> [<main Commit> <change Commit>]

Give it two release builds, each with its `layerfs-daemon` in the release folder
layout (`<root>/bin/layerfs` and `<root>/bundle/<platform>/layerfs-daemon`).
Run as a non-root user with `/dev/fuse` and `fusermount3` available (for `--host`
FUSE mounts on Linux) and `LAYERFS_BENCH_TMPDIR` pointing to a real ext4 folder.
Prints the 6-axis table + `#381` probes and writes `result.json` next to itself.
Passing the same build twice prints machine noise and writes nothing.
"""
import concurrent.futures
import contextlib
import hashlib
import json
import os
import platform
import re
import resource
import shutil
import signal
import stat
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from statistics import median

CASE = "host_workspace_calls"
GOAL = "time_ms"
SIZES = {"small": 10, "large": 100}
PAIRS = 3
LIMIT = 180
HERE = Path(__file__).resolve().parent


def run_out(*cmd, env=None, check=True, timeout=60, input=None):
    r = subprocess.run(
        cmd,
        env=env,
        input=input,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        timeout=timeout,
    )
    if check and r.returncode != 0:
        out_s = r.stdout.decode(errors="replace")
        err_s = r.stderr.decode(errors="replace")
        raise RuntimeError(f"cmd {cmd} exit {r.returncode}:\nSTDOUT: {out_s}\nSTDERR: {err_s}")
    return r


def proc_home_pids(home):
    """LayerFS daemon and host-worker processes belonging strictly to `home`."""
    found = {"daemon": [], "worker": []}
    home_str = str(home)
    needle = f"LAYERFS_ROOT={home_str}".encode()
    open_pids = set()
    open_dir = home / "home" / "store" / "t" / "open"
    if open_dir.exists():
        for p in open_dir.iterdir():
            if p.name.isdigit():
                open_pids.add(int(p.name))
    for path in Path("/proc").glob("[0-9]*/cmdline"):
        try:
            pid = int(path.parent.name)
            cmd = path.read_text().replace("\0", " ")
        except OSError:
            continue
        if "layerfs-daemon" in cmd and home_str in cmd:
            found["daemon"].append(pid)
            continue
        if "worker" in cmd and "--host" in cmd:
            if pid in open_pids or home_str in cmd:
                found["worker"].append(pid)
                continue
            with contextlib.suppress(OSError):
                if needle in Path(f"/proc/{pid}/environ").read_bytes().split(b"\0"):
                    found["worker"].append(pid)
    return found


def stop_home(home):
    for sent in (signal.SIGTERM, signal.SIGKILL):
        pids = proc_home_pids(home)
        all_pids = pids["daemon"] + pids["worker"]
        if not all_pids:
            return
        for pid in all_pids:
            with contextlib.suppress(ProcessLookupError):
                os.kill(pid, sent)
        for _ in range(60):
            pids = proc_home_pids(home)
            if not (pids["daemon"] or pids["worker"]):
                return
            time.sleep(0.05)


def sample_procs(home):
    pids = proc_home_pids(home)
    cpu_ms = rss_mb = hwm_mb = write_kb = 0.0
    daemon_threads = worker_threads = 0
    worker_fds = worker_sockets = 0
    for kind in ("daemon", "worker"):
        for pid in pids[kind]:
            try:
                fields = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
                cpu_ms += (int(fields[11]) + int(fields[12])) * 1000.0 / os.sysconf("SC_CLK_TCK")
                status = Path(f"/proc/{pid}/status").read_text()
                rss_mb += int(re.search(r"VmRSS:\s+(\d+)", status)[1]) / 1000.0
                hwm_mb += int(re.search(r"VmHWM:\s+(\d+)", status)[1]) / 1000.0
                th = int(re.search(r"Threads:\s+(\d+)", status)[1])
                if kind == "daemon":
                    daemon_threads += th
                else:
                    worker_threads += th
            except (OSError, TypeError):
                pass
            with contextlib.suppress(OSError):
                io_txt = Path(f"/proc/{pid}/io").read_text()
                m = re.search(r"write_bytes:\s+(\d+)", io_txt)
                if m:
                    write_kb += int(m[1]) / 1000.0
            if kind == "worker":
                with contextlib.suppress(OSError):
                    for fd in Path(f"/proc/{pid}/fd").iterdir():
                        worker_fds += 1
                        with contextlib.suppress(OSError):
                            if os.readlink(fd).startswith("socket:"):
                                worker_sockets += 1
    return {
        "cpu_ms": cpu_ms,
        "rss_mb": rss_mb,
        "hwm_mb": hwm_mb,
        "write_kb": write_kb,
        "threads": daemon_threads + worker_threads,
        "daemon_threads": daemon_threads,
        "worker_threads": worker_threads,
        "worker_fds": worker_fds,
        "worker_sockets": worker_sockets,
        "n_daemon": len(pids["daemon"]),
        "n_worker": len(pids["worker"]),
    }


def store_disk_kb(root):
    store = root / "home" / "store" / "t" / "store.sqlite"
    wal = store.with_name("store.sqlite-wal")
    for _ in range(40):
        if not wal.exists() or wal.stat().st_size == 0:
            break
        time.sleep(0.05)
    return store.stat().st_size / 1000.0 if store.exists() else 0.0


def leases_info(root):
    open_dir = root / "home" / "store" / "t" / "open"
    if not open_dir.exists():
        return []
    out = []
    for p in sorted(open_dir.iterdir()):
        with contextlib.suppress(OSError):
            out.append(f"{p.name}:{p.read_text().strip()}")
    return out


def normalize_status(text):
    data = json.loads(text)
    if isinstance(data, dict):
        for k in (
            "mount_pid", "pid", "daemon_pid", "uptime_ms", "age_ms", "updated_at",
            "mounted_at", "started_at", "session", "mount_id", "generation",
            "workspace_id", "build", "base_layer", "branch_head", "commit",
        ):
            data.pop(k, None)
        if isinstance(data.get("workspace"), dict):
            for k in (
                "mount_pid", "pid", "daemon_pid", "uptime_ms", "age_ms", "updated_at",
                "mounted_at", "started_at", "session", "mount_id", "workspace_id",
            ):
                data["workspace"].pop(k, None)
    return json.dumps(data, sort_keys=True)


def make_home(build, name_prefix="lfs-b381-"):
    root = Path(tempfile.mkdtemp(prefix=name_prefix, dir=os.environ.get("LAYERFS_BENCH_TMPDIR", "/tmp"))).resolve()
    home = root / "home"
    data = root / "data"
    mount = root / "mount"
    home.mkdir(mode=0o700)
    data.mkdir()
    mount.mkdir()
    (data / "hello.txt").write_text("hello world\n")
    env = {**os.environ, "LAYERFS_ROOT": str(root), "LAYERFS_CALLER": "user_bench"}
    run_out(str(build), "home", "init", env=env)
    run_out(str(build), "store", "create", "t", env=env)
    run_out(str(build), "project", "init", "t/p", str(data), env=env)
    run_out(str(build), "branch", "fork", "t/p", "w", "main", env=env)
    return root, mount, env


def measure_calls(build, size):
    root, mount, env = make_home(build)
    mounted = False
    try:
        # Warm Store worker (on gh-381, also hosts ws.sock) and mount Workspace.
        run_out(str(build), "branch", "list", "t/p", env=env)
        run_out(
            str(build), "workspace", "mount", "t/p", "w",
            "--host", "--name", "w", "--path", str(mount), env=env,
        )
        mounted = True
        run_out(str(build), "file", "write", "t/p", "w", "/moved.txt", "--create", "-m", "move", input=b"moved\n", env=env)
        moved_id = json.loads(run_out(str(build), "branch", "get", "t/p", "w", "--json", env=env).stdout.decode())["commit"]
        run_out(str(build), "workspace", "status", "host:w", "--json", "--detail", env=env)
        leases = leases_info(root)
        disk_before = store_disk_kb(root)
        p0 = sample_procs(root)
        c0 = resource.getrusage(resource.RUSAGE_CHILDREN)
        t0 = time.perf_counter()
        last_status = None
        for _ in range(size):
            r = run_out(str(build), "workspace", "status", "host:w", "--json", "--detail", env=env)
            last_status = r.stdout.decode()
        elapsed_ms = (time.perf_counter() - t0) * 1000.0
        c1 = resource.getrusage(resource.RUSAGE_CHILDREN)
        p1 = sample_procs(root)
        disk_after = store_disk_kb(root)
        cli_cpu_ms = ((c1.ru_utime - c0.ru_utime) + (c1.ru_stime - c0.ru_stime)) * 1000.0
        cpu_ms = cli_cpu_ms + (p1["cpu_ms"] - p0["cpu_ms"])
        st_data = json.loads(last_status)
        assert st_data.get("branch_moved") is True, f"expected branch_moved=true, got {st_data}"
        assert st_data.get("branch_head") == moved_id, f"expected branch_head={moved_id}, got {st_data}"
        return {
            "same": normalize_status(last_status),
            "time_ms": elapsed_ms,
            "cpu_ms": cpu_ms,
            "peak_memory_mb": p1["hwm_mb"],
            "idle_memory_mb": p1["rss_mb"],
            "disk_kb": max(0.0, disk_after - disk_before),
            "write_kb": max(0.0, p1["write_kb"] - p0["write_kb"]),
            "threads": p1["threads"],
            "daemon_threads": p1["daemon_threads"],
            "worker_threads": p1["worker_threads"],
            "worker_fds": p1["worker_fds"],
            "worker_sockets": p1["worker_sockets"],
            "leases": len(leases),
            "host_worker_lease": any(x.endswith("host-worker") for x in leases),
            "n_daemon": p1["n_daemon"],
            "n_worker": p1["n_worker"],
        }
    finally:
        try:
            if mounted:
                run_out(str(build), "workspace", "unmount", "host:w", env=env, check=False)
                mounted = False
        finally:
            stop_home(root)
            if not mounted:
                shutil.rmtree(root, ignore_errors=True)


def run_probes(build):
    """Run #381 cold start, op latency, Bug 1, Bug 2, Bug 3, and env precedence probes."""
    root, mount, env = make_home(build, name_prefix="lfs-p381-")
    mounted = False
    out = {}
    try:
        # Cold inline mount (no pre-started host worker).
        t0 = time.perf_counter()
        run_out(
            str(build), "workspace", "mount", "t/p", "w",
            "--host", "--name", "w", "--path", str(mount), env=env,
        )
        mounted = True
        out["cold_mount_ms"] = round((time.perf_counter() - t0) * 1000.0, 1)

        # Bug 1: Order B (mount first, then branch list).
        r_bl_b = run_out(str(build), "branch", "list", "t/p", env=env, check=False)
        out["bug1_order_b_branch_list_rc"] = r_bl_b.returncode
        out["bug1_leases_after_mount_and_list"] = leases_info(root)
        p_idle = sample_procs(root)
        pids_now = proc_home_pids(root)
        tcp_states = []
        unix_count = tcp_count = 0
        if pids_now["worker"]:
            wpid = pids_now["worker"][0]
            inodes = set()
            for fd in Path(f"/proc/{wpid}/fd").iterdir():
                with contextlib.suppress(OSError):
                    tgt = os.readlink(fd)
                    if tgt.startswith("socket:["):
                        inodes.add(tgt[8:-1])
            for proto, path in (("unix", f"/proc/{wpid}/net/unix"), ("tcp", f"/proc/{wpid}/net/tcp"), ("tcp6", f"/proc/{wpid}/net/tcp6")):
                with contextlib.suppress(OSError):
                    for line in Path(path).read_text().splitlines()[1:]:
                        cols = line.split()
                        ino = cols[6] if proto == "unix" else cols[9]
                        if ino in inodes:
                            if proto == "unix":
                                unix_count += 1
                            else:
                                tcp_count += 1
                                tcp_states.append(f"{proto}:st={cols[3]}")
        out["worker_socket_breakdown"] = {"unix": unix_count, "tcp": tcp_count, "tcp_states": tcp_states}
        out["procs_after_mount_and_list"] = {
            "n_daemon": p_idle["n_daemon"],
            "n_worker": p_idle["n_worker"],
            "daemon_threads": p_idle["daemon_threads"],
            "worker_threads": p_idle["worker_threads"],
            "worker_fds": p_idle["worker_fds"],
            "worker_sockets": p_idle["worker_sockets"],
        }

        # Warm latency table: status, exec /bin/true, commit, re-mount.
        def med_ms(fn, n=5):
            times = []
            for _ in range(n):
                s = time.perf_counter()
                fn()
                times.append((time.perf_counter() - s) * 1000.0)
            return round(median(times), 1)

        out["warm_status_ms"] = med_ms(
            lambda: run_out(str(build), "workspace", "status", "host:w", env=env)
        )
        out["warm_exec_ms"] = med_ms(
            lambda: run_out(str(build), "workspace", "exec", "host:w", "--", "/bin/true", env=env)
        )
        (mount / "hello.txt").write_text("hello world\n")
        out["warm_commit_ms"] = med_ms(
            lambda: run_out(str(build), "workspace", "commit", "host:w", "-m", "m", env=env)
        )
        remount_times = []
        for _ in range(5):
            run_out(str(build), "workspace", "unmount", "host:w", env=env)
            mounted = False
            s = time.perf_counter()
            run_out(
                str(build), "workspace", "mount", "t/p", "w",
                "--host", "--name", "w", "--path", str(mount), env=env,
            )
            mounted = True
            remount_times.append((time.perf_counter() - s) * 1000.0)
        out["warm_remount_ms"] = round(median(remount_times), 1)

        # Bug 1: Order A (branch list first, then mount, then branch list).
        run_out(str(build), "workspace", "unmount", "host:w", env=env)
        mounted = False
        r_a1 = run_out(str(build), "branch", "list", "t/p", env=env, check=False)
        r_a2 = run_out(
            str(build), "workspace", "mount", "t/p", "w",
            "--host", "--name", "w", "--path", str(mount), env=env, check=False,
        )
        mounted = r_a2.returncode == 0
        r_a3 = run_out(str(build), "branch", "list", "t/p", env=env, check=False)
        out["bug1_order_a_rcs"] = [r_a1.returncode, r_a2.returncode, r_a3.returncode]
        # Finding #1 probe: status --detail on moved Branch + commit --expected on SQLite
        head_before = run_out(str(build), "branch", "get", "t/p", "w", "--json", env=env).stdout.decode()
        head_id = json.loads(head_before)["commit"]
        run_out(str(build), "file", "write", "t/p", "w", "/probe-moved.txt", "--create", "-m", "move", input=b"x\n", env=env)
        moved_id = json.loads(run_out(str(build), "branch", "get", "t/p", "w", "--json", env=env).stdout.decode())["commit"]
        st_moved = json.loads(run_out(str(build), "workspace", "status", "host:w", "--json", "--detail", env=env).stdout.decode())
        out["finding1_status_moved"] = {
            "branch_moved": st_moved.get("branch_moved"),
            "branch_head_matches": st_moved.get("branch_head") == moved_id,
        }
        (mount / "exp.txt").write_text("exp\n")
        r_exp = run_out(str(build), "workspace", "commit", "host:w", "-m", "exp", "--expected", moved_id, env=env, check=False)
        out["finding1_commit_expected_rc"] = r_exp.returncode
        out["finding1_commit_expected_err"] = r_exp.stderr.decode(errors="replace").strip()[:200]
        assert head_id != moved_id
        # Warm 12-char prefix --expected probe (exercises service::read on Route::Host)
        head_after = json.loads(run_out(str(build), "branch", "get", "t/p", "w", "--json", env=env).stdout.decode())["commit"]
        (mount / "exp2.txt").write_text("exp2\n")
        r_exp_pfx = run_out(str(build), "workspace", "commit", "host:w", "-m", "exp2", "--expected", head_after[:12], env=env, check=False)
        out["finding1_commit_expected_prefix_rc"] = r_exp_pfx.returncode
        out["finding1_commit_expected_prefix_err"] = r_exp_pfx.stderr.decode(errors="replace").strip()[:200]

        # Bug 2a: 1.0 MiB stdout + 0.6 MiB stderr -> exit 3, exact byte counts & digests.
        big_cmd = (
            f"{sys.executable} -c \"import sys; sys.stdout.write('a'*(1024*1024)); "
            f"sys.stderr.write('b'*(600*1024)); sys.exit(3)\""
        )
        r_big = run_out(
            str(build), "workspace", "exec", "host:w", "--", big_cmd,
            env=env, check=False, timeout=30,
        )
        out["bug2_1_6mb"] = {
            "rc": r_big.returncode,
            "stdout_bytes": len(r_big.stdout),
            "stderr_bytes": len(r_big.stderr),
            "stdout_sha256": hashlib.sha256(r_big.stdout).hexdigest(),
            "stderr_sha256": hashlib.sha256(r_big.stderr).hexdigest(),
        }

        # Bug 2b: 4 MiB stdout -> exit 3, spilled tail + notice.
        spill_cmd = f"{sys.executable} -c \"import sys; sys.stdout.write('x'*(4*1024*1024)); sys.exit(3)\""
        r_spill = run_out(
            str(build), "workspace", "exec", "host:w", "--", spill_cmd,
            env=env, check=False, timeout=30,
        )
        out["bug2_4mb"] = {
            "rc": r_spill.returncode,
            "stdout_bytes": len(r_spill.stdout),
            "stderr_bytes": len(r_spill.stderr),
            "stderr_has_spill": b"spill" in r_spill.stderr.lower() or b"saved" in r_spill.stderr.lower() or b"last" in r_spill.stderr.lower(),
            "stdout_sha256": hashlib.sha256(r_spill.stdout).hexdigest(),
        }

        # Bug 3: 12 and 20 parallel `sleep 2`, plus `branch list` latency during exec.
        for n in (12, 20):
            t0 = time.perf_counter()
            with concurrent.futures.ThreadPoolExecutor(max_workers=n + 1) as pool:
                futs = [
                    pool.submit(
                        run_out, str(build), "workspace", "exec", "host:w", "--",
                        "sleep 2", env=env, check=False, timeout=30,
                    )
                    for _ in range(n)
                ]
                time.sleep(0.5)
                b0 = time.perf_counter()
                r_bl = run_out(str(build), "branch", "list", "t/p", env=env, check=False, timeout=30)
                bl_ms = round((time.perf_counter() - b0) * 1000.0, 1)
                rcs = [f.result().returncode for f in futs]
            wall_s = round(time.perf_counter() - t0, 2)
            out[f"bug3_parallel_{n}"] = {
                "wall_s": wall_s,
                "all_rc_0": all(rc == 0 for rc in rcs),
                "rcs": sorted(set(rcs)),
                "branch_list_rc": r_bl.returncode,
                "branch_list_ms": bl_ms,
            }

        # Caller env forwarding and explicit --env override precedence.
        fakebin = root / "fakebin"
        overridebin = root / "overridebin"
        fakebin.mkdir()
        overridebin.mkdir()
        for folder, word in ((fakebin, "from-caller"), (overridebin, "from-override")):
            tool = folder / "lfs-env-probe"
            tool.write_text(f"#!/bin/sh\necho {word}\n")
            tool.chmod(stat.S_IRWXU | stat.S_IRGRP | stat.S_IXGRP | stat.S_IROTH | stat.S_IXOTH)
        env_caller = {**env, "PATH": f"{fakebin}:{env.get('PATH', '/usr/bin:/bin')}"}
        r_fwd = run_out(
            str(build), "workspace", "exec", "host:w", "--", "lfs-env-probe",
            env=env_caller, check=False,
        )
        r_ovr = run_out(
            str(build), "workspace", "exec", "host:w",
            "--env", f"PATH={overridebin}:/usr/bin:/bin",
            "--", "lfs-env-probe",
            env=env_caller, check=False,
        )
        out["env_forwarding"] = {
            "caller_rc": r_fwd.returncode,
            "caller_out": r_fwd.stdout.decode().strip(),
            "override_rc": r_ovr.returncode,
            "override_out": r_ovr.stdout.decode().strip(),
        }
        return out
    finally:
        try:
            if mounted:
                run_out(str(build), "workspace", "unmount", "host:w", env=env, check=False)
                mounted = False
        finally:
            stop_home(root)
            if not mounted:
                shutil.rmtree(root, ignore_errors=True)


def cell(key, main_v, chg_v):
    if isinstance(main_v, (int, float)) and main_v:
        pct = f" ({(chg_v - main_v) / main_v * 100:+.0f}%)"
    else:
        pct = ""
    text = f"{main_v:,} -> {chg_v:,}{pct}"
    return f"**{text}**" if key == GOAL else text


def print_table(head, rows):
    print("| " + " | ".join(head) + " |\n| --- |" + " ---: |" * (len(head) - 1))
    for row in rows:
        print("| " + " | ".join(row) + " |")
    print()


def main(words):
    if len(words) not in (2, 4):
        sys.exit(__doc__)
    builds = [Path(b).resolve() for b in words[:2]]
    load = os.getloadavg()[0]
    cpus = os.cpu_count() or 1
    busy = load > cpus / 2
    began = time.monotonic()
    result = {}
    metrics = [
        "time_ms", "cpu_ms", "peak_memory_mb", "idle_memory_mb",
        "disk_kb", "write_kb", "threads", "daemon_threads", "worker_threads",
        "worker_sockets", "leases",
    ]
    for name, size in SIZES.items():
        runs = [[], []]
        for pair in range(PAIRS):
            for arm in (0, 1) if pair % 2 == 0 else (1, 0):
                if time.monotonic() - began > LIMIT:
                    sys.exit(f"stopped: over {LIMIT} seconds")
                sample = measure_calls(builds[arm], size)
                runs[arm].append(sample)
                if sample["same"] != runs[0][0]["same"]:
                    sys.exit(
                        f"stopped: {name} returned different status JSON:\n"
                        f"  {runs[0][0]['same']}\n  {sample['same']}"
                    )
        pairs = {k: [[round(a[k], 1) + 0.0, round(b[k], 1) + 0.0] for a, b in zip(*runs)] for k in metrics}
        result[name] = {
            "calls": size,
            **{k: [median(p[arm] for p in pairs[k]) for arm in (0, 1)] for k in metrics},
            "pairs": pairs,
            "n_daemon": [runs[0][0]["n_daemon"], runs[1][0]["n_daemon"]],
            "n_worker": [runs[0][0]["n_worker"], runs[1][0]["n_worker"]],
            "host_worker_lease": [runs[0][0]["host_worker_lease"], runs[1][0]["host_worker_lease"]],
        }

    labels = {
        "time_ms": "Time, ms",
        "cpu_ms": "CPU, ms",
        "peak_memory_mb": "Peak RSS, MB",
        "idle_memory_mb": "Idle RSS, MB",
        "disk_kb": "Store added, KB",
        "write_kb": "Proc write, KB",
        "threads": "Threads (D+W)",
        "daemon_threads": "D thr",
        "worker_threads": "W thr",
        "worker_sockets": "W sock",
        "leases": "Leases",
    }
    print(f"Environment: loadavg1={load:.2f}, cpus={cpus}, busy={busy}")
    print_table(
        [CASE] + [labels[k] for k in metrics],
        [[f"{name}: {SIZES[name]}"] + [cell(k, *result[name][k]) for k in metrics] for name in ("small", "large")],
    )
    print("Process counts (n_daemon, n_worker, host_worker_lease):",
          {name: (result[name]["n_daemon"], result[name]["n_worker"], result[name]["host_worker_lease"]) for name in ("small", "large")})
    probes = [run_probes(builds[0]), run_probes(builds[1])]
    print("=== PROBES (main vs change) ===")
    print(json.dumps({"main": probes[0], "change": probes[1]}, indent=2))
    print(f"\nSame normalized status JSON on both builds. Took {time.monotonic() - began:.1f} s.")
    if busy:
        print(f"The machine was busy (loadavg1={load:.2f} > {cpus / 2:.1f}): note this in the PR.")
    if builds[0] == builds[1]:
        print("Same build twice: noise check only. result.json not written.")
        return

    path = HERE / "result.json"
    whole = json.loads(path.read_text()) if path.exists() else {"cases": {}}
    versions = [json.loads(run_out(str(b), "--version", "--json").stdout)["commit"] for b in builds]
    whole["main"], whole["change"] = words[2:] or versions
    whole["cases"][CASE] = {
        "goal": GOAL,
        "env": {
            "os": platform.platform(terse=True),
            "cpu": f"{platform.machine()}, {cpus} cores",
            "loadavg1": round(load, 2),
            "store": "sqlite",
            "mount": "fuse",
            "warnings": [f"machine loadavg1={load:.2f} > {cpus / 2:.1f}"] if busy else [],
        },
        **result,
    }
    whole["probes"] = {"main": probes[0], "change": probes[1]}
    path.write_text(json.dumps(whole, indent=2) + "\n")


if __name__ == "__main__":
    main(sys.argv[1:])
