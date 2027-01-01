#!/usr/bin/env python3
"""The kernel requests, round trips and SQL statements of one step.

    python3 perf/counts.py before.log after.log [before.json after.json]

A .log is `layerfs sandbox log <sandbox>` right after `layerfs workspace
commit <workspace> -m counts --detail`. A .json is `nfsstat -c -f JSON`, for
a Mac mount. Prints after minus before, as JSON.
See skills/contribute-to-layerfs/guides/mini-bench.md#counts.
"""
import json
import sys

# layerfs-fuse/src/request/accounting.rs, `Opcode::NAMES`
FUSE = (
    "lookup forget batch_forget getattr setattr readlink mknod mkdir unlink "
    "rmdir symlink rename link open read write flush release fsync opendir "
    "readdir readdirplus releasedir fsyncdir statfs setxattr getxattr "
    "listxattr removexattr access create getlk setlk bmap ioctl poll "
    "fallocate lseek copy_file_range"
).split()
NO_REPLY = ("forget", "batch_forget")  # the kernel does not wait for these
# Row lengths in layerfs-daemon/src/application/observed: checked, so that a
# changed row is an error here and never a wrong count.
FUSE_ROW, SQL_ROW, OVERLAY_ROW, FAMILIES, COMMIT = 47, 61, 17, 12, 2


def snapshot(path):
    """The totals of the last traced Commit in a Sandbox log."""
    with open(path, encoding="utf-8") as log:
        lines = [json.loads(line) for line in log if line.startswith('{"layerfs_observation"')]
    if not lines:
        sys.exit(f"{path}: no counts; run `layerfs workspace commit <workspace> -m counts --detail` first")
    last = [line for line in lines if line["scope"] == lines[-1]["scope"]]

    def rows(section, length):
        found = {r["index"]: r["values"] for r in last if r["section"] == section and r["available"]}
        if any(len(values) != length for values in found.values()):
            sys.exit(f"{path}: section {section} changed; update perf/counts.py")
        return found

    counts, kinds = {}, {}
    for values in rows(26, FUSE_ROW).values():
        kinds = {name: n for name, n in zip(FUSE, values) if name not in NO_REPLY}
    sessions = list(rows(13, SQL_ROW).values()) + list(rows(14, SQL_ROW).values())
    overlay = rows(2, OVERLAY_ROW)
    background = rows(3, OVERLAY_ROW)
    if not sessions or len(overlay) != FAMILIES or len(background) != FAMILIES:
        sys.exit(f"{path}: the last counts are cut off; read more lines with --limit")

    def total(column):
        return sum(values[column] for values in sessions)

    if total(-4):  # connections: only PostgreSQL has them
        counts["pg_round_trips"] = total(-6)
        counts["pg_statements"] = total(0)
        counts["pg_kb"] = total(-3) / 1000
    else:
        counts["store_sqlite_statements"] = total(0)
        counts["store_sqlite_write_commits"] = total(12)
        counts["store_sqlite_full_scan_steps"] = total(2)
    both = list(overlay.values()) + list(background.values())
    counts["overlay_sqlite_statements"] = sum(values[1] for values in both)
    counts["overlay_sqlite_commits"] = overlay[COMMIT][1] + background[COMMIT][1]
    counts["overlay_sqlite_full_scan_steps"] = sum(values[8] for values in both)
    return counts, kinds


def nfs(path):
    """The Mac's own count of NFS requests, all NFS mounts together."""
    with open(path, encoding="utf-8") as file:
        calls = json.load(file)["Client Info"]["NFSv3 RPC Counts"]
    return {name.lower(): int(n) for name, n in calls.items()}


def change(before, after):
    result = {name: round(n - before.get(name, 0), 1) for name, n in after.items()}
    if any(n < 0 for n in result.values()):
        sys.exit("a total went down: the mount or its Sandbox was restarted between the two")
    return result


def main(paths):
    if len(paths) not in (2, 4):
        sys.exit(__doc__)
    (before, kinds_before), (after, kinds_after) = snapshot(paths[0]), snapshot(paths[1])
    if len(paths) == 4:
        kinds_before, kinds_after = nfs(paths[2]), nfs(paths[3])
    kinds = {name: n for name, n in change(kinds_before, kinds_after).items() if n}
    result = {}
    if kinds_after:
        result = {"kernel_requests": sum(kinds.values()), "kernel_requests_by_type": kinds}
    print(json.dumps({**result, **change(before, after)}, indent=2))


if __name__ == "__main__":
    main(sys.argv[1:])
