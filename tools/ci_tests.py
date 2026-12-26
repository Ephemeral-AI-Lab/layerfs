#!/usr/bin/env python3
"""Test selection for local runs. The GitHub CI that used it was removed on
2026-12-05; the lanes below still split quick runs from slow ones.

One place decides which tests run on every change and which once per new `main`
(owner, 2026-12-26). Every lane runs from the one build of all tests.

  fast     on every change: every default (non-ignored) test outside the two
           lanes below
  nightly  once per new `main`, and on a change to the code its tests cover:
           each test of `FAST_SECONDS` or more (tools/test_seconds.tsv) but the
           few in `FAST_KEPT`; a turn of the modules in `TURNED`, and a turn
           of the steps, sizes and seeds inside the sweeps
           (`LAYERFS_TEST_TURN`). The name is the removed nightly CI run's
  mount    daemon targets and the control and doctor mount targets that are Linux-only (`#![cfg(target_os =
           "linux")]`): they mount FUSE and need /dev/fuse, SYS_ADMIN and a
           fresh container each (forced_unavailable needs fusectl unmounted)

Usage (from the repository root):
  ci_tests.py filter fast|nightly    nextest filterset expression
  ci_tests.py record JUNIT           write tools/test_seconds.tsv from the JUnit
                                     report of a nextest run of every test
  ci_tests.py mount-targets          `--test NAME` arguments for cargo
  ci_tests.py featured               one line `<package>\t<feature>\t--test NAME...`
                                     for each group of targets that are empty
                                     without a cargo feature of their package
  ci_tests.py executables            read `cargo test --no-run --message-format
                                     json` on stdin, print `<dir>\\t<exe>\\t<filter>`
                                     for each mount run: a one-file binary, or one
                                     module of an area binary

A key is `(package, binary)` or, for one module of an area binary that joins
several test files (`tests/<area>/main.rs`, #828), `(package, binary, module)`.
A module key leaves its binary in the push job's build and filters the module's
tests by name (`test(/^module::/)`); the mount lane runs each module of an area
binary on its own (libtest filter `module::`), one container and 120 s cap each.

`--test NAME` selects every package's target of that name. A name shared by two
packages (for example `postgresql` in layerfs-persistence and
layerfs-store-service) is built for both; the filter keeps each lane to its own.
"""

import json
import os
import subprocess
import sys
import time
from pathlib import Path
from xml.etree import ElementTree

ROOT = Path(__file__).resolve().parents[1]
MANIFEST = ROOT / "Cargo.toml"
LINUX_ONLY = '#![cfg(target_os = "linux")]'
MOUNT_PACKAGE = "layerfs-daemon"
# The control layer's daemon mount targets (moved from layerfs-api, #536; from
# layerfs-control to layerfs-sandbox, r5_1_actual_daemon_commit renamed
# kernel_commit, #828).
CONTROL_PACKAGE = "layerfs-sandbox"
API_MOUNT_TARGETS = {"kernel_mount_routes", "kernel_application", "observed_application", "kernel_commit"}
# The doctor's #747 reproduction mounts a Workspace in the kernel through a
# real daemon `Service` and mounts fusectl as the control mount targets do: it
# needs /dev/fuse and root, which only the mount lane's container gives.
INSPECT_PACKAGE = "layerfs-inspect"
INSPECT_MOUNT_TARGETS = {"doctor_747"}

# A test that takes this many seconds or more runs once per new `main`, not on
# every change (owner, 2026-12-26). Lower it for a shorter fast lane.
FAST_SECONDS = 0.5
# `<package>\t<binary>\t<test>\t<seconds>`, one line per test of `FAST_SECONDS`
# or more; `record` writes it.
SECONDS = ROOT / "tools" / "test_seconds.tsv"
# Slower tests that every change runs all the same, so that the parts a fault can
# lose data in keep a check there: a Commit and a slot release whose connection
# is lost, a fused Commit, stored records that would leave a file unreadable, a
# damaged version, a merge that must not list the tree.
FAST_KEPT = {
    ("layerfs-store-service", "commit_fault", "drop::a_connection_dropped_at_any_message_of_a_warm_commit"),
    ("layerfs-store-service", "commit_abort_release", "release_faults::slot_release_held_while_another_service_reserves"),
    ("layerfs-store-service", "commit_fused", "held::large_files_beside_small_ones_commit_fused"),
    ("layerfs-persistence", "postgresql", "stale_lists::a_base_measured_elsewhere_is_refused"),
    ("layerfs-persistence", "postgresql", "stale_lists::damage::a_ring_of_two"),
    ("layerfs-store-service", "history_round_trips", "versions::a_damaged_version_refuses_only_where_the_walk_reaches_it"),
    ("layerfs-store-service", "merge", "paths::a_merge_names_its_paths_without_listing_the_tree"),
}


