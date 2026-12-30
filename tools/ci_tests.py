#!/usr/bin/env python3
"""Which tests run when. `tools/run_tests.py` builds and runs a tier; this file picks
its tests (docs/develop/test-speed.md, owner, 2026-12-28).

  quick    after each edit: the tests of the parts that changed, each under
           `SLOW_SECONDS`, and the few of `BASIC` that look at the whole product
  default  once before a merge: every test but the load tests. Of the slow ones
           (tools/test_seconds.tsv) the modules in `TURNED`, and the steps, sizes
           and seeds inside the sweeps, take turns (`LAYERFS_TEST_TURN`)
  load     off by default, before a release: the tests marked
           `#[ignore = "load: ..."]`, which need heavy load or a fast machine.
           A test that would notice lost or wrong data is never one of them

The tests that mount FUSE belong to these tiers too. They need /dev/fuse and
root, so they run apart, in a container (`run_tests.py <tier> --mount`): the
daemon targets and the control and doctor targets that are Linux-only
(`#![cfg(target_os = "linux")]`).

Usage (from the repository root):
  ci_tests.py filter quick|default|load   nextest filterset expression; load also
                                     needs `--run-ignored only`, quick reads the
                                     changed paths on stdin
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

import functools
import json
import os
import re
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
# These need root for a mount, a device, a user or a network of their own, or to make a
# real Sandbox. A test that is renamed says "not root" again, and its run is INCOMPLETE.
ROOT_TARGETS = [
    ("layerfs-api", "backup", "older_file"),
    ("layerfs-api", "inspect", "sandbox_files::a_namespaces_sandbox_s_roots_offer_its_root_which_its_machine_reads"),
    ("layerfs-api", "worker_upgrade_engine", "needs_w1_an_old_backup_is_refused_by_name"),
    ("layerfs-cli", "host_worker", "peer::a_foreign_uid_receives_no_worker_hello"),
    ("layerfs-cli", "host_worker_load", "writes::a_write_past_the_free_space_is_a_definite_capacity_refusal"),
    ("layerfs-daemon", "application", "daemon_slots::reserved_slot_detaches_live_fuse_with_all_32_connections_held"),
    ("layerfs-inspect", "reads", "files::a_mount_under_the_home_is_listed_from_the_table_and_never_entered"),
    ("layerfs-inspect", "reads", "files::what_is_not_a_file_or_folder_of_the_home_is_refused"),
    ("layerfs-sandbox", "local", "confined::a_special_file_is_refused_and_a_fifo_is_never_waited_on"),
    ("layerfs-sandbox", "local", "confined::the_mount_table_names_mounts_and_an_open_never_crosses_onto_one"),
    ("layerfs-sandbox", "local", "stuck_daemon"),
    ("layerfs-sandbox", "namespaces"),
    ("layerfs-sandbox", "network_kernel"),
    ("layerfs-store", "backup", "load_stop::a_load_failure_after_a_stop_keeps_its_own_cause"),
]
# These check one thing as an ordinary user and another as root: both halves run them.
BOTH_HALVES = [
    ("layerfs-api", "project_init", "install"),
    ("layerfs-api", "worker_upgrade_cancel", "backup_restore_install_advances_op_and_lock_waits_wake_on_stop"),
    ("layerfs-cli", "host_worker", "calls::idle_host_worker_yields_to_overwrite_backup_restore_and_foreign_lease_blocks"),
    ("layerfs-inspect", "reads", "root_files::a_sandbox_s_root_is_read_through_its_init_with_what_layerfs_keeps_restricted"),
    ("layerfs-store-service", "store", "install_directory"),
]
# The doctor's #747 reproduction mounts a Workspace in the kernel through a
# real daemon `Service` and mounts fusectl as the control mount targets do: it
# needs /dev/fuse and root, which only the mount lane's container gives.
INSPECT_PACKAGE = "layerfs-inspect"
INSPECT_MOUNT_TARGETS = {"doctor_747"}

# A test that takes this many seconds or more is left out of the quick tier.
# Lower it for a shorter one.
SLOW_SECONDS = 0.5
# `<package>\t<binary>\t<test>\t<seconds>`, one line per test of `SLOW_SECONDS`
# or more; `record` writes it.
SECONDS = ROOT / "tools" / "test_seconds.tsv"
# A load test carries this in its source, so no run takes it unless asked to.
LOAD_MARK = '#[ignore = "load:'
# What every quick run takes, whatever changed: save, read, merge, publish and
# remove, a Workspace served over NFS, a backup, the command, and a Commit whose
# connection or answer is lost. Those of `SLOW_SECONDS` or more are here because a
# fault in them can lose data.
BASIC = {
    ("layerfs-content", "filesystem", "construction::a_tiny_tree_is_created_and_read_back_exactly"),
    ("layerfs-content", "filesystem", "hardlinks::a_child_moved_out_of_a_removed_subtree_survives"),
    ("layerfs-persistence", "sqlite", "publication::canonical_save_read_reuse_and_persisted_reservations_survive_reopen"),
    ("layerfs-persistence", "sqlite_compact", "compact::retained_history_and_its_objects_survive_a_rebuild"),
    ("layerfs-persistence", "postgresql", "stale_lists::a_base_measured_elsewhere_is_refused"),
    ("layerfs-persistence", "postgresql", "stale_lists::damage::a_ring_of_two"),
    ("layerfs-store-service", "commit", "live_merge::a_merge_with_no_overlap_publishes_and_installs"),
    ("layerfs-store-service", "commit", "live_merge::touched_file_is_not_truncated_by_a_merge"),
    ("layerfs-store-service", "commit", "publish_expected_base::a_stale_base_publish_is_refused_and_main_is_unchanged"),
    ("layerfs-store-service", "commit", "publish_expected_base::publishing_a_merged_branch_is_a_fast_forward"),
    ("layerfs-store-service", "commit", "refused_again::a_refused_commit_made_again_keeps_every_change"),
    ("layerfs-store-service", "commit", "sealed_unlink::an_edited_file_saved_over_after_the_capture_is_committed_as_edited"),
    ("layerfs-store-service", "commit_abort_release", "release_faults::slot_release_held_while_another_service_reserves"),
    ("layerfs-store-service", "commit_fault", "drop::a_connection_dropped_at_any_message_of_a_warm_commit"),
    ("layerfs-store-service", "commit_fused", "held::large_files_beside_small_ones_commit_fused"),
    ("layerfs-store-service", "history_round_trips", "versions::a_damaged_version_refuses_only_where_the_walk_reaches_it"),
    ("layerfs-store-service", "merge", "paths::a_merge_names_its_paths_without_listing_the_tree"),
    ("layerfs-store-service", "merge", "root_oracle::merged_roots_of_every_rule_case"),
    ("layerfs-daemon", "store", "commit::a_lost_acknowledgement_has_no_second_install"),
    ("layerfs-daemon", "store", "commit::a_lost_request_does_not_reopen_admission"),
    ("layerfs-daemon", "store", "commit::later_mutation_survives_capture_publication_and_known_install"),
    ("layerfs-daemon", "store", "concurrent_commits::stale_workspace_commits_of_different_files_all_publish"),
    ("layerfs-daemon", "store", "concurrent_commits::stale_workspace_commits_of_one_file_give_one_conflict"),
    ("layerfs-nfs", "export", "read_only::a_committed_branch_reads_completely_over_nfs"),
    ("layerfs-api", "backup", "unchanged::an_unchanged_create_skips_only_a_clean_copy"),
    ("layerfs-api", "project", "family::init_files_branches_move_and_remove"),
    ("layerfs-cli", "command_line", "agent_reads::a_publication_shows_the_message_of_the_commit_it_published"),
    ("layerfs-cli", "command_line", "file_tools::cp_from_main_takes_a_whole_file_that_one_read_would_cut"),
    ("layerfs-cli", "command_line", "file_tools::two_writers_of_one_path_are_refused_by_the_path_guards"),
    ("layerfs-cli", "command_line", "history_reads::a_fork_of_a_task_branch_lists_only_its_own_commits"),
}


# How many turns take every case, as `TURNS` in the tests' own helper
# (core/crates/layerfs-storage/tests/support/turn.rs, which says why).
TURNS = 5
# Modules whose slow tests are one check on many states or random orders: a
# default run takes a turn of their tests, the next run the next.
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
# and the tiers run the rest; build and run each group alone, with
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

# Tests in programs that also build without the feature they need: (package, binary)
# or (package, binary, module), and the feature. With the `-fault` ones of `FEATURED`
# they are what `run_tests.py default --fault` runs.
FAULT_TESTS = {
    ("layerfs-cli", "host_worker", "uncertain"): "layerfs-api/worker-fault",
    ("layerfs-cli", "host_worker_writes", "postgresql"): "layerfs-api/worker-fault",
    ("layerfs-cli", "store_process", "backup_kill"): "layerfs-cli/store-fault",
    ("layerfs-daemon", "accept_w2_469_pr4_fuse"): "layerfs-daemon/daemon-fault",
    ("layerfs-sandbox", "lifecycle", "destroy"): "layerfs-sandbox/sandbox-fault",
    ("layerfs-sandbox", "namespaces", "lifecycle"): "layerfs-sandbox/sandbox-fault",
}


def fault_tests():
    """`{key: feature}` of every test that needs a fault switch in the product."""
    gated = {key: f"{key[0]}/{feature}" for key, (feature, _) in FEATURED.items() if feature.endswith("-fault")}
    return gated | FAULT_TESTS


def metadata():
    out = subprocess.run(
        ["cargo", "+1.85.1", "metadata", "--manifest-path", str(MANIFEST), "--no-deps", "--format-version", "1"],
        check=True,
        capture_output=True,
        text=True,
    ).stdout
    return json.loads(out)


def test_targets(meta):
    """Yield (package, target, source path) for every integration test target."""
    for package in meta["packages"]:
        # The owner leaves the JavaScript API out of every tier.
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
    found = [*ROOT_TARGETS]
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


def slow_tests(meta):
    """The tests of `SLOW_SECONDS` or more, without the mount tests, which run apart,
    and the JavaScript API, which is in no tier (owner)."""
    mount = set(mount_targets(meta))
    return sorted(
        key
        for key, took in recorded().items()
        if took >= SLOW_SECONDS and key[0] != "layerfs-node" and not among(key, mount)
    )


def among(key, keys):
    """Whether test `key` is one of `keys`, or belongs to one of the binaries or modules in it."""
    return key in keys or key[:2] in keys or (key[0], key[1], key[2].split("::")[0]) in keys


MODULE = re.compile(r"((?:#\[[^\]]*\]\s*|//[^\n]*\n\s*)*)(?:pub(?:\([^)]*\))?\s+)?mod\s+(\w+)\s*;")
# A path in the text of a test: `"../sql/schema.sql"`, `"/tests/data/x.json"`, `"list.txt"`.
NAMED = re.compile(r'"/?((?:[\w.@+-]+/)+[\w.@+-]+|[\w-]+\.\w+)"')


@functools.lru_cache(maxsize=None)
def text_of(file):
    return file.read_text() if file.is_file() else None


@functools.lru_cache(maxsize=None)
def sources(root):
    """`{file: module path}` of the Rust files the program at `root` is made of."""
    found, todo = {}, [(root, "", root.parent)]
    while todo:
        file, path, folder = todo.pop()
        text = text_of(file)
        if file in found or text is None:
            continue
        found[file] = path
        for attributes, name in MODULE.findall(text):
            elsewhere = re.search(r'#\[path\s*=\s*"([^"]+)"', attributes)
            if elsewhere:
                child = Path(os.path.normpath(file.parent / elsewhere[1]))
                todo.append((child, f"{path}{name}::", child.parent))
            else:
                todo.append((folder / f"{name}.rs", f"{path}{name}::", folder / name))
                todo.append((folder / name / "mod.rs", f"{path}{name}::", folder / name))
        for part in re.findall(r'\binclude!\("([^"]+)"\)', text):
            todo.append((Path(os.path.normpath(file.parent / part)), path, folder))
    return found


@functools.lru_cache(maxsize=None)
def named(file, crate):
    """The files and folders of the repository that the text of `file` names: what a
    test includes or reads."""
    found = set()
    for text in set(NAMED.findall(text_of(file))):
        # a bare name (`README.md`) is a file beside the test or in its crate
        for base in (file.parent, crate, ROOT) if "/" in text else (file.parent, crate):
            path = Path(os.path.normpath(base / text))
            if path != ROOT and path.is_relative_to(ROOT) and path.exists() and path not in crate.parents and path != crate:
                found.add(path)
    return found


def reach(meta):
    """`{(package, binary): files and folders}` that each test program is made of or names."""
    crates = {package["name"]: Path(package["manifest_path"]).parent for package in meta["packages"]}
    found = {}
    for package, name, source in test_targets(meta):
        files = sources(source)
        found[(package, name)] = set(files).union(*(named(file, crates[package]) for file in files))
    return found


def load_tests(meta):
    """The tests that carry `LOAD_MARK`."""
    found = set()
    for package, name, source in test_targets(meta):
        for file, path in sources(source).items():
            text = text_of(file)
            for at in re.finditer(re.escape(LOAD_MARK), text):
                found.add((package, name, path + re.search(r"\bfn (\w+)", text[at.end() :])[1]))
    return sorted(found)


TEST = re.compile(r"((?:#\[[^\]]*\]\s*|//[^\n]*\n\s*)*)(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?fn (\w+)")
CFG = re.compile(r"#!\[cfg\((.*?)\)\]", re.DOTALL)
# What a condition names, and what is missing here then.
LEFT_OUT = (
    ("-fault", "a fault switch"),
    ("macos", "a Mac"),
    ('not(target_os = "linux")', "a Mac"),
    ("linux", "Linux"),
    ("feature", "another cargo feature"),
)


# A comment, a text or a character: the first of them that starts holds the others.
LITERAL = re.compile(r"""//[^\n]*|/\*.*?\*/|r(#*)".*?"\1|"(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])'""", re.DOTALL)
SWITCH = re.compile(r'feature = "[\w-]+-fault"')


