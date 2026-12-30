"""Linux #508 lookup screen. Run once on two private release probes."""

import argparse
import csv
import hashlib
from itertools import product
import os
from pathlib import Path
import signal
import statistics
import subprocess
import time


TAIL = (100000, 16)
WAVES = 640
EXTRA = ("prefix_p99_us prefix_later_p99_us prefix_first_hits prefix_hits "
         "first_p50_us first_max_us later_p99_us").split()


def quantile(data, pct):
    return sorted(data)[(len(data) * pct - 1) // 100]


def tail_metrics(times):
    """Reconstruct the short window from worker-major samples, including ties."""
    if len(times) != TAIL[1] * WAVES or min(times) < 0:
        raise ValueError("expected 16 workers with 640 wave times each")
    first = times[::WAVES]
    later = [t for i, t in enumerate(times) if i % WAVES]
    prefix_later = [t for i, t in enumerate(times) if 0 < i % WAVES < 32]
    prefix = first + prefix_later
    threshold = quantile(prefix, 99)
    return [quantile(times, p) for p in (50, 95, 99)] + [
        threshold, quantile(prefix_later, 99),
        sum(t >= threshold for t in first), sum(t >= threshold for t in prefix),
        quantile(first, 50), max(first), quantile(later, 99),
    ]


def digest(path):
    sha = hashlib.sha256()
    with path.open("rb") as binary:
        while chunk := binary.read(256 * 1024):
            sha.update(chunk)
    return sha.hexdigest()


def screen(before, after, output, tail=False, pairs=False):
    os.sched_setaffinity(0, range(16))
    if os.sched_getaffinity(0) != set(range(16)):
        raise SystemExit("need CPUs 0-15")
    cells = [TAIL] if tail else list(product((1000, 10000, 100000), (1, 4, 16)))
    with output.open("x", buffering=1) as log:
        for label, path in (("A", before), ("B", after)):
            print("#", label, digest(path), file=log)
        rows = csv.writer(log, lineterminator="\n")
        rows.writerow("trial entries clients pair arm root wall_us peak_KiB end_KiB "
                      "batches ids bytes p50_us p95_us p99_us".split() + (EXTRA if tail else []))
        expected = {}
        end = time.monotonic() + 119
        for trial, candidate in (("AA", before), ("AB", after)):
            for size, clients in cells:
                ratios = []
                orders = ("AB", "BA", "AB")
                for pair, order in enumerate(orders, 1):
                    arms = {}
                    for label in order:
                        path = before if label == "A" else candidate
                        key = (trial, size, clients, pair, label)
                        args = [path, str(size), str(clients)]
                        try:
                            if tail:
                                args.append(str(WAVES))
                            raw = subprocess.check_output(
                                args, text=True, timeout=min(15, end - time.monotonic()),
                            )
                            if tail:
                                with output.with_name(f"{output.name}.{trial}.{pair}.{label}").open("x") as f:
                                    f.write(raw)
                            root, *fields = raw.split()
                            wall, peak, rss, calls, ids, size_bytes, *times = map(int, fields)
                            metrics = tail_metrics(times) if tail else times
                            if (len(metrics) != (10 if tail else 3)
                                    or min(wall, peak, calls, ids, size_bytes) <= 0
                                    or not 0 <= metrics[0] <= metrics[1] <= metrics[2] <= wall):
                                raise ValueError(f"invalid probe result at {key}")
                        except (ValueError, subprocess.SubprocessError, OSError):
                            rows.writerow((*key, "FAILED"))
                            raise
                        rows.writerow((*key, root, *fields[:6], *metrics))
                        proof = (root, calls, ids, size_bytes)
                        if expected.setdefault(size, proof) != proof:
                            raise SystemExit(f"root or object demand changed at {key}")
                        arms[label] = (wall, peak, metrics[2])
                    ratios.append([b / a for a, b in zip(arms["A"], arms["B"])])
                if pairs:
                    for number, (order, ratios_for_pair) in enumerate(zip(orders, ratios), 1):
                        print(trial, size, clients, number, order,
                              *(f"{ratio:.4f}" for ratio in ratios_for_pair), flush=True)
                print(trial, size, clients, *(f"{statistics.median(column):.4f}"
                      for column in zip(*ratios)), flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--tail", action="store_true", help="100k entries, 16 clients, 640 waves")
    parser.add_argument("--pairs", action="store_true", help="show each B/A ratio with launch order")
    parser.add_argument("paths", type=Path, nargs=3, metavar="PATH")
    options = parser.parse_args()
    signal.alarm(120)
    screen(*(p.resolve() for p in options.paths), tail=options.tail, pairs=options.pairs)