# How many turns take every case, as `TURNS` in the tests' own helper
# (core/crates/layerfs-storage/tests/support/turn.rs, which says why).
TURNS = 5
# Modules whose slow tests are one check on many states or random orders: a
# nightly run takes a turn of their tests, the next run the next.
TURNED = {
    ("layerfs-persistence", "postgresql", "stale_lists"),
    ("layerfs-persistence", "postgresql", "random_races"),
    ("layerfs-storage", "save", "random_races"),
    ("layerfs-store-service", "ids", "interleavings"),
    ("layerfs-store-service", "postgresql", "interleave"),
}


def turn():
    """The turn of this run, from 0, or None for every case: what
    `LAYERFS_TEST_TURN` names (1 to 5, or `all`), else the day's, as in the tests."""
    named = os.environ.get("LAYERFS_TEST_TURN")
    if named is None:
        return int(time.time()) // 86_400 % TURNS
    if named == "all":
        return None
    if named not in {str(turn + 1) for turn in range(TURNS)}:
        raise SystemExit(f"LAYERFS_TEST_TURN={named}: 1 to {TURNS} or all")
    return int(named) - 1


def due(tests, now):
    """`tests` without those of a `TURNED` module that are not due in turn `now`."""
    families = {}
    for key in sorted(tests):
        families.setdefault((key[0], key[1], key[2].split("::")[0]), []).append(key)
    kept = []
    for family, keys in families.items():
        every = min(len(keys), TURNS) if family in TURNED else 1
        kept += [key for at, key in enumerate(keys) if now is None or at % every == now % every]
    return sorted(kept)


def recorded():
    """`{(package, binary, test): seconds}` of tools/test_seconds.tsv."""
    seconds = {}
    for line in SECONDS.read_text().splitlines():
        if line and not line.startswith("#"):
            package, binary, test, took = line.split("\t")
            seconds[(package, binary, test)] = float(took)
    return seconds


# (package, test target): the cargo feature of that package the target needs. Without
# it the target builds empty (`#![cfg(feature = ...)]`), or, for an area binary, the
# tests that need it are ignored (`#[cfg_attr(not(feature = ...), ignore = ...)]`)
# and both lanes run the rest; the nightly run builds and runs each group alone, with
# only that package's feature on, so no other binary is ever built with it.
# `worker-fault` is the worker's fault switches (layerfs-project#177): run seconds
# on the macOS host, 2026-11-16, of the three binaries (4.87, 3.26 and 19.16) #828
# joined into layerfs-api's one.
# `stage_stop` is the stop at every stage boundary (stopfix E1): 9.97 s as uid 0
# in a Linux container with MinIO, all 98 cases run, 2026-12-07; without the
# `LAYERFS_REMOTE_*` variables or uid 0 its backup cases say NOT_RUN.
# `export_race` is `project.export`'s staging against a concurrent sweep
# (stopfix A5): 0.06 s as uid 501 in a Linux Sandbox, 2 tests, 2026-12-08.
# layerfs-api's `machine` targets hold doctor, settle and Store move tests whose
# machine probe needs the machine adapters (without them every machine is an
# `error` and what it hosts `not_checked`): run seconds of each whole binary
# with the feature on the macOS host, no PostgreSQL, the larger of two runs,
# 2026-12-08.
FEATURED = {
    ("layerfs-api", "doctors"): ("machine", 10.21),
    ("layerfs-api", "project"): ("machine", 8.03),
    ("layerfs-api", "sandbox"): ("machine", 1.74),
    ("layerfs-api", "store"): ("machine", 6.87),
    ("layerfs-api", "worker_fault"): ("worker-fault", 27.29),
    ("layerfs-cli", "stage_stop"): ("store-fault", 9.97),
    ("layerfs-daemon", "daemon_fault"): ("daemon-fault", 0.20),
    ("layerfs-daemon", "daemon_fault_fuse"): ("daemon-fault", 0.20),
    ("layerfs-persistence", "store_fault"): ("store-fault", 0.18),
    ("layerfs-store", "export_race"): ("store-fault", 0.06),
    ("layerfs-store", "store_fault"): ("store-fault", 0.30),
    ("layerfs-storage", "trial_fault"): ("trial-fault", 14.82),
}

