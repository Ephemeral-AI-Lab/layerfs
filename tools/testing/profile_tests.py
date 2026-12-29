"""Rank test durations from run_tests.py --record, or compare two runs of the same turn.

Times add across workers. Check test outcomes separately: a record includes failed and skipped tests.
"""

import argparse
from collections import Counter
from decimal import Decimal, InvalidOperation
from pathlib import Path


def read(path):
    # Unlike ci_tests.recorded's scheduling hints, a comparison needs unique IDs and valid durations.
    times = {}
    for number, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
        if not line or line.startswith("#"):
            continue
        where = f"{path}:{number}"
        try:
            package, program, case, raw = line.split("\t")
            seconds = Decimal(raw)
        except (ValueError, InvalidOperation) as error:
            raise ValueError(f"{where}: expected package, program, test and seconds separated by tabs") from error
        key = package, program, case
        if not all(key) or not seconds.is_finite() or seconds < 0:
            raise ValueError(f"{where}: missing ID or invalid duration")
        if key in times:
            raise ValueError(f"{where}: duplicate test {'/'.join(key)}")
        times[key] = seconds
    if not times:
        raise ValueError(f"{path}: no test records")
    return times


def inventory(times, top):
    print(f"{len(times)} cases, {sum(times.values()):.3f}s summed across workers")
    programs = Counter()
    for key, seconds in times.items():
        programs[key[:2]] += seconds
    for title, entries in (("Slowest programs", programs), ("Slowest tests", times)):
        print(title)
        for key in sorted(entries, key=lambda k: (-entries[k], k))[:top]:
            print(f"{entries[key]:10.3f}s  {'/'.join(key)}")


def compare(before, after, top):
    missing = before.keys() - after.keys()
    added = after.keys() - before.keys()
    for label, keys in (("missing", missing), ("added", added)):
        print(f"{len(keys)} {label}")
        for key in sorted(keys):
            print(f"  {label}  {'/'.join(key)}")
    common = before.keys() & after.keys()
    delta = {k: after[k] - before[k] for k in common if after[k] != before[k]}
    print(f"{len(common)} matched, {len(delta)} changed, {sum(delta.values()):+.3f}s summed change on matched IDs")
    for key in sorted(delta, key=lambda k: (-abs(delta[k]), k))[:top]:
        print(f"{before[key]:.3f}s -> {after[key]:.3f}s  {delta[key]:+.3f}s  {'/'.join(key)}")
    return int(bool(missing or added))


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("before", type=Path)
    parser.add_argument("after", nargs="?", type=Path, help="compare against before, returning 1 if test IDs differ")
    parser.add_argument("--top", type=int, default=20, help="number of slowest entries or largest changes to show")
    args = parser.parse_args(argv)
    if args.top < 1:
        parser.error("--top must be positive")
    try:
        before = read(args.before)
        if args.after:
            return compare(before, read(args.after), args.top)
        inventory(before, args.top)
        return 0
    except (ValueError, OSError) as error:
        parser.error(str(error))


if __name__ == "__main__":
    raise SystemExit(main())