def tests_of(text):
    """`(attributes, name)` of every test in the source `text`, but not of an example in a string."""
    code = LITERAL.sub(lambda one: '""' if "#[test]" in one[0] and one[0][0] != "/" else one[0], text)
    return [(attributes, name) for attributes, name in TEST.findall(code) if "#[test]" in attributes]


def not_compiled(meta, names, fault=False):
    """`{reason: tests}` of the tests in the source of the programs `names`
    (`{(package, binary): its tests}`) that these programs do not have: `cfg` left
    them out, or None, nothing says why. In a build with the `fault` switches these are
    no reason. Reads text: a test that a macro writes is not counted, and a reason is
    found by its words, so it can be the wrong one."""
    left, here = {}, {"linux": "Linux", "darwin": "a Mac"}.get(sys.platform)
    for package, name, root in test_targets(meta):
        if (package, name) not in names:
            continue
        there = {}
        for one in names[(package, name)]:
            there.setdefault(one.split("::")[-1], []).append(one)
        whole, above = " ".join(CFG.findall(text_of(root))), {}
        for file, path in sources(root).items():
            text = text_of(file)
            above |= {f"{path}{module}::": marks + above.get(path, "") for marks, module in MODULE.findall(text)}
            for attributes, test in tests_of(text):
                if any(one.startswith(path) for one in there.get(test, ())):
                    continue
                why = " ".join([whole, above.get(path, ""), *CFG.findall(text), attributes])
                why = SWITCH.sub("", why) if fault else why
                reason = next((reason for says, reason in LEFT_OUT if says in why and reason != here), None)
                left.setdefault(reason, []).append((package, name, path + test))
    return left


