#!/usr/bin/env python3
"""Mini benchmark for layerfs-project#546: workspace exec, status, commit, mount
and unmount ask once and only their own Workspace, with O(1) ID discovery,
single-pass zero-parse mount inventory, zero unused Mount StoreService opens,
and clean-idle status skipping list_changed.

    python3 perf/layerfs-project-546/workspace_once.py <main's layerfs> <the change's layerfs> [<main's Commit> <the change's Commit>]

Give it two release builds, each with its layerfs-daemon and
layerfs-sandbox-helper beside it (and sandbox-image.tar in the bundle folder).
It uses a throwaway LAYERFS_ROOT under /var/tmp, runs three alternating pairs,
checks output equivalence, prints the table, and writes result.json next to
itself. With the same build twice it prints the machine noise and writes nothing.
"""
import contextlib, json, os, platform, re, resource, shutil, signal, subprocess, sys, tempfile, time
from pathlib import Path
from statistics import median

# ---- THE CASE -------------------------------------------------------------
CASE = "workspace_once"
GOAL = "time_ms"
SIZES = {"opposite": 1, "small": 16, "large": 160}
ITEM = "workspace"

PAIRS = 3
LIMIT = 300
HERE = Path(__file__).resolve().parent
MAC = sys.platform == "darwin"


def run_cli(build, home, *words, trace_file=None):
    env = {
        **os.environ,
        "LAYERFS_ROOT": str(home),
        "HOME": str(home.parent),
        "LAYERFS_CALLER": "user_bench",
    }
    if trace_file is not None:
        env["LAYERFS_TRACE"] = str(trace_file)
        env["LAYERFS_TRACE_STEP"] = "1"
    t0 = time.perf_counter()
    ru0 = resource.getrusage(resource.RUSAGE_CHILDREN)
    p = subprocess.run(
        [str(build), *words],
        env=env,
        capture_output=True,
        text=True,
        timeout=LIMIT,
    )
    dt_ms = (time.perf_counter() - t0) * 1000.0
    ru1 = resource.getrusage(resource.RUSAGE_CHILDREN)
    cpu_ms = ((ru1.ru_utime - ru0.ru_utime) + (ru1.ru_stime - ru0.ru_stime)) * 1000.0
    if p.returncode != 0:
        raise RuntimeError(f"{build} {words} failed ({p.returncode}): {p.stderr}")
    return p.stdout, dt_ms, cpu_ms


def find_daemon_pid(home):
    for p in (home / "home").glob("sandbox/*/daemon/*/record.json"):
        try:
            data = json.loads(p.read_text())
            pid = (data.get("process") or {}).get("pid") or data.get("pid")
            if pid and Path(f"/proc/{pid}/status").exists():
                return int(pid)
        except Exception:
            pass
    return None


def proc_stats(pid):
    if not pid or MAC:
        return {"cpu_ms": 0.0, "rss_mb": 0.0, "hwm_mb": 0.0, "threads": 0, "write_kb": 0.0}
    out = {"cpu_ms": 0.0, "rss_mb": 0.0, "hwm_mb": 0.0, "threads": 0, "write_kb": 0.0}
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
        out["cpu_ms"] = (int(fields[11]) + int(fields[12])) * 1000.0 / os.sysconf("SC_CLK_TCK")
    except Exception:
        pass
    return out


def store_kb(home):
    store = home / "home" / "store" / "s1" / "store.sqlite"
    return store.stat().st_size / 1000.0 if store.exists() else 0.0


def normalize_status(raw):
    d = json.loads(raw)
    return {
        "changes": d.get("changes"),
        "partial": d.get("partial"),
        "branch_moved": d.get("branch_moved"),
        "state": d.get("state"),
        "branch": d.get("branch"),
        "activity": d.get("activity"),
        "pending_merge": d.get("pending_merge"),
        "writeback": d.get("writeback"),
        "has_branch_head": isinstance(d.get("branch_head"), str) and len(d.get("branch_head")) == 66,
    }


def parse_trace_us(trace_file):
    totals = {}
    if not trace_file.exists():
        return totals
    for line in trace_file.read_text().splitlines():
        try:
            ev = json.loads(line)
        except Exception:
            continue
        if ev.get("event") == "step":
            key = f"{ev['op']}.{ev['step']}"
            totals[key] = totals.get(key, 0) + int(ev.get("us", 0))
    return totals


