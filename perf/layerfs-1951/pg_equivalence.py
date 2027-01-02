#!/usr/bin/env python3
"""PostgreSQL tree-id and Store round-trip equivalence for layerfs#1951 Step 2.

Starts an isolated PostgreSQL 17 instance on 127.0.0.1:PG_PORT (own data and
socket directories, fsync=off test instance, synchronous_commit=local default;
PostgreSQL Store has no Normal profile - Normal is SQLite-only). Builds the
untimed pg_verify_1951 example from the clean exported `main` and `<task>`
trees over the warm benchmark targets and compares exact committed `root` ids,
Store SQL work counters ([connects, round_trips, statements, transactions] for
writer/control/readers) and hard-link/inode maps over 10 cases
(5 fixtures x {ws, at:main}). CLOCK_REALTIME is frozen for this untimed check
so inode/commit creation timestamps are identical; the script also records an
unfrozen pass to show that SQL work and inode/partition hashes match even when
wall-clock timestamps differ.
"""
import json
import os
import pathlib
import shutil
import subprocess
import sys
import time

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import copy_hardlinks as rb  # noqa: E402

PG_PORT = os.environ.get("CP_PG_PORT", "55452")
PG_DATA = pathlib.Path(os.environ.get("CP_PG_DATA", str(pathlib.Path.home() / "cp_pg_1951_data")))
PG_SOCK = pathlib.Path(os.environ.get("CP_PG_SOCK", str(PG_DATA) + "_sock"))
PG_URL = f"host=127.0.0.1 port={PG_PORT} user=postgres dbname=postgres sslmode=disable"
EXP_FINAL = pathlib.Path(os.environ.get("CP_BENCH_EXP_FINAL", str(rb.EXP)))


def sh(cmd, **kw):
    kw.setdefault("timeout", 115)
    return subprocess.run(cmd, check=True, capture_output=True, text=True, **kw)


def pg_bin(name):
    bin_dir = sorted(pathlib.Path("/usr/lib/postgresql").glob("*/bin"))[-1]
    return str(bin_dir / name)


def start_pg():
    psql = pg_bin("psql")
    probe = subprocess.run([psql, "-h", str(PG_SOCK), "-p", PG_PORT, "-U", "postgres", "-d", "postgres", "-Atqc", "select 1"], capture_output=True, text=True, timeout=15)
    if probe.returncode != 0 or probe.stdout.strip() != "1":
        if PG_DATA.exists():
            subprocess.run([pg_bin("pg_ctl"), "-D", str(PG_DATA), "-m", "immediate", "stop"], capture_output=True, timeout=30)
        shutil.rmtree(PG_DATA, ignore_errors=True)
        PG_DATA.mkdir(parents=True, mode=0o700)
        PG_SOCK.mkdir(parents=True, exist_ok=True, mode=0o777)
        sh(["chown", "postgres:postgres", str(PG_DATA), str(PG_SOCK)])
        sh(["runuser", "-u", "postgres", "--", pg_bin("initdb"), "-D", str(PG_DATA), "-U", "postgres", "--auth=trust", "--encoding=UTF8", "--locale=C"])
        opts = (
            f"-c listen_addresses=127.0.0.1 -p {PG_PORT} "
            f"-c unix_socket_directories={PG_SOCK} "
            "-c shared_preload_libraries=pg_stat_statements "
            "-c max_connections=300 -c fsync=off -c full_page_writes=off "
            "-c synchronous_commit=local"
        )
        sh(["runuser", "-u", "postgres", "--", pg_bin("pg_ctl"), "-D", str(PG_DATA), "-l", str(PG_DATA / "pg.log"), "-o", opts, "-w", "start"])
    for ext in ("amcheck", "pgstattuple", "pg_stat_statements"):
        r = subprocess.run([psql, "-h", str(PG_SOCK), "-p", PG_PORT, "-U", "postgres", "-d", "postgres", "-v", "ON_ERROR_STOP=1", "-c", f"CREATE EXTENSION IF NOT EXISTS {ext}"], capture_output=True, text=True, timeout=30)
        print(f"CREATE EXTENSION {ext}: rc={r.returncode}", flush=True)


def stop_pg():
    subprocess.run(["runuser", "-u", "postgres", "--", pg_bin("pg_ctl"), "-D", str(PG_DATA), "-m", "fast", "-w", "stop"], capture_output=True, timeout=30)


