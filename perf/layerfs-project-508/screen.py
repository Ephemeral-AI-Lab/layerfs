"""Linux #508 lookup screen. Run once on two private release probes."""

import csv
import hashlib
import os
from pathlib import Path
import signal
import statistics
import subprocess
import sys
import time


def screen(before, after, output):
    os.sched_setaffinity(0, range(16))
    if os.sched_getaffinity(0) != set(range(16)):
        raise SystemExit("need CPUs 0-15")
    with output.open("x", buffering=1) as log:
        for label, path in (("A", before), ("B", after)):
            print("#", label, hashlib.sha256(path.read_bytes()).hexdigest(), file=log)
        rows = csv.writer(log, lineterminator="\n")
        rows.writerow("trial entries clients pair arm root wall_us peak_KiB end_KiB "
                      "batches ids bytes p50_us p95_us p99_us".split())
        expected = {}
        end = time.monotonic() + 119
        for trial, candidate in (("AA", before), ("AB", after)):
            for size in (1000, 10000, 100000):
                for clients in (1, 4, 16):
                    ratios = []
                    for pair, order in enumerate(("AB", "BA", "AB"), 1):
                        arms = {}
                        for label in order:
                            path = before if label == "A" else candidate
                            key = (trial, size, clients, pair, label)
                            try:
                                raw = subprocess.check_output(
                                    [path, str(size), str(clients)], text=True,
                                    timeout=min(15, end - time.monotonic()),
                                )
                                root, *fields = raw.split()
                                wall, peak, rss, calls, ids, size_bytes, *tails = map(int, fields)
                                if len(tails) != 3 or min(wall, peak, calls, ids, size_bytes) <= 0:
                                    raise ValueError(raw)
                            except (ValueError, subprocess.SubprocessError, OSError):
                                rows.writerow((*key, "FAILED"))
                                raise
                            rows.writerow((*key, root, *fields))
                            proof = (root, calls, ids, size_bytes)
                            if expected.setdefault(size, proof) != proof:
                                raise SystemExit(f"root or object demand changed at {key}")
                            arms[label] = (wall, peak, tails[-1])
                        ratios.append([b / a for a, b in zip(arms["A"], arms["B"])])
                    print(trial, size, clients, *(f"{statistics.median(column):.4f}"
                          for column in zip(*ratios)), flush=True)


if __name__ == "__main__":
    signal.alarm(120)
    screen(*(Path(arg).resolve() for arg in sys.argv[1:]))