def measure(build, size):
    base = Path("/var/tmp/lfs546-minibench")
    base.mkdir(parents=True, exist_ok=True)
    os.chmod(base, 0o755)
    root = Path(tempfile.mkdtemp(prefix="run-", dir=str(base)))
    os.chmod(root, 0o755)
    home = root / "root"
    home.mkdir()
    os.chmod(home, 0o755)
    data = root / "data"
    data.mkdir()
    (data / "hello.txt").write_text("hello layerfs\n")
    trace_file = root / "trace.jsonl"
    try:
        run_cli(build, home, "home", "init")
        run_cli(build, home, "machine", "start", "linux-host")
        run_cli(build, home, "store", "create", "s1", "--machine", "linux-host")
        run_cli(build, home, "project", "init", "s1/p1", str(data))
        run_cli(build, home, "branch", "fork", "s1/p1", "dev", "main")
        run_cli(build, home, "sandbox", "create", "sb1", "--machine", "linux-host", "--workspaces", str(max(200, size + 16)))

        # Mount `size - 1` sibling Workspaces (setup, not measured individually)
        for i in range(1, size):
            run_cli(build, home, "workspace", "mount", "s1/p1", "dev", "--sandbox", "sb1", "--name", f"w{i}")

        dpid = find_daemon_pid(home)
        d0 = proc_stats(dpid)
        disk0 = store_kb(home)

        # Measured step: mount Nth, status (by ID), exec (by ID), commit (clean), unmount (by ID)
        out_m, mount_ms, mount_cpu = run_cli(
            build, home, "workspace", "mount", "s1/p1", "dev",
            "--sandbox", "sb1", "--name", f"w{size}", "--detail", "--json",
            trace_file=trace_file,
        )
        ws_id = json.loads(out_m)["id"]
        out_s, status_ms, status_cpu = run_cli(
            build, home, "workspace", "status", f"sb1:{ws_id}", "--detail", "--json",
            trace_file=trace_file,
        )
        out_e, exec_ms, exec_cpu = run_cli(
            build, home, "workspace", "exec", f"sb1:{ws_id}", "echo ok",
            trace_file=trace_file,
        )
        out_c, commit_ms, commit_cpu = run_cli(
            build, home, "workspace", "commit", f"sb1:{ws_id}", "-m", "bench", "--detail", "--json",
            trace_file=trace_file,
        )
        _, unmount_ms, unmount_cpu = run_cli(
            build, home, "workspace", "unmount", f"sb1:{ws_id}",
            trace_file=trace_file,
        )

        d1 = proc_stats(dpid)
        disk1 = store_kb(home)
        steps_us = parse_trace_us(trace_file)

        total_ms = mount_ms + status_ms + exec_ms + commit_ms + unmount_ms
        client_cpu = mount_cpu + status_cpu + exec_cpu + commit_cpu + unmount_cpu
        daemon_cpu = max(0.0, d1["cpu_ms"] - d0["cpu_ms"])
        cm_obj = json.loads(out_c)
        same = {
            "status": normalize_status(out_s),
            "exec": out_e.strip(),
            "commit_unchanged": cm_obj.get("unchanged"),
            "commit_outcome": cm_obj.get("outcome"),
        }
        return {
            "same": same,
            "time_ms": round(total_ms, 2),
            "cpu_ms": round(client_cpu + daemon_cpu, 2),
            "peak_memory_mb": round(d1["hwm_mb"], 2),
            "idle_memory_mb": round(d1["rss_mb"], 2),
            "disk_kb": round(max(0.0, disk1 - disk0), 2),
            "threads": d1["threads"],
            "ops_ms": {
                "mount": round(mount_ms, 2),
                "status": round(status_ms, 2),
                "exec": round(exec_ms, 2),
                "commit": round(commit_ms, 2),
                "unmount": round(unmount_ms, 2),
            },
            "counts": {
                "by_name_us": (
                    steps_us.get("workspace.status.by_name", 0)
                    + steps_us.get("workspace.exec.by_name", 0)
                    + steps_us.get("workspace.commit.by_name", 0)
                    + steps_us.get("workspace.unmount.by_name", 0)
                ),
                "exec_registry_us": steps_us.get("workspace.exec.registry", 0),
                "close_stores_us": steps_us.get("close.stores", 0),
                "daemon_write_kb": round(max(0.0, d1["write_kb"] - d0["write_kb"]), 2),
            },
        }
    finally:
        with contextlib.suppress(Exception):
            run_cli(build, home, "sandbox", "remove", "sb1", "--force")
        with contextlib.suppress(Exception):
            run_cli(build, home, "machine", "stop", "linux-host")
        shutil.rmtree(root, ignore_errors=True)