# Nothing here is built. A test that reads one of these files still runs.
DOCUMENTS = {".git", ".github", ".claude", ".agents", "docs", "perf", "plugins", "skills", "LICENSE"}


class Change:
    """What the quick tier takes for a set of changed paths, and why."""

    def __init__(self, paths, meta):
        self.packages, self.programs = {}, {}  # each with the paths that bring it in
        self.everything, self.tools, self.nothing, self.bindings = [], [], [], []
        self.switched = {p["name"] for p in meta["packages"] if any(name.endswith("-fault") for name in p["features"])}
        crates = {Path(p["manifest_path"]).parent.relative_to(ROOT).as_posix(): p["name"] for p in meta["packages"]}
        reached = reach(meta)
        for path in sorted(set(paths)):
            self.place(path, crates, reached)

    def place(self, path, crates, reached):
        file = ROOT / path
        users = [key for key, files in reached.items() if file in files or any(up in files for up in file.parents)]
        for key in users:
            self.programs.setdefault(key, []).append(path)
        parts = path.split("/")
        package = crates.get("/".join(parts[:3]))
        words = file.suffix == ".md"
        if package == "layerfs-node" or parts[0] == "api" and parts[1] in {"cli", "mcp", "node", "scripts"}:
            self.bindings.append(path)
        elif package and not words:
            # a test file brings in the programs that load it; one that is gone, or that
            # no program names, and every other file of the part bring in the part
            if parts[3] != "tests" or not users:
                self.packages.setdefault(package, []).append(path)
        elif parts[0] == "tools" or path in {"install.sh", "ruff.toml"}:
            self.tools.append(path)
        elif words or parts[:2] == ["core", "docs"] or parts[0] in DOCUMENTS:
            if not users:
                self.nothing.append(path)
        elif not users or path in {"Cargo.toml", "Cargo.lock"}:
            self.everything.append(path)

    def reaches_faults(self):
        """Whether a part that has a fault switch or a test of one changed, or what runs them."""
        runs_them = ("tools/run_tests.py", "tools/ci_tests.py", "tools/test_container")
        return (
            any(self.takes(key) for key in fault_tests())
            or bool(self.switched & set(self.packages))
            or any(path.startswith(runs_them) for path in self.tools)
        )

    def takes(self, key):
        return bool(self.everything) or key[0] in self.packages or key[:2] in self.programs


