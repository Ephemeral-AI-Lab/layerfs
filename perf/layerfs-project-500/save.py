"""Compare two LayerFS Rust Sandboxes using their release test executables.

Run on the CLI host with the two build-target Workspace names and the two
source Commit ids. Build with cargo test --release --locked --workspace
--features layerfs-cli/tls --test save --test merge --test round_trips
--test commit --no-run in each task first. Each sample runs in its own
temporary home in that Sandbox. Redirect stdout to result.json. The controls
run first. The measurements include fixture construction and verification.
"""

import json
import shlex
import statistics
import subprocess
import sys

CASES = {
    "bindings": ("round_trips", "init_10k::sqlite_init_nested_10k"),
    "commit": ("commit", "batched_base_files::sqlite_batched_base_file_counts"),
    "merge": ("merge", "merged_twice::a_merge_done_twice_differs_only_in_its_times"),
    "waves": ("save", "overlapped_waves::several_waves_are_in_flight_at_once"),
}

# One process per observation. The Rust cases themselves check exact counts
# and roots (Init), counts (Commit), diff contents (Merge) and overlap (Save).
SAMPLE = """
import json, os, pathlib, resource, subprocess, sys, tempfile, time

program, test = sys.argv[1:]
binary, = (p for p in pathlib.Path("release/deps").glob(program + "-*") if os.access(p, os.X_OK))
with tempfile.TemporaryDirectory(dir="/tmp") as tmp:
    env = dict(os.environ, TMPDIR=tmp, LAYERFS_ROOT=tmp + "/home")
    start = time.monotonic_ns()
    p = subprocess.run([binary.resolve(), "--exact", test], cwd=tmp, env=env,
                       stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, timeout=120)
    elapsed = time.monotonic_ns() - start
    if p.returncode or "test result: ok. 1 passed;" not in p.stdout:
        sys.exit(p.stdout)
    usage = resource.getrusage(resource.RUSAGE_CHILDREN)
    print(json.dumps(dict(time_ms=elapsed / 1e6, cpu_ms=(usage.ru_utime + usage.ru_stime) * 1e3,
                          peak_memory_mb=usage.ru_maxrss / 1024)))
"""


def measure(workspace, program, test):
    command = shlex.join(["python3", "-c", SAMPLE, program, test])
    response = subprocess.check_output(["layerfs", "workspace", "exec", workspace, command, "--json"])
    result = json.loads(response)
    if result["exit_code"]:
        raise RuntimeError(result["stderr"] + result["stdout"])
    return json.loads(result["stdout"])


def compare(workspaces):
    results = {}
    for case, (program, test) in CASES.items():
        samples = []
        for order in [(0, 1), (1, 0), (0, 1)]:
            pair = [None, None]
            for side in order:
                pair[side] = measure(workspaces[side], program, test)
            samples.append(pair)
        pairs = {k: [[round(row[k], 3) for row in pair] for pair in samples] for k in samples[0][0]}
        medians = {k: list(map(statistics.median, zip(*values))) for k, values in pairs.items()}
        print(case, medians, file=sys.stderr)
        results[case] = {"test": test, **medians, "pairs": pairs}
    return results


if __name__ == "__main__":
    baseline, change, base_id, change_id = sys.argv[1:]
    report = {
        "main": base_id,
        "change": change_id,
        "environment": "Linux LayerFS Docker Sandboxes, SQLite and in-memory publication peer, no mount",
        "noise": compare([baseline, baseline]),
        "cases": compare([baseline, change]),
    }
    print(json.dumps(report, indent=2))
