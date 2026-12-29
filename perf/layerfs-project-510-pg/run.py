"""Compare blocked PostgreSQL verification cancellation. Use a fresh local test cluster."""
import hashlib
import json
import os
import statistics
import subprocess
import sys
import tempfile
from pathlib import Path

fields = "latency_us relays relay_voluntary_switches cpu_us peak_kib trips statements".split()
exe = [Path(name).resolve() for name in sys.argv[1:3]]
result = {"base": sys.argv[3], "change": sys.argv[4],
          "sha256": [hashlib.sha256(p.read_bytes()).hexdigest() for p in exe],
          "fields": fields, "delays_ms": [0, 5, 10, 15, 20],
          "pair_order": ["AB", "BA", "AB"]}


def run(path, delay):
    with tempfile.TemporaryDirectory() as root:
        env = dict(os.environ, LAYERFS_ROOT=root)
        for name in ("LD_PRELOAD", "LD_LIBRARY_PATH", "NSS_WRAPPER_PASSWD", "NSS_WRAPPER_GROUP"):
            env.pop(name, None)
        row = subprocess.check_output([path, str(delay)], env=env, text=True, timeout=12)
        values = list(map(int, row.strip().split(",")))
        assert len(values) == len(fields) and values[0] > 0
        return values


for key, change in [("noise", 0), ("comparison", 1)]:
    pairs = []
    for order in result["pair_order"]:
        sides = [None, None]
        for side in order:
            index = int(side == "B")
            sides[index] = [run(exe[change * index], d) for d in result["delays_ms"]]
        pairs.append(sides)
    result[key] = pairs
    result[key + "_means"] = [
        [[round(statistics.mean(values), 2) for values in zip(*side)] for side in pair]
        for pair in pairs
    ]

print(json.dumps(result, indent=2))
