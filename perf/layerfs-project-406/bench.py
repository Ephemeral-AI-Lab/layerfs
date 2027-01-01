#!/usr/bin/env python3
"""Mini-benchmark for layerfs-project#406 (Phase 1: SYMMETRY + CanonicalIdle).

Compares baseline (no SYMMETRY, CanonicalIdle=FALSE) vs optimized (SYMMETRY SymAll,
CanonicalIdle=TRUE) at fixed workers=1 across sizes >= 10x apart in distinct states.
Reports all 6 axes (wall, max RSS, disk meta bytes, cache=0, CPU user+sys, threads=1).
"""

import json
import os
import re
import subprocess
import sys
import tempfile
import time
from pathlib import Path

STATES_RE = re.compile(r"(\d+) states generated, (\d+) distinct states found")
ROOT = Path(__file__).resolve().parents[2]
TLA = ROOT / "formal" / "tla"

CASES = (
    ("commit-head-2w-mc3", "commit-head/CommitHead.tla", """CONSTANTS
  Writers = {{w1, w2}}
  Regions = {{r1, r2}}
  NONE = none
  MaxCommits = 3
  UseLane = TRUE
  UseAdvancePred = TRUE
  EnforceCreate = TRUE
  EnforceWsExpected = TRUE
  AllowFileExpected = TRUE
  AllowFileSince = TRUE
  AllowFileUnguarded = FALSE
  AllowWsExpected = TRUE
  CanonicalIdle = {canon}
{sym}SPECIFICATION Spec
INVARIANT TypeOK
INVARIANT NoLostUpdate
INVARIANT StrictExpectedHolds
INVARIANT CreateNoSilentClobber
INVARIANT HeadMonotonic
"""),
    ("commit-head-3w-mc3", "commit-head/CommitHead.tla", """CONSTANTS
  Writers = {{w1, w2, w3}}
  Regions = {{r1, r2}}
  NONE = none
  MaxCommits = 3
  UseLane = TRUE
  UseAdvancePred = TRUE
  EnforceCreate = TRUE
  EnforceWsExpected = TRUE
  AllowFileExpected = TRUE
  AllowFileSince = TRUE
  AllowFileUnguarded = FALSE
  AllowWsExpected = TRUE
  CanonicalIdle = {canon}
{sym}SPECIFICATION Spec
INVARIANT TypeOK
INVARIANT NoLostUpdate
INVARIANT StrictExpectedHolds
INVARIANT CreateNoSilentClobber
INVARIANT HeadMonotonic
"""),
    ("commit-head-3w-r3-mc3", "commit-head/CommitHead.tla", """CONSTANTS
  Writers = {{w1, w2, w3}}
  Regions = {{r1, r2, r3}}
  NONE = none
  MaxCommits = 3
  UseLane = TRUE
  UseAdvancePred = TRUE
  EnforceCreate = TRUE
  EnforceWsExpected = TRUE
  AllowFileExpected = TRUE
  AllowFileSince = TRUE
  AllowFileUnguarded = FALSE
  AllowWsExpected = TRUE
  CanonicalIdle = {canon}
{sym}SPECIFICATION Spec
INVARIANT TypeOK
INVARIANT NoLostUpdate
INVARIANT StrictExpectedHolds
INVARIANT CreateNoSilentClobber
INVARIANT HeadMonotonic
"""),
    ("mount-holders-2m", "mount-holders/MountHolders.tla", """CONSTANTS
  Mounts = {{m1, m2}}
  Branches = {{b1, b2}}
  NONE = none
  SharedStore = FALSE
  ReclaimEndsIntents = TRUE
  ForgetGoneDropsHandBack = FALSE
  DowngradeSharedDead = TRUE
  UseTombstone = TRUE
  AllowObserverReleaseLive = FALSE
  DoctorNamesEndedRemedy = TRUE
  ClonedHomeExists = FALSE
  MaxRestarts = 1
  CanonicalIdle = {canon}
{sym}SPECIFICATION Spec
INVARIANT LiveMountProtected
INVARIANT CompactRespectsLive
INVARIANT ReclaimedClearedSqlite
"""),
    ("mount-holders-3m", "mount-holders/MountHolders.tla", """CONSTANTS
  Mounts = {{m1, m2, m3}}
  Branches = {{b1, b2}}
  NONE = none
  SharedStore = FALSE
  ReclaimEndsIntents = TRUE
  ForgetGoneDropsHandBack = FALSE
  DowngradeSharedDead = TRUE
  UseTombstone = TRUE
  AllowObserverReleaseLive = FALSE
  DoctorNamesEndedRemedy = TRUE
  ClonedHomeExists = FALSE
  MaxRestarts = 1
  CanonicalIdle = {canon}
{sym}SPECIFICATION Spec
INVARIANT LiveMountProtected
INVARIANT CompactRespectsLive
INVARIANT ReclaimedClearedSqlite
"""),
)


