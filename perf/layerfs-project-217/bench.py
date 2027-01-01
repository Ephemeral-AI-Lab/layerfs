#!/usr/bin/env python3
"""Mini-benchmark for layerfs-project#217 (Phase 1 free wins in check_product_boundary.py).

Compares a baseline check_product_boundary.py against the candidate across:
  1. Two-size Path.resolve() count test on test_path_violations (O(N*P) -> O(1) when absent).
  2. Synthetic repos 20x apart (200 files vs 4,000 files; 40x in files*packages).
  3. Real repository scans ([], --skip-sdk, --retired-names), asserting byte-identical stdout + rc.

Reports all 6 axes (wall s, CPU user+sys s, peak RSS KiB, disk B=0, cache B=0, threads=1).
"""

import argparse
import importlib.util
import json
import subprocess
import sys
import tempfile
from pathlib import Path
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[2]


def load_module(path: Path, name: str):
    spec = importlib.util.spec_from_file_location(name, path)
    mod = importlib.util.module_from_spec(spec)
    sys.path.insert(0, str(ROOT / "tools"))
    spec.loader.exec_module(mod)
    return mod


PANIC_STUBS = {
    "engine/crates/layerfs-daemon/src/application/connection/workers.rs": "fn serve() { catch_unwind(|| application.connection()); }\n",
    "engine/crates/layerfs-fuse/src/dispatch/requests.rs": "fn serve() { catch_unwind(|| wait()); }\n",
    "engine/crates/layerfs-nfs/src/server.rs": "fn answer() { catch_unwind(|| dispatch()); }\nfn settle() { catch_unwind(|| tickets.replied()); }\n",
    "control/crates/layerfs-store/src/admin/host_worker/server.rs": "fn work() { catch_unwind(|| serve_host_connection()); }\n",
    "control/crates/layerfs-store/src/admin/host_worker/postgresql_queue.rs": "fn work_postgres() { catch_unwind(|| serve_host_connection()); }\n",
    "control/crates/layerfs-store/src/admin/host_worker/write_queue.rs": "fn run_write() { catch_unwind(|| answer_write()); }\n",
    "api/crates/layerfs-api/src/worker/connection.rs": "fn serve() { catch_unwind(|| exchange()); }\n",
    "api/crates/layerfs-api/src/dispatch/run/call.rs": "fn call_from() { catch_unwind(|| scoped()); }\n",
    "api/crates/layerfs-api/src/dispatch/run/call_json.rs": "fn call_json_with_stop() { catch_unwind(|| { run(); json::print(); }); }\nfn run() { call_scoped_with_stop(); }\n",
    "api/crates/layerfs-node/src/call.rs": "fn start() { let run = || catch_unwind(|| call_json_cancellable()); self.control.submit(run); x.spawn(run); }\n",
    "api/crates/layerfs-node/src/control.rs": "fn run_reserved() { catch_unwind(AssertUnwindSafe(job)); }\nfn run_one() { catch_unwind(AssertUnwindSafe(job)); }\n",
}


def make_synth_repo(base: Path, n_crates: int, files_per_crate: int):
    (base / "tools").mkdir(parents=True, exist_ok=True)
    (base / "Cargo.toml").write_text("[workspace]\nmembers = []\n")
    (base / "Cargo.lock").write_text("version = 3\n")
    for rel, body in PANIC_STUBS.items():
        p = base / rel
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_text(body)
    src_body = "pub fn f() -> u32 {\n    let x = 1;\n    x + 2\n}\n"
    test_body = '#[test]\nfn ok() { let path = "a"; assert_eq!(path, "a"); }\n'
    tracked = []
    for i in range(n_crates):
        pkg = base / "core" / "crates" / f"layerfs-content-{i}"
        (pkg / "src").mkdir(parents=True, exist_ok=True)
        (pkg / "tests").mkdir(parents=True, exist_ok=True)
        (pkg / "Cargo.toml").write_text('[package]\nname = "layerfs-content"\nversion = "0.1.0"\n')
        tracked.append(f"core/crates/layerfs-content-{i}/Cargo.toml")
        for j in range(files_per_crate):
            (pkg / "src" / f"m{j}.rs").write_text(src_body)
            (pkg / "tests" / f"t{j}.rs").write_text(test_body)
            tracked.append(f"core/crates/layerfs-content-{i}/src/m{j}.rs")
            tracked.append(f"core/crates/layerfs-content-{i}/tests/t{j}.rs")
    return tracked