def metadata():
    out = subprocess.run(
        ["cargo", "+1.95.0", "metadata", "--manifest-path", str(MANIFEST), "--no-deps", "--format-version", "1"],
        check=True,
        capture_output=True,
        text=True,
    ).stdout
    return json.loads(out)


def test_targets(meta):
    """Yield (package, target, source path) for every integration test target."""
    for package in meta["packages"]:
        # The owner leaves the JavaScript API out of both CI lanes.
        if package["name"] == "layerfs-node":
            continue
        for target in package["targets"]:
            if "test" in target["kind"]:
                yield package["name"], target["name"], Path(target["src_path"])


def modules(main):
    """Yield (module path, file) for the modules of an area binary's `main.rs`:
    its sibling `<name>.rs` files and `<name>/mod.rs` folders."""
    folder = main.parent
    for file in sorted(folder.glob("*.rs")):
        if file != main:
            yield file.stem, file
    for file in sorted(folder.glob("*/mod.rs")):
        yield file.parent.name, file


def mount_targets(meta):
    """Mount keys: a whole binary whose root is Linux-only, or, in an area binary
    that joins portable and Linux-only modules (#828), each Linux-only module."""
    found = []
    for package, name, source in test_targets(meta):
        if (package == CONTROL_PACKAGE and name in API_MOUNT_TARGETS) or (
            package == INSPECT_PACKAGE and name in INSPECT_MOUNT_TARGETS
        ):
            found.append((package, name))
            continue
        if package != MOUNT_PACKAGE:
            continue
        if LINUX_ONLY in source.read_text().splitlines():
            found.append((package, name))
        elif source.name == "main.rs":
            for module, file in modules(source):
                if LINUX_ONLY in file.read_text().splitlines():
                    found.append((package, name, module))
    return sorted(found)


def nightly_tests(meta):
    """The slow tests outside the mount lane, which runs all of its own. The
    JavaScript API is in no lane (owner)."""
    mount = set(mount_targets(meta))
    return sorted(
        key
        for key, took in recorded().items()
        if took >= FAST_SECONDS
        and key not in FAST_KEPT
        and key[0] != "layerfs-node"
        and key[:2] not in mount
        and (key[0], key[1], key[2].split("::")[0]) not in mount
    )


def missing_listed(meta):
    """Listed binaries that no longer exist. A test that was renamed or removed
    is no error: its line selects nothing until the next `record`."""
    known = {(package, name) for package, name, _ in test_targets(meta)}
    known |= {(package["name"], "-") for package in meta["packages"]}
    listed = set(recorded()) | FAST_KEPT | set(FEATURED)
    return sorted({key[:2] for key in listed} - known)


def featured_groups():
    """Yield (package, feature, `--test NAME` flags) for each package and feature."""
    groups = {}
    for key, (feature, _) in FEATURED.items():
        groups.setdefault((key[0], feature), set()).add(key[:2])
    for (package, feature), pairs in sorted(groups.items()):
        yield package, feature, test_flags(pairs)


def ident(key):
    """A nextest filterset for one key: a binary, or one module of it."""
    whole = f"binary_id({key[0]}::{key[1]})"
    return whole if len(key) == 2 else f"({whole} & test(/^{key[2]}::/))"


def ids(keys):
    return " | ".join(ident(key) for key in sorted(keys))


