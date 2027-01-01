#!/usr/bin/env bash
set -euo pipefail

# LayerFS TLA+ runner (layerfs-project#406).
# Checks every row in MODELS (or --models FILE) using TLC v1.8.0.
# Does not install system Java: set JAVA or JAVA_HOME if `java` is not on PATH.

TLA_VERSION="1.8.0"
TLA_URL="https://github.com/tlaplus/tlaplus/releases/download/v${TLA_VERSION}/tla2tools.jar"
TLA_SHA256="31fe0a81bb10c68f42b1a3fbfb9b3134122e866bfe6191869291b4d41a55191c"

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
MODELS_FILE="$SCRIPT_DIR/MODELS"
FILTER=""
TLC_WORKERS="${TLC_WORKERS:-1}"
JOBS="${JOBS:-1}"
JAVA_OPTS="${JAVA_OPTS:--XX:+UseParallelGC}"
METRICS_JSON=""
TIMEOUT_S="${TLC_TIMEOUT_S:-120}"
TMP_ROOT="${TMPDIR:-/tmp}"

need_arg() {
  if [ "$#" -lt 2 ]; then
    echo "ERROR: option $1 requires an argument" >&2
    exit 2
  fi
}

while [ $# -gt 0 ]; do
  case "$1" in
    --models) need_arg "$@"; MODELS_FILE="$2"; shift 2 ;;
    --filter) need_arg "$@"; FILTER="$2"; shift 2 ;;
    --workers) need_arg "$@"; TLC_WORKERS="$2"; shift 2 ;;
    --jobs) need_arg "$@"; JOBS="$2"; shift 2 ;;
    --metrics) need_arg "$@"; METRICS_JSON="$2"; shift 2 ;;
    --timeout) need_arg "$@"; TIMEOUT_S="$2"; shift 2 ;;
    --help|-h)
      echo "usage: check.sh [--models FILE] [--filter SUBSTR] [--workers N] [--jobs N] [--timeout S] [--metrics JSON]"
      exit 0
      ;;
    *) echo "unknown option: $1" >&2; exit 2 ;;
  esac
done

JAVA_BIN="${JAVA:-}"
if [ -z "$JAVA_BIN" ] && [ -n "${JAVA_HOME:-}" ] && [ -x "$JAVA_HOME/bin/java" ]; then
  JAVA_BIN="$JAVA_HOME/bin/java"
fi
if [ -z "$JAVA_BIN" ]; then
  JAVA_BIN="$(command -v java || true)"
fi
if [ -z "$JAVA_BIN" ] || [ ! -x "$JAVA_BIN" ]; then
  echo "ERROR: java not found; install a JDK/JRE or set JAVA=/path/to/java or JAVA_HOME=..." >&2
  exit 2
fi

TLA_JAR="${TLA_JAR:-$TMP_ROOT/layerfs-tla-cache/tla2tools-${TLA_VERSION}.jar}"
if [ ! -f "$TLA_JAR" ]; then
  mkdir -p "$(dirname "$TLA_JAR")"
  if command -v curl >/dev/null 2>&1; then
    tmp_jar="$(mktemp "$(dirname "$TLA_JAR")/tla2tools.XXXXXX.tmp")"
    if ! curl -fsSL -o "$tmp_jar" "$TLA_URL"; then
      rm -f "$tmp_jar"
      exit 2
    fi
    dl_sha="$(python3 -c 'import hashlib, sys; print(hashlib.sha256(open(sys.argv[1],"rb").read()).hexdigest())' "$tmp_jar")"
    if [ "$dl_sha" != "$TLA_SHA256" ]; then
      rm -f "$tmp_jar"
      echo "ERROR: tla2tools.jar SHA-256 mismatch: got $dl_sha, expected $TLA_SHA256" >&2
      exit 2
    fi
    mv -f "$tmp_jar" "$TLA_JAR"
  else
    echo "ERROR: $TLA_JAR missing and curl unavailable; set TLA_JAR=/path/to/tla2tools.jar" >&2
    exit 2
  fi
fi

actual_sha="$(python3 -c 'import hashlib, sys; print(hashlib.sha256(open(sys.argv[1],"rb").read()).hexdigest())' "$TLA_JAR")"
if [ "$actual_sha" != "$TLA_SHA256" ]; then
  echo "ERROR: tla2tools.jar SHA-256 mismatch: got $actual_sha, expected $TLA_SHA256" >&2
  exit 2
fi

python3 - "$SCRIPT_DIR" "$MODELS_FILE" "$FILTER" "$JAVA_BIN" "$TLA_JAR" "$TLC_WORKERS" "$JOBS" "$JAVA_OPTS" "$METRICS_JSON" "$TMP_ROOT" "$TLA_VERSION" "$TIMEOUT_S" <<'PY'
import concurrent.futures
import json
import os
import re
import resource
import shlex
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

(
    script_dir,
    models_file,
    flt,
    java_bin,
    tla_jar,
    tlc_workers,
    jobs,
    java_opts,
    metrics_json,
    tmp_root,
    tla_version,
    timeout_s,
) = sys.argv[1:]
tlc_workers = int(tlc_workers)
jobs = int(jobs)
timeout_s = float(timeout_s)
extra_opts = shlex.split(java_opts)
base = Path(script_dir)