def run_child(script_path: Path, fake_file: Path, args: list[str], cwd: Path, tracked_override=None):
    with tempfile.NamedTemporaryFile(delete=False) as tf:
        tracked_file = Path(tf.name)
        if tracked_override is not None:
            tf.write(("\0".join(tracked_override) + "\0").encode())
    try:
        override_code = ""
        if tracked_override is not None:
            override_code = (
                "import pathlib as _pl, subprocess as _sp\n"
                f"_tracked = _pl.Path({str(tracked_file)!r}).read_bytes()\n"
                "_orig_run = _sp.run\n"
                "def _fake_run(cmd, *a, **kw):\n"
                "    if cmd[:1] == ['git'] and 'ls-files' in cmd:\n"
                "        return _sp.CompletedProcess(cmd, 0, _tracked, b'')\n"
                "    return _orig_run(cmd, *a, **kw)\n"
                "_sp.run = _fake_run\n"
            )
        driver = (
            override_code
            + "import pathlib, resource, sys, time\n"
            + f"sys.path.insert(0, {str(ROOT / 'tools')!r})\n"
            + f"sys.argv = [{str(fake_file)!r}] + {args!r}\n"
            + "src = pathlib.Path(sys.argv[0])\n"
            + f"code = compile(pathlib.Path({str(script_path)!r}).read_text(), {str(script_path)!r}, 'exec')\n"
            + "ns = {'__name__': '__main__', '__file__': str(src)}\n"
            + "t0 = time.monotonic()\n"
            + "r0 = resource.getrusage(resource.RUSAGE_SELF)\n"
            + "rc = 0\n"
            + "try:\n"
            + "    exec(code, ns)\n"
            + "except SystemExit as e:\n"
            + "    rc = e.code if isinstance(e.code, int) else (1 if e.code else 0)\n"
            + "dt = time.monotonic() - t0\n"
            + "r1 = resource.getrusage(resource.RUSAGE_SELF)\n"
            + "sys.stderr.write(f'\\n__METRICS__ {rc} {dt:.6f} {r1.ru_utime-r0.ru_utime:.6f} {r1.ru_stime-r0.ru_stime:.6f} {r1.ru_maxrss}\\n')\n"
        )
        proc = subprocess.run([sys.executable, "-B", "-c", driver], cwd=cwd, capture_output=True, text=True)
    finally:
        tracked_file.unlink(missing_ok=True)
    if "__METRICS__" not in proc.stderr:
        raise RuntimeError(f"driver failed: rc={proc.returncode} err={proc.stderr[-500:]}")
    err_body, metrics_line = proc.stderr.rsplit("__METRICS__ ", 1)
    rc_s, wall_s, usr_s, sys_s, rss_s = metrics_line.strip().split()
    return {
        "rc": int(rc_s),
        "stdout": proc.stdout,
        "stderr": err_body,
        "wall_s": round(float(wall_s), 4),
        "cpu_user_s": round(float(usr_s), 4),
        "cpu_sys_s": round(float(sys_s), 4),
        "max_rss_kb": int(rss_s),
        "disk_bytes": 0,
        "cache_bytes": 0,
        "threads": 1,
    }


def _tracked_repr(tracked: list[str]) -> str:
    return repr(("\0".join(tracked) + "\0").encode())


