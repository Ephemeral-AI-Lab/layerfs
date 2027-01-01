#!/usr/bin/env python3
"""Reproducible test-binary and doc footprint measurement for layerfs-project#415.

    python3 perf/layerfs-project-415/test_binary_footprint.py <main-tree> <change-tree> [<main Commit> <change Commit>]

Compares `cargo metadata` integration test binary counts (per crate and total),
`.rs` test files/lines, and Markdown files/lines. Writes `result.json` next to
itself. (The `build_link_bench` block in `result.json` records a separate
single-run `cargo test --no-run` wall/disk/executable-byte measurement.)
"""
import json
import os
import platform
import subprocess
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent


def cargo_test_bins(tree: Path):
    cmd = ["cargo", "metadata", "--format-version", "1", "--no-deps"]
    meta = json.loads(subprocess.check_output(cmd, cwd=tree, text=True))
    per_pkg = {}
    for pkg in meta["packages"]:
        tests = sorted(t["name"] for t in pkg["targets"] if "test" in t["kind"])
        if tests:
            per_pkg[pkg["name"]] = tests
    return per_pkg


def rs_stats(tree: Path):
    test_files = test_lines = src_lines = 0
    for p in tree.rglob("*.rs"):
        parts = p.parts
        if "target" in parts:
            continue
        lines = sum(1 for _ in p.open("rb"))
        if "tests" in parts:
            test_files += 1
            test_lines += lines
        elif "src" in parts:
            src_lines += lines
    return {"test_rs_files": test_files, "test_rs_lines": test_lines, "src_rs_lines": src_lines}


def md_stats(tree: Path):
    files = lines = bytes_n = 0
    for p in tree.rglob("*.md"):
        if "target" in p.parts:
            continue
        files += 1
        data = p.read_bytes()
        bytes_n += len(data)
        lines += data.count(b"\n") + (1 if data and not data.endswith(b"\n") else 0)
    return {"md_files": files, "md_lines": lines, "md_bytes": bytes_n}


def main(args):
    if len(args) not in (2, 4):
        sys.exit(__doc__)
    main_tree, chg_tree = Path(args[0]).resolve(), Path(args[1]).resolve()
    b0, b1 = cargo_test_bins(main_tree), cargo_test_bins(chg_tree)
    all_pkgs = sorted(set(b0) | set(b1))
    per_pkg = {}
    for pkg in all_pkgs:
        c0, c1 = len(b0.get(pkg, [])), len(b1.get(pkg, []))
        if c0 != c1:
            per_pkg[pkg] = {"main": c0, "change": c1, "delta": c1 - c0}
    total0 = sum(len(v) for v in b0.values())
    total1 = sum(len(v) for v in b1.values())
    out = {
        "main": args[2] if len(args) == 4 else "main",
        "change": args[3] if len(args) == 4 else "change",
        "env": {"os": platform.platform(terse=True), "cpu": f"{platform.machine()}, {os.cpu_count()} cores"},
        "integration_test_binaries": {"main": total0, "change": total1, "delta": total1 - total0},
        "changed_packages": per_pkg,
        "rs": {"main": rs_stats(main_tree), "change": rs_stats(chg_tree)},
        "md": {"main": md_stats(main_tree), "change": md_stats(chg_tree)},
    }
    print(f"Integration test binaries: {total0} -> {total1} ({total1 - total0:+d}, {(total1 - total0) / total0 * 100:+.1f}%)")
    print("\n| Package | Main bins | Change bins | Delta |")
    print("| --- | ---: | ---: | ---: |")
    for pkg, d in per_pkg.items():
        print(f"| {pkg} | {d['main']} | {d['change']} | {d['delta']:+d} |")
    print("\nRS stats:", out["rs"])
    print("MD stats:", out["md"])
    (HERE / "result.json").write_text(json.dumps(out, indent=2) + "\n")


if __name__ == "__main__":
    main(sys.argv[1:])