def picked(tier, meta, change=None):
    """`(binaries to build or None for all, whether a test is in the tier)`. Mount
    tests are in it as well: whoever runs the tier runs them apart."""
    load, slow = set(load_tests(meta)), set(slow_tests(meta))
    if tier == "load":
        return sorted({key[:2] for key in load}), lambda key: key in load
    if tier == "default":
        later = slow - set(due(slow, turn()))
        return None, lambda key: key not in load and key not in later
    if tier != "quick":
        raise SystemExit(f"unknown tier {tier!r}: quick, default or load")
    names = {key[:2] for key in BASIC}
    names |= {(package, name) for package, name, _ in test_targets(meta) if change.takes((package, name, ""))}
    return sorted(names), lambda key: key in BASIC or change.takes(key) and key not in load and key not in slow


def missing_listed(meta):
    """Listed binaries that no longer exist. A test that was renamed or removed
    is no error: its line selects nothing until the next `record`."""
    known = {(package, name) for package, name, _ in test_targets(meta)}
    known |= {(package["name"], "-") for package in meta["packages"]}
    halves = {key for key in [*ROOT_TARGETS, *BOTH_HALVES, *fault_tests()] if len(key) == 3}
    listed = set(recorded()) | BASIC | set(fault_tests()) | set(FEATURED) | set(ROOT_TARGETS) | set(BOTH_HALVES)
    gone = {key[:2] for key in listed} - known
    # but these choose the run that takes a test, and what they miss says nothing
    for package, name, root in test_targets(meta):
        mine = {key for key in halves if key[:2] == (package, name)}
        there = set()
        for file, path in sources(root).items() if mine else ():
            there |= {path + test for _, test in tests_of(text_of(file))}
        gone |= {key for key in mine if not any(one == key[2] or one.startswith(f"{key[2]}::") for one in there)}
    return sorted(gone)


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
    return whole if len(key) == 2 else f"({whole} & test(/^{key[2]}(::|$)/))"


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