def resolve_count_test(script_path: Path, n_crates: int, n_tests: int):
    mod = load_module(script_path, f"cpb_{abs(hash(str(script_path)))}")
    with tempfile.TemporaryDirectory(prefix="lfs-217-cnt-") as td:
        root = Path(td)
        pkgs = {}
        for i in range(n_crates):
            p = root / "core" / "crates" / f"p{i}"
            p.mkdir(parents=True)
            pkgs[p] = "layerfs-content"
        resolved_pkgs = {p.resolve(): n for p, n in pkgs.items()}
        tfile = root / "core" / "crates" / "p0" / "t.rs"
        source = '#[test]\nfn ok() { let path = "a"; assert_eq!(path, "a"); }\n'
        calls = 0
        orig_resolve = Path.resolve

        def counting_resolve(self, *a, **kw):
            nonlocal calls
            calls += 1
            return orig_resolve(self, *a, **kw)

        with patch.object(Path, "resolve", counting_resolve):
            for _ in range(n_tests):
                try:
                    mod.test_path_violations(tfile, source, resolved_pkgs, _resolved=True)
                except TypeError:
                    mod.test_path_violations(tfile, source, pkgs)
        return calls


def compare_pair(label: str, base_p: Path, cand_p: Path, fake_file: Path, flags: list[str], cwd: Path, tracked=None):
    b = run_child(base_p, fake_file, flags, cwd, tracked_override=tracked)
    c = run_child(cand_p, fake_file, flags, cwd, tracked_override=tracked)
    if b["stdout"] != c["stdout"] or b["rc"] != c["rc"]:
        raise SystemExit(
            f"MISMATCH on {label}: rc {b['rc']} vs {c['rc']}\nBASE:\n{b['stdout'][:1200]}\nCAND:\n{c['stdout'][:1200]}"
        )
    b_cpu = b["cpu_user_s"] + b["cpu_sys_s"]
    c_cpu = c["cpu_user_s"] + c["cpu_sys_s"]
    row = {
        "case": label,
        "flags": flags,
        "byte_identical": True,
        "baseline": {k: v for k, v in b.items() if k not in ("stdout", "stderr")},
        "candidate": {k: v for k, v in c.items() if k not in ("stdout", "stderr")},
        "wall_speedup_x": round(b["wall_s"] / c["wall_s"], 2) if c["wall_s"] > 0 else 0,
        "cpu_speedup_x": round(b_cpu / c_cpu, 2) if c_cpu > 0 else 0,
    }
    print(
        f"{label:<22} wall {b['wall_s']:.3f}s -> {c['wall_s']:.3f}s ({row['wall_speedup_x']:.2f}x) "
        f"| cpu {b_cpu:.3f}s -> {c_cpu:.3f}s ({row['cpu_speedup_x']:.2f}x) "
        f"| rss {b['max_rss_kb']}K -> {c['max_rss_kb']}K | byte-identical"
    )
    return row


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--baseline", required=True)
    ap.add_argument("--candidate", required=True)
    ap.add_argument("--out", required=True)
    args = ap.parse_args()
    base_p = Path(args.baseline).resolve()
    cand_p = Path(args.candidate).resolve()

    count_rows = []
    for label, nc, nt in (("small_10x10", 10, 10), ("large_20x200", 20, 200)):
        b_cnt = resolve_count_test(base_p, nc, nt)
        c_cnt = resolve_count_test(cand_p, nc, nt)
        count_rows.append(
            {"case": label, "crates": nc, "tests": nt, "baseline_resolves": b_cnt, "candidate_resolves": c_cnt}
        )
        print(f"count {label:<16} resolves: {b_cnt:>5} -> {c_cnt:>5}")

    synth_rows = []
    for label, nc, fpc in (("synth_10x10_200f", 10, 10), ("synth_20x100_4000f", 20, 100)):
        with tempfile.TemporaryDirectory(prefix="lfs-217-synth-") as td:
            sroot = Path(td)
            tracked = make_synth_repo(sroot, nc, fpc)
            synth_rows.append(
                compare_pair(label, base_p, cand_p, sroot / "tools" / "check_product_boundary.py", [], sroot, tracked)
            )

    real_rows = []
    for label, flags in (("real_full", []), ("real_skip_sdk", ["--skip-sdk"]), ("real_retired_names", ["--retired-names"])):
        real_rows.append(compare_pair(label, base_p, cand_p, ROOT / "tools" / "check_product_boundary.py", flags, ROOT))

    out = {
        "issue": "layerfs-project#217",
        "resolve_counts": count_rows,
        "synthetic_scaling": synth_rows,
        "real_repo": real_rows,
    }
    Path(args.out).write_text(json.dumps(out, indent=2) + "\n")


if __name__ == "__main__":
    main()