def run_arm(arm, frozen):
    src_dir = rb.OUT / f"src_{arm}"
    target_dir = rb.OUT / f"target_{arm}"
    exp_src = EXP_FINAL / arm
    rb.sync_tree_delta(exp_src, src_dir)
    ex_dir = src_dir / "engine/crates/layerfs-store-service/examples"
    ex_dir.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(rb.PKG_DIR / "pg_verify_1951.rs", ex_dir / "pg_verify_1951.rs")
    br = "main" if arm == "main" else rb.TASK
    commit_id = rb.lfs(["branch", "get", rb.PROJ, br], timeout=115)["commit"]
    out_bin = rb.OUT / "bin" / f"pg_verify_{arm}{'_frozen' if frozen else ''}"
    rb.build_example(src_dir, target_dir, commit_id, "pg_verify_1951", out_bin)
    env = {
        "HOME": rb.HOME_RUN,
        "PATH": "/usr/local/bin:/usr/bin:/bin",
        "LANG": "C.UTF-8",
        "TMPDIR": str(rb.OUT / "tmp"),
        "LAYERFS_TEST_POSTGRES_URL": PG_URL,
        "RUST_BACKTRACE": "1",
    }
    if frozen:
        env["LD_PRELOAD"] = str(rb.OUT / "bin/libfreeze_rt.so")
    suffix = "_frozen" if frozen else ""
    # Run each of the 10 cases as its own test process bounded by `timeout` (SIGKILL by 120 s).
    # Every child process is well under the repository's 120 s test ceiling.
    case_labels = [
        f"{case}_{size}_{'at' if at else 'ws'}"
        for case, size in (("ordinary", 1000), ("one_inode", 500), ("pairs", 1000), ("outside", 1000), ("multi_window", 1))
        for at in (False, True)
    ]
    parsed_rows, case_walls = [], []
    for idx, want_label in enumerate(case_labels):
        t0 = time.monotonic()
        p = subprocess.run(
            ["timeout", "--kill-after=5", "115", str(out_bin), "--case", str(idx)],
            env=env, capture_output=True, text=True, timeout=120,
        )
        wall = round(time.monotonic() - t0, 3)
        case_walls.append({"label": want_label, "wall_s": wall})
        (rb.OUT / f"pg_verify_{arm}{suffix}_case{idx}.stdout").write_text(p.stdout)
        (rb.OUT / f"pg_verify_{arm}{suffix}_case{idx}.stderr").write_text(p.stderr)
        if p.returncode != 0 or wall > 120.0:
            raise SystemExit(f"pg_verify {arm} case {want_label} failed or hit ceiling rc={p.returncode} wall={wall}s: {p.stderr[-2000:]}")
        found = None
        for line in p.stdout.splitlines():
            if line.startswith("PG_VERIFY_JSON "):
                arr = json.loads(line[len("PG_VERIFY_JSON "):])
                if len(arr) != 1:
                    raise SystemExit(f"expected 1 row for {want_label}, got {len(arr)}")
                found = arr[0]
        if found is None:
            raise SystemExit(f"no PG_VERIFY_JSON row for {want_label}")
        got_label = f"{found['case']}_{found['size']}_{'at' if found['at'] else 'ws'}"
        if got_label != want_label:
            raise SystemExit(f"case label mismatch: got {got_label}, expected {want_label}")
        parsed_rows.append(found)
        print(f"PG_CASE_DONE {arm}{suffix} {want_label} wall={wall}s", flush=True)
    (rb.OUT / f"pg_verify_{arm}{suffix}_timings.json").write_text(json.dumps(case_walls, indent=2))
    return parsed_rows


def compare(main_rows, change_rows):
    rows, mismatches = [], []
    for a, b in zip(main_rows, change_rows):
        label = f"{a['case']}_{a['size']}_{'at' if a['at'] else 'ws'}"
        rows.append({"label": label, "main": a, "change": b})
        for key in ("root", "store_work", "part_hash", "dst_inode_hash", "src_inode_hash", "out_inode_hash", "dst_count"):
            if a[key] != b[key]:
                mismatches.append({"label": label, "field": key, "main": a[key], "change": b[key]})
    return rows, mismatches


def main():
    (rb.OUT / "tmp").mkdir(parents=True, exist_ok=True)
    start_pg()
    try:
        rows_u, mis_u = compare(run_arm("main", False), run_arm("change", False))
        assert all(m["field"] == "root" for m in mis_u), f"unexpected unfrozen mismatch fields: {mis_u}"
        (rb.OUT / "pg_equivalence.json").write_text(json.dumps({
            "cases_compared": len(rows_u),
            "mismatch_count": len(mis_u),
            "mismatches": mis_u,
            "rows": rows_u,
        }, indent=2))
        rows_f, mis_f = compare(run_arm("main", True), run_arm("change", True))
        (rb.OUT / "pg_equivalence_frozen.json").write_text(json.dumps({
            "cases": len(rows_f),
            "mismatch_count": len(mis_f),
            "mismatches": mis_f,
            "rows": rows_f,
        }, indent=2))
    finally:
        stop_pg()
    print(f"PG_UNFROZEN cases={len(rows_u)} field_mismatches={len(mis_u)} (only root expected: wall-clock timestamps)", flush=True)
    print(f"PG_FROZEN cases={len(rows_f)} mismatches={len(mis_f)}", flush=True)
    if mis_f:
        raise SystemExit(2)


if __name__ == "__main__":
    main()