def run_case(java_bin, tla_jar, spec_rel, cfg_text, java_opts):
    spec = TLA / spec_rel
    with tempfile.TemporaryDirectory(prefix="lfs-tlc-bench-") as td:
        td_path = Path(td)
        cfg = td_path / "bench.cfg"
        meta = td_path / "meta"
        meta.mkdir()
        cfg.write_text(cfg_text)
        cmd = [
            java_bin,
            *java_opts,
            "-cp",
            tla_jar,
            "tlc2.TLC",
            "-cleanup",
            "-workers",
            "1",
            "-metadir",
            str(meta),
            "-config",
            str(cfg),
            str(spec),
        ]
        # Run via Python wrapper to capture exact per-child rusage (wall, cpu, peak RSS).
        helper = (
            "import json, resource, subprocess, sys, time;"
            "t0=time.monotonic();"
            "p=subprocess.run(sys.argv[1:], capture_output=True, text=True);"
            "w=time.monotonic()-t0;"
            "r=resource.getrusage(resource.RUSAGE_CHILDREN);"
            "print(json.dumps({'rc':p.returncode,'wall_s':w,'cpu_user_s':r.ru_utime,"
            "'cpu_sys_s':r.ru_stime,'max_rss_kb':r.ru_maxrss,'out':p.stdout+'\\n'+p.stderr}))"
        )
        raw = subprocess.run([sys.executable, "-c", helper, *cmd], cwd=spec.parent, check=True, capture_output=True, text=True)
        res = json.loads(raw.stdout)
        m = STATES_RE.findall(res["out"])
        gen, dist = (int(m[-1][0]), int(m[-1][1])) if m else (0, 0)
        meta_bytes = sum(p.stat().st_size for p in meta.rglob("*") if p.is_file())
        if res["rc"] != 0:
            raise SystemExit(f"TLC failed ({spec_rel}, rc={res['rc']}):\n{res['out'][-800:]}")
        return {
            "wall_s": round(res["wall_s"], 4),
            "cpu_user_s": round(res["cpu_user_s"], 4),
            "cpu_sys_s": round(res["cpu_sys_s"], 4),
            "max_rss_kb": res["max_rss_kb"],
            "meta_disk_bytes": meta_bytes,
            "cache_bytes": 0,
            "threads": 1,
            "states_generated": gen,
            "states_distinct": dist,
        }


def main():
    java_bin = os.environ.get("JAVA") or "java"
    tla_jar = os.environ["TLA_JAR"]
    java_opts = ["-XX:+UseParallelGC", "-Xmx2g"]
    rows = []
    for name, spec_rel, tmpl in CASES:
        base_cfg = tmpl.format(canon="FALSE", sym="")
        opt_cfg = tmpl.format(canon="TRUE", sym="SYMMETRY SymAll\n")
        base = run_case(java_bin, tla_jar, spec_rel, base_cfg, java_opts)
        opt = run_case(java_bin, tla_jar, spec_rel, opt_cfg, java_opts)
        state_ratio = round(base["states_distinct"] / max(1, opt["states_distinct"]), 2)
        gen_ratio = round(base["states_generated"] / max(1, opt["states_generated"]), 2)
        wall_ratio = round(base["wall_s"] / max(0.001, opt["wall_s"]), 2)
        rows.append({
            "case": name,
            "spec": spec_rel,
            "baseline": base,
            "optimized": opt,
            "distinct_reduction_x": state_ratio,
            "generated_reduction_x": gen_ratio,
            "wall_speedup_x": wall_ratio,
        })
        print(
            f"{name:<20} dist {base['states_distinct']:>8} -> {opt['states_distinct']:>6} ({state_ratio:>6.2f}x) | "
            f"gen {base['states_generated']:>8} -> {opt['states_generated']:>6} ({gen_ratio:>6.2f}x) | "
            f"wall {base['wall_s']:>6.2f}s -> {opt['wall_s']:>5.2f}s ({wall_ratio:>5.2f}x) | "
            f"rss {base['max_rss_kb']//1024}M -> {opt['max_rss_kb']//1024}M"
        )
    out = {
        "issue": "layerfs-project#406",
        "phase": "Phase 1 (SYMMETRY SymAll + CanonicalIdle dead-local reset, fixed workers=1)",
        "java_opts": java_opts,
        "rows": rows,
    }
    if len(sys.argv) > 1:
        Path(sys.argv[1]).write_text(json.dumps(out, indent=2) + "\n")
    else:
        print(json.dumps(out, indent=2))


if __name__ == "__main__":
    main()