def filter_for(tier, meta, paths=()):
    mount = ids(mount_targets(meta))
    slow = slow_tests(meta)
    if tier == "load":
        return f"({tests_filter(load_tests(meta))}) & not ({mount})"
    if tier == "default":
        later = sorted(set(slow) - set(due(slow, turn())))
        return f"not ({mount}{' | ' + tests_filter(later) if later else ''})"
    if tier != "quick":
        raise SystemExit(f"unknown tier {tier!r}: quick, default or load")
    change = Change(paths, meta)
    parts = [f"package(={name})" for name in sorted(change.packages)] + [ident(key) for key in sorted(change.programs)]
    parts = ["all()"] if change.everything else parts or ["none()"]
    return f"(({' | '.join(parts)}) & not ({mount} | {tests_filter(slow)})) | {tests_filter(BASIC)}"


def record(junit):
    """The lines of tools/test_seconds.tsv for a nextest JUnit report. The
    JavaScript API is in no tier (owner), and a program's own unit tests
    (`<package>::bin/<name>`) stay out of it."""
    lines = []
    for suite in ElementTree.parse(junit).getroot().iter("testsuite"):
        package, _, binary = suite.get("name").partition("::")
        if package == "layerfs-node" or "/" in binary:
            continue
        for case in suite.iter("testcase"):
            took = float(case.get("time"))
            if took >= SLOW_SECONDS:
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
    return module if "::" in module else f"{module}::"


def main(argv):
    if not argv:
        raise SystemExit(__doc__)
    meta = metadata()
    gone = missing_listed(meta)
    if gone and argv[0] != "record":  # which writes the list anew
        raise SystemExit(f"tests are listed of targets that no longer exist: {gone}")
    if argv[0] == "filter" and len(argv) == 2:
        print(filter_for(argv[1], meta, sys.stdin.read().splitlines() if argv[1] == "quick" else ()))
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
