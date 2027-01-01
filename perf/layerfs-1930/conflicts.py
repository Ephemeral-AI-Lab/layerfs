"""Linux, no mount. Compare the in-memory report, wire and SDK conversion.

Build the CLI and daemon with Cargo --release --locked on each side, with
a separate target directory per side. In Bash run this against each side,
adding --cfg totals to rustc only on the new side:

  d=target/release/deps
  libs=()
  for c in content protocol sandbox workspace; do
    lib=("$d"/liblayerfs_"$c"-*.rlib)
    test "${#lib[@]}" = 1 || exit 1
    libs+=(--extern "layerfs_$c=${lib[0]}")
  done
  rustc --edition 2021 -O case.rs -L dependency="$d" "${libs[@]}" -o case

Pass the two case executables and the two LayerFS Commit IDs. Run main
against itself first. The comparison writes result.json in an empty cwd.
"""

import hashlib
import json
import os
import platform
import resource
import signal
import statistics
import subprocess
import sys
from pathlib import Path


def run(exe, files, repeats):
    before = resource.getrusage(resource.RUSAGE_CHILDREN)
    output = subprocess.check_output([exe, str(files), str(repeats)], timeout=15)
    after = resource.getrusage(resource.RUSAGE_CHILDREN)
    metrics, answer = output.split(b"\n", 1)
    ns, size, peak, idle = map(int, metrics.split())
    cpu = after.ru_utime + after.ru_stime - before.ru_utime - before.ru_stime
    return answer, {
        "time_ms": ns / 1e6,
        "cpu_ms": cpu * 1000,
        "peak_memory_mb": peak / 1024,
        "idle_memory_mb": idle / 1024,
        "disk_kb": 0,
        "wire_bytes": size,
    }


def main(first, second, base, change):
    noise = os.path.samefile(first, second)
    if noise != (base == change):
        sys.exit("use identical IDs only for the same executable")
    case = {
        "goal": "time_ms",
        "env": {
            "os": platform.system(),
            "cpu": platform.machine(),
            "store": "none",
            "cache_state": "Fresh process per arm. Repeat on the same resident in-memory list, no Store or mount.",
            "warnings": ["CPU and RSS include startup and one untimed verification. RSS in MiB."],
            "executable_sha256": [hashlib.sha256(Path(exe).read_bytes()).hexdigest() for exe in (first, second)],
        },
    }
    for name, files, repeats in [("small", 32, 4000), ("large", 2048, 500), ("opposite", 1, 20000)]:
        pairs, reference = {}, None
        for reverse in (False, True, False):
            row = []
            for exe in (second, first) if reverse else (first, second):
                answer, numbers = run(exe, files, repeats)
                if reference is None:
                    reference = answer
                if answer != reference:
                    sys.exit(f"{name}: SDK refusals differ")
                row.append(numbers)
            if reverse:
                row.reverse()
            for key in row[0]:
                pairs.setdefault(key, []).append([round(arm[key], 3) for arm in row])
        summary = {key: list(map(statistics.median, zip(*values))) for key, values in pairs.items()}
        counts = {"wire_bytes": summary.pop("wire_bytes")}
        case[name] = {"files": files, "reports": repeats, "pairs": pairs, "counts": counts, **summary}
    data = {"main": base, "change": change, "cases": {"conflict_report": {"memory": case}}}
    print("| Files | Reports | Three pairs in ms | Median in ms |")
    print("|---:|---:|---|---|")
    for key in ("small", "large", "opposite"):
        row = case[key]
        print(f"| {row['files']} | {row['reports']} | {row['pairs']['time_ms']} | {row['time_ms']} |")
    if not noise:
        with Path("result.json").open("x") as out:
            json.dump(data, out, indent=2)
            out.write("\n")


if __name__ == "__main__":
    signal.alarm(115)
    main(*sys.argv[1:])
