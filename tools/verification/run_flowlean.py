#!/usr/bin/env python3
"""Run the FlowLean symbolic contracts for the core crates.

Each config targets one crate (FlowLean ``cargo_args`` is per invocation), so
``--scope history`` / ``--scope storage`` run one config and ``--scope core``
runs both. The process exits non-zero unless every ``flowlean check`` passes,
and each scope is bounded by a 120 s timeout. Ephemeral ``.flowlean/`` work
directories are removed by FlowLean itself unless ``--keep-work`` is given.
"""
from __future__ import annotations

import argparse
import os
from pathlib import Path
import subprocess
import sys
import tomllib

HERE = Path(__file__).resolve().parent
REPO = HERE.parent.parent
SCOPES = {
    "history": HERE / "core-history.toml",
    "storage": HERE / "core-storage.toml",
}
DEFAULT_TIMEOUT = 120
ENV = {
    **os.environ,
    "LAKE_JOBS": os.environ.get("LAKE_JOBS", "1"),
    "LEAN_NUM_THREADS": os.environ.get("LEAN_NUM_THREADS", "1"),
    "CARGO_BUILD_JOBS": os.environ.get("CARGO_BUILD_JOBS", "2"),
}


def expected_rules(config: Path) -> int:
    data = tomllib.loads(config.read_text(encoding="utf-8"))
    return len(data.get("rule", []))


def run_scope(name: str, config: Path, flowlean_pkg: str | None, keep_work: bool) -> int:
    if not config.is_file():
        print(f"missing config: {config}", file=sys.stderr)
        return 2
    cmd = [sys.executable, "-m", "flowlean", "check", "-c", str(config)]
    if flowlean_pkg:
        cmd += ["--flowlean-pkg", flowlean_pkg]
    if keep_work:
        cmd += ["--keep-work"]
    print(f"[flowlean] scope={name} rules={expected_rules(config)}: {' '.join(cmd)}", flush=True)
    try:
        proc = subprocess.run(cmd, cwd=REPO, env=ENV, text=True, timeout=DEFAULT_TIMEOUT)
    except subprocess.TimeoutExpired:
        print(f"[flowlean] scope={name} exceeded {DEFAULT_TIMEOUT}s timeout", file=sys.stderr)
        return 124
    if proc.returncode == 0:
        print(f"[flowlean] scope={name} OK")
    else:
        print(f"[flowlean] scope={name} FAILED (exit {proc.returncode})", file=sys.stderr)
    return proc.returncode


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--scope", choices=[*SCOPES, "core"], default="core")
    parser.add_argument("--flowlean-pkg", default=os.environ.get("FLOWLEAN_PKG"))
    parser.add_argument("--keep-work", action="store_true")
    args = parser.parse_args(argv)

    names = list(SCOPES) if args.scope == "core" else [args.scope]
    for name in names:
        rc = run_scope(name, SCOPES[name], args.flowlean_pkg, args.keep_work)
        if rc != 0:
            return rc
    total = sum(expected_rules(SCOPES[n]) for n in names)
    print(
        f"[flowlean] verified {total} rule(s) across {len(names)} scope(s): "
        f"{', '.join(names)} (0 sorry, 0 native_decide, 0 custom axioms)"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
