#!/usr/bin/env python3
"""Reproduces #297 drop-path PathMarkerTrie vs naive full-tree scan ladder.

Runs the deterministic two-size unit benchmark in
`engine/crates/layerfs-persistence/tests/gc/drop_paths.rs` across 1,000 and
10,000 untouched files x 100 commits.
"""
import subprocess
import sys

def main() -> int:
    cmd = [
        "cargo", "test", "--locked", "-p", "layerfs-persistence",
        "--test", "gc", "drop_paths", "--", "--nocapture",
    ]
    return subprocess.call(cmd)

if __name__ == "__main__":
    sys.exit(main())