def tests_filter(keys):
    """The filterset of single tests, one term for each binary. The binary `-`
    is the package's own unit tests."""
    binaries = {}
    for package, binary, test in keys:
        binaries.setdefault((package, binary), []).append(test)
    terms = []
    for (package, binary), tests in sorted(binaries.items()):
        name = package if binary == "-" else f"{package}::{binary}"
        terms.append(f"(binary_id({name}) & ({' | '.join(f'test(={test})' for test in sorted(tests))}))")
    return " | ".join(terms)


def filter_for(lane, meta):
    slow = tests_filter(nightly_tests(meta))
    if lane == "nightly":
        return tests_filter(due(nightly_tests(meta), turn()))
    if lane == "fast":
        return f"not ({ids(mount_targets(meta))} | {slow})"
    raise SystemExit(f"unknown lane {lane!r}: use fast or nightly")


def record(junit):
    """The lines of tools/test_seconds.tsv for a nextest JUnit report. The
    JavaScript API is in no lane (owner), and a program's own unit tests
    (`<package>::bin/<name>`) stay in the fast one."""
    lines = []
    for suite in ElementTree.parse(junit).getroot().iter("testsuite"):
        package, _, binary = suite.get("name").partition("::")
        if package == "layerfs-node" or "/" in binary:
            continue
        for case in suite.iter("testcase"):
            took = float(case.get("time"))
            if took >= FAST_SECONDS:
                lines.append(f"{package}\t{binary or '-'}\t{case.get('name')}\t{took:.1f}")
    return sorted(lines)


def test_flags(keys):
    return " ".join(f"--test {name}" for name in sorted({key[1] for key in keys}))


def executables(lines, mount, meta):
    """Yield (directory, executable, libtest filter) runs, each under its own cap.

    A one-file binary listed whole runs every test in one run. An area binary
    (`tests/<area>/main.rs`, #828) runs one module per run, whether it is listed
    whole or by module: its modules were one binary each before #828, and each
    keeps the 120 s cap and the fresh container it had then."""
    wanted = {}
    for key in mount:
        wanted.setdefault(key[:2], set())
        if len(key) == 3:
            wanted[key[:2]].add(key[2])
    whole = {key[:2] for key in mount if len(key) == 2}
    names = {Path(p["manifest_path"]): p["name"] for p in meta["packages"]}
    for line in lines:
        try:
            message = json.loads(line)
        except json.JSONDecodeError:
            continue
        if message.get("reason") != "compiler-artifact" or not message.get("executable"):
            continue
        target = message["target"]
        if "test" not in target["kind"]:
            continue
        manifest = Path(message["manifest_path"])
        binary = (names.get(manifest), target["name"])
        if binary not in wanted:
            continue
        source = Path(target.get("src_path", ""))
        if binary in whole and source.name == "main.rs":
            selected = sorted(module for module, _ in modules(source))
        elif binary in whole:
            yield manifest.parent, message["executable"], ""
            continue
        else:
            selected = sorted(wanted[binary])
        for module in selected:
            yield manifest.parent, message["executable"], module_filter(module, selected)


def module_filter(module, siblings):
    """The libtest filter that selects module `module`'s tests alone. libtest
    filters by substring, so `module::` must not also match a sibling."""
    clash = [other for other in siblings if other != module and other.endswith(module)]
    if clash:
        raise SystemExit(f"mount module filter {module}:: also selects {clash}")
    return f"{module}::"


def main(argv):
    if not argv:
        raise SystemExit(__doc__)
    meta = metadata()
    gone = missing_listed(meta)
    if gone and argv[0] != "record":  # which writes the list anew
        raise SystemExit(f"tests are listed of targets that no longer exist: {gone}")
    if argv[0] == "filter" and len(argv) == 2:
        print(filter_for(argv[1], meta))
    elif argv[0] == "record" and len(argv) == 2:
        SECONDS.write_text("\n".join(record(argv[1])) + "\n")
    elif argv[0] == "mount-targets":
        print(test_flags(mount_targets(meta)))
    elif argv[0] == "featured":
        for package, feature, flags in featured_groups():
            print(f"{package}\t{feature}\t{flags}")
    elif argv[0] == "executables":
        for directory, exe, filters in executables(sys.stdin, mount_targets(meta), meta):
            print(f"{directory}\t{exe}\t{filters}")
    else:
        raise SystemExit(__doc__)


if __name__ == "__main__":
    main(sys.argv[1:])
