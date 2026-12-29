"""Attribute PostgreSQL 17 connections to runner slots without polling the database.

On a disposable server use log_connections=on and log_line_prefix='%n %d '.
Run tools/run_tests.py with --worker-windows windows.tsv, then run
python3 tools/pg_sessions.py windows.tsv server.log >sessions.tsv.
Supply only this run's server log. Worker databases must be exclusive to this
runner. This measures logins during each test, not time spent opening them.
"""

import argparse
import bisect
import collections
import itertools
import re
from pathlib import Path

LOGIN = re.compile(r"^(\d+)\.(\d{3}) lfs_test_(\d+) LOG:\s+connection authorized:")


def attribute(windows, log):
    slots = collections.defaultdict(list)
    counts = collections.Counter()
    for row in windows:
        slot, start, end, *key = row.rstrip("\n").split("\t")
        if len(key) != 3 or int(end) < int(start):
            raise ValueError("invalid worker window")
        slots[slot].append((int(start), int(end), tuple(key)))
        counts[tuple(key)] += 0
    for rows in slots.values():
        rows.sort()
        if any(left[1] > right[0] for left, right in itertools.pairwise(rows)):
            raise ValueError("overlapping worker windows")
    unmatched = 0
    for line in log:
        match = LOGIN.match(line)
        if not match:
            continue
        seconds, millis, slot = match.groups()
        start = int(seconds + millis) * 1_000_000
        rows = slots[slot]
        index = bisect.bisect_right(rows, start, key=lambda row: row[0]) - 1
        # A millisecond that straddles a handoff is ambiguous.
        if index < 0 or rows[index][1] < start + 1_000_000:
            unmatched += 1
        else:
            counts[rows[index][2]] += 1
    return counts, unmatched


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("windows", type=Path)
    parser.add_argument("log", type=Path)
    args = parser.parse_args()
    with args.windows.open() as windows, args.log.open(errors="replace") as log:
        counts, unmatched = attribute(windows, log)
    if not sum(counts.values()) and not unmatched:
        parser.error("no worker logins found, check the PostgreSQL log format")
    for key, total in counts.most_common():
        print(*key, total, sep="\t")
    print("-", "-", "unattributed", unmatched, sep="\t")


if __name__ == "__main__":
    main()