def run_all(main_bin, change_bin, main_commit, change_commit):
    noise = Path(main_bin).resolve() == Path(change_bin).resolve()
    env_info = {
        "os": f"{platform.system()} {platform.release()}",
        "cpu": f"{platform.machine()}, {os.cpu_count()} cores",
        "store": "sqlite",
        "warnings": [],
    }
    case_out = {"goal": GOAL, "env": env_info}
    for label, size in SIZES.items():
        pair_results = []
        for idx in range(PAIRS):
            order = (0, 1) if idx % 2 == 0 else (1, 0)
            arms = [None, None]
            for arm_idx in order:
                b = main_bin if arm_idx == 0 else change_bin
                arms[arm_idx] = measure(b, size)
            if arms[0]["same"] != arms[1]["same"]:
                raise SystemExit(f"OUTPUT MISMATCH at {label} ({size}):\n  main={arms[0]['same']}\n  change={arms[1]['same']}")
            pair_results.append((arms[0], arms[1]))

        entry = {f"{ITEM}s": size, "pairs": {}}
        for key in ("time_ms", "cpu_ms", "peak_memory_mb", "idle_memory_mb", "disk_kb", "threads"):
            vals = [[p[0][key], p[1][key]] for p in pair_results]
            entry["pairs"][key] = vals
            entry[key] = [round(median(v[0] for v in vals), 2), round(median(v[1] for v in vals), 2)]
        entry["ops_ms"] = {
            op: [
                round(median(p[0]["ops_ms"][op] for p in pair_results), 2),
                round(median(p[1]["ops_ms"][op] for p in pair_results), 2),
            ]
            for op in ("mount", "status", "exec", "commit", "unmount")
        }
        entry["counts"] = {
            k: [pair_results[0][0]["counts"][k], pair_results[0][1]["counts"][k]]
            for k in pair_results[0][0]["counts"]
        }
        case_out[label] = entry

    print(f"\n=== {CASE} ({'NOISE' if noise else 'COMPARE'}) ===")
    print(f"{'size':<10} {'N':>4} {'time_ms (main->chg)':>24} {'speedup':>8} {'cpu_ms':>20} {'peak_mb':>18} {'by_name_us':>18} {'reg_us':>16}")
    for label in ("opposite", "small", "large"):
        e = case_out[label]
        t0, t1 = e["time_ms"]
        c0, c1 = e["cpu_ms"]
        m0, m1 = e["peak_memory_mb"]
        bn0, bn1 = e["counts"]["by_name_us"]
        rg0, rg1 = e["counts"]["exec_registry_us"]
        print(f"{label:<10} {e['workspaces']:>4} {t0:9.2f} -> {t1:9.2f} {t0/t1:7.2f}x {c0:7.1f} -> {c1:7.1f} {m0:6.1f} -> {m1:6.1f} {bn0:7d} -> {bn1:5d} {rg0:6d} -> {rg1:5d}")

    if not noise:
        result_path = HERE / "result.json"
        doc = json.loads(result_path.read_text()) if result_path.exists() else {}
        doc["main"] = main_commit
        doc["change"] = change_commit
        doc.setdefault("cases", {}).setdefault(CASE, {})["fuse"] = case_out
        result_path.write_text(json.dumps(doc, indent=2) + "\n")
        print(f"\nWrote {result_path}")


if __name__ == "__main__":
    if len(sys.argv) < 3:
        raise SystemExit(f"usage: {sys.argv[0]} <main_layerfs> <change_layerfs> [<main_commit> <change_commit>]")
    run_all(
        sys.argv[1],
        sys.argv[2],
        sys.argv[3] if len(sys.argv) > 3 else "main",
        sys.argv[4] if len(sys.argv) > 4 else "change",
    )