rows = []
for raw in Path(models_file).read_text().splitlines():
    line = raw.strip()
    if not line or line.startswith("#"):
        continue
    spec, cfg, expected = line.split()
    if flt and flt not in spec and flt not in cfg:
        continue
    rows.append((spec, cfg, expected))

if not rows:
    print(f"ERROR: 0 models matched filter {flt!r} in {models_file}", file=sys.stderr)
    sys.exit(2)

STATES_RE = re.compile(r"(\d+) states generated, (\d+) distinct states found")
VIOL_RE = re.compile(r"Error: Invariant (\w+) is violated\.")
DEADLOCK_RE = re.compile(r"Error: Deadlock reached\.")
WALL_RE = re.compile(r"Finished in (\d+)s")

def run_one(item):
    spec, cfg, expected = item
    spec_path = base / spec
    cfg_path = base / cfg
    with tempfile.TemporaryDirectory(prefix="lfs-tlc-", dir=tmp_root) as td:
        meta = Path(td) / "meta"
        meta.mkdir()
        cmd = [
            java_bin,
            *extra_opts,
            "-cp",
            tla_jar,
            "tlc2.TLC",
            "-cleanup",
            "-workers",
            str(tlc_workers),
            "-metadir",
            str(meta),
            "-config",
            str(cfg_path),
            str(spec_path),
        ]
        t0 = time.monotonic()
        try:
            proc = subprocess.run(cmd, cwd=spec_path.parent, capture_output=True, text=True, timeout=timeout_s)
        except subprocess.TimeoutExpired:
            wall = time.monotonic() - t0
            return {
                "spec": spec,
                "cfg": cfg,
                "expected": expected,
                "ok": False,
                "reason": f"timeout after {timeout_s}s",
                "rc": -1,
                "violated": None,
                "states_generated": 0,
                "states_distinct": 0,
                "wall_s": round(wall, 4),
                "meta_bytes": sum(p.stat().st_size for p in meta.rglob("*") if p.is_file()),
                "tail": "",
            }
        wall = time.monotonic() - t0
        out = proc.stdout + "\n" + proc.stderr
        m_states = STATES_RE.findall(out)
        gen_states, distinct_states = (int(m_states[-1][0]), int(m_states[-1][1])) if m_states else (0, 0)
        m_viol = VIOL_RE.search(out)
        violated = m_viol.group(1) if m_viol else None
        deadlock = bool(DEADLOCK_RE.search(out))

        meta_bytes = sum(p.stat().st_size for p in meta.rglob("*") if p.is_file())
        if expected == "pass":
            ok = proc.returncode == 0 and violated is None and not deadlock
            reason = "ok" if ok else f"rc={proc.returncode} violated={violated} deadlock={deadlock}"
        elif expected.startswith("violates:"):
            want = expected.split(":", 1)[1]
            ok = proc.returncode != 0 and violated == want
            reason = "ok" if ok else f"expected={want} got rc={proc.returncode} violated={violated} deadlock={deadlock}"
        else:
            ok = False
            reason = f"bad expected spec: {expected}"
        return {
            "spec": spec,
            "cfg": cfg,
            "expected": expected,
            "ok": ok,
            "reason": reason,
            "rc": proc.returncode,
            "violated": violated,
            "states_generated": gen_states,
            "states_distinct": distinct_states,
            "wall_s": round(wall, 4),
            "meta_bytes": meta_bytes,
            "tail": "" if ok else "\n".join(out.strip().splitlines()[-12:]),
        }

t_all = time.monotonic()
r_all0 = resource.getrusage(resource.RUSAGE_CHILDREN)
if jobs <= 1:
    results = [run_one(item) for item in rows]
else:
    with concurrent.futures.ThreadPoolExecutor(max_workers=jobs) as ex:
        results = list(ex.map(run_one, rows))
r_all1 = resource.getrusage(resource.RUSAGE_CHILDREN)
wall_all = time.monotonic() - t_all
cpu_user = r_all1.ru_utime - r_all0.ru_utime
cpu_sys = r_all1.ru_stime - r_all0.ru_stime
max_rss_kb = r_all1.ru_maxrss

failed = 0
for res in results:
    status = "PASS" if res["ok"] else "FAIL"
    print(f"{status:<4} {res['cfg']:<48} {res['expected']:<34} gen={res['states_generated']:<7} dist={res['states_distinct']:<7} {res['wall_s']:.3f}s")
    if not res["ok"]:
        failed += 1
        print(f"     reason: {res['reason']}")
        if res["tail"]:
            for ln in res["tail"].splitlines():
                print(f"     | {ln}")

print(f"models {len(results)}, failed {failed} (tla2tools {tla_version}, wall={wall_all:.2f}s, cpu_user={cpu_user:.2f}s, cpu_sys={cpu_sys:.2f}s, max_rss_kb={max_rss_kb}, workers={tlc_workers}, jobs={jobs})")
if metrics_json:
    Path(metrics_json).write_text(json.dumps({
        "tla_version": tla_version,
        "workers": tlc_workers,
        "jobs": jobs,
        "java_opts": java_opts,
        "wall_s": round(wall_all, 4),
        "cpu_user_s": round(cpu_user, 4),
        "cpu_sys_s": round(cpu_sys, 4),
        "max_rss_kb": max_rss_kb,
        "models": len(results),
        "failed": failed,
        "results": results,
    }, indent=2) + "\n")
sys.exit(1 if failed else 0)
PY
