"""Tests that need a different environment than the shared Rust build Sandbox.

The build helper passes the Cargo binaries on stdin. Only a whole-suite run
uses this plan. Explicit selections and the project runner always run as asked.
"""

import json
import os
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import run_tests
import test_selection

# These use Parent::admit_only. They need a Linux process without an inherited
# seccomp listener, which a LayerFS build Sandbox cannot promise.
LISTENER = test_selection.table(
    """
    layerfs-api project_init threads::thread_limit_an_import_whose_constructor_did_not_start_is_refused
    layerfs-api store threads::thread_limit_an_upgrade_whose_cancel_watcher_did_not_start_changes_nothing
    layerfs-api store threads::thread_limit_a_postgresql_upgrade_whose_cancel_watcher_did_not_start_sends_nothing
    layerfs-machine platform tool_threads::thread_limit_a_host_command_whose_stream_threads_did_not_start_runs_nothing
    layerfs-sandbox image threads::thread_limit_refused_docker_measure_fails_listing_instead_of_returning_compressed_sizes
    """
)
POSTGRES = (
    "layerfs-inspect",
    "doctor",
    "doctor_remedy_proofs::postgresql_mount_holder_preview_uses_local_owner_evidence",
)


def requirement(key, mounts):
    if test_selection.among(key, mounts) and not test_selection.among(key, test_selection.BOTH_HALVES):
        return "default --mount"
    if key == POSTGRES and not os.environ.get("LAYERFS_TEST_POSTGRES_URL"):
        return "default with an isolated PostgreSQL database"
    if key in LISTENER:
        return "default on Linux with a free seccomp listener"
    return None


def plan(binaries):
    mounts = set(test_selection.mount_targets(test_selection.metadata()))
    candidates = {k[:2] for k in mounts | LISTENER | {POSTGRES}}
    for binary, target in binaries.items():
        program = tuple(target.split("/"))
        if program not in candidates:
            continue
        exe = (test_selection.ROOT, binary)
        ignored = set(run_tests.listed(exe, "--ignored"))
        for test in run_tests.listed(exe):
            reason = requirement((*program, test), mounts)
            if reason and test not in ignored:
                yield binary, test, reason


if __name__ == "__main__":
    print(json.dumps(list(plan(json.load(sys.stdin)))))
