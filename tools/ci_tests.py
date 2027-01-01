"""Which tests each tier takes. `tools/run_tests.py` builds and runs them
(docs/develop/test-speed.md, owner, 2026-12-28).

  quick    the tests of the parts that changed, each under `SLOW_SECONDS`, and the
           few of `BASIC` that look at the whole product
  default  every test but the load tests
  load     the tests marked `#[ignore = "load: ..."]`

The tests that mount FUSE or need root belong to these tiers too, and run apart
(`run_tests.py <tier> --mount`): see `mount_targets`.

A test is `(package, program, test)`. In a list, `(package, program)` is all of a program
and `(package, program, module)` all of a module.
"""

import functools
import json
import os
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


def table(lines):
    """A list of tests, one a line, its parts apart by a space."""
    return {tuple(line.split()) for line in lines.strip().splitlines()}


LINUX_ONLY = '#![cfg(target_os = "linux")]'
# These need root for a mount, a device, a user or a network of their own, or to make a
# real Sandbox. A test that is renamed says "not root" again, and its run is INCOMPLETE.
ROOT_TARGETS = table(
    """
    layerfs-api backup older_file
    layerfs-api inspect sandbox_files::a_namespaces_sandbox_s_roots_offer_its_root_which_its_machine_reads
    layerfs-api worker_upgrade_engine needs_w1_an_old_backup_is_refused_by_name
    layerfs-cli host_worker peer::a_foreign_uid_receives_no_worker_hello
    layerfs-cli host_worker_load writes::a_write_past_the_free_space_is_a_definite_capacity_refusal
    layerfs-cli live_workspace
    layerfs-daemon application daemon_slots::reserved_slot_detaches_live_fuse_with_all_32_connections_held
    layerfs-daemon daemon_cases broken_workspace_isolation::single_broken_workspace_isolates_peers_new_mounts_and_store_file_calls
    layerfs-inspect doctor_747
    layerfs-inspect doctor_store_session postgresql_reopens_after_idle_connections_end
    layerfs-inspect reads files::a_mount_under_the_home_is_listed_from_the_table_and_never_entered
    layerfs-inspect reads files::what_is_not_a_file_or_folder_of_the_home_is_refused
    layerfs-sandbox full_pool recovery_detaches_live_fuse_while_pool_and_daemon_are_full
    layerfs-sandbox kernel_application
    layerfs-sandbox kernel_commit
    layerfs-sandbox kernel_mount_routes
    layerfs-sandbox local confined::a_special_file_is_refused_and_a_fifo_is_never_waited_on
    layerfs-sandbox local confined::the_mount_table_names_mounts_and_an_open_never_crosses_onto_one
    layerfs-sandbox local stuck_daemon
    layerfs-sandbox namespaces
    layerfs-sandbox network_kernel
    layerfs-sandbox observed_application
    layerfs-store backup load_stop::a_load_failure_after_a_stop_keeps_its_own_cause
    """
)
# These check one thing as an ordinary user and another as root: both halves run them.
BOTH_HALVES = table(
    """
    layerfs-api project_init install
    layerfs-api worker_upgrade_cancel backup_restore_install_advances_op_and_lock_waits_wake_on_stop
    layerfs-cli host_worker calls::idle_host_worker_yields_to_overwrite_backup_restore_and_foreign_lease_blocks
    layerfs-inspect reads root_files::a_sandbox_s_root_is_read_through_its_init_with_what_layerfs_keeps_restricted
    layerfs-store-service store install_directory
    """
)
# A test that takes this many seconds or more is left out of the quick tier.
# Lower it for a shorter one.
SLOW_SECONDS = 0.5
# `<package>\t<program>\t<test>\t<seconds>`, one line for each test of `SLOW_SECONDS`
# or more, as `run_tests.py --record` writes them.
SECONDS = ROOT / "tools" / "test_seconds.tsv"
# A load test carries this in its source, so no run takes it unless asked to.
LOAD_MARK = '#[ignore = "load:'
# What every quick run takes, whatever changed: save, read, merge, publish and
# remove, a Workspace served over NFS, a backup, the command, and a Commit whose
# connection or answer is lost. Those of `SLOW_SECONDS` or more are here because a
# fault in them can lose data.
BASIC = table(
    """
    layerfs-content filesystem construction::a_tiny_tree_is_created_and_read_back_exactly
    layerfs-content filesystem hardlinks::a_child_moved_out_of_a_removed_subtree_survives
    layerfs-persistence sqlite publication::canonical_save_read_reuse_and_persisted_reservations_survive_reopen
    layerfs-persistence sqlite_compact compact::retained_history_and_its_objects_survive_a_rebuild
    layerfs-persistence postgresql stale_lists::a_base_measured_elsewhere_is_refused
    layerfs-persistence postgresql stale_lists::damage::a_ring_of_two
    layerfs-store-service commit live_merge::a_merge_with_no_overlap_publishes_and_installs
    layerfs-store-service commit live_merge::touched_file_is_not_truncated_by_a_merge
    layerfs-store-service commit publish_expected_base::a_stale_base_publish_is_refused_and_main_is_unchanged
    layerfs-store-service commit publish_expected_base::publishing_a_merged_branch_is_a_fast_forward
    layerfs-store-service commit refused_again::a_refused_commit_made_again_keeps_every_change
    layerfs-store-service commit sealed_unlink::an_edited_file_saved_over_after_the_capture_is_committed_as_edited
    layerfs-store-service commit_abort_release release_faults::slot_release_held_while_another_service_reserves
    layerfs-store-service commit_fault drop::a_connection_dropped_at_any_message_of_a_warm_commit
    layerfs-store-service commit_fused held::large_files_beside_small_ones_commit_fused
    layerfs-store-service history_round_trips versions::a_damaged_version_refuses_only_where_the_walk_reaches_it
    layerfs-store-service merge paths::a_merge_names_its_paths_without_listing_the_tree
    layerfs-store-service merge root_oracle::merged_roots_of_every_rule_case
    layerfs-daemon store commit::a_lost_acknowledgement_has_no_second_install
    layerfs-daemon store commit::a_lost_request_does_not_reopen_admission
    layerfs-daemon store commit::later_mutation_survives_capture_publication_and_known_install
    layerfs-daemon store concurrent_commits::stale_workspace_commits_of_different_files_all_publish
    layerfs-daemon store concurrent_commits::stale_workspace_commits_of_one_file_give_one_conflict
    layerfs-nfs export read_only::a_committed_branch_reads_completely_over_nfs
    layerfs-api backup unchanged::an_unchanged_create_skips_only_a_clean_copy
    layerfs-api project family::init_files_branches_move_and_remove
    layerfs-cli command_line agent_reads::a_publication_shows_the_message_of_the_commit_it_published
    layerfs-cli command_line file_tools::cp_from_main_takes_a_whole_file_that_one_read_would_cut
    layerfs-cli command_line file_tools::two_writers_of_one_path_are_refused_by_the_path_guards
    layerfs-cli command_line history_reads::a_fork_of_a_task_branch_lists_only_its_own_commits
    """
)


# What a test program reads: 1 takes every step of the tests that take a fixed list of
# theirs (core/crates/layerfs-storage/tests/support/take.rs, which says why).
ALL_STEPS = "LAYERFS_TEST_ALL_STEPS"


def recorded():
    """`{(package, program, test): seconds}` of tools/test_seconds.tsv."""
    rows = [line.split("\t") for line in SECONDS.read_text().splitlines()]
    return {tuple(key): float(took) for *key, took in rows}


# The tests that need a fault switch in the product, and the cargo feature that builds it:
# what `run_tests.py default --fault` runs.
FAULT_TESTS = {
    ("layerfs-api", "worker_fault"): "layerfs-api/worker-fault",
    ("layerfs-cli", "host_worker", "uncertain"): "layerfs-api/worker-fault",
    (
        "layerfs-cli",
        "host_worker_writes",
        "postgresql::a_postgresql_file_attempt_resolves_after_the_head_moves",
    ): "layerfs-api/worker-fault",
    ("layerfs-cli", "stage_stop"): "layerfs-cli/store-fault",
    ("layerfs-cli", "store_process", "backup_kill"): "layerfs-cli/store-fault",
    ("layerfs-daemon", "daemon_fault"): "layerfs-daemon/daemon-fault",
    ("layerfs-daemon", "daemon_fault_fuse"): "layerfs-daemon/daemon-fault",
    ("layerfs-persistence", "store_fault"): "layerfs-persistence/store-fault",
    ("layerfs-sandbox", "lifecycle", "destroy"): "layerfs-sandbox/sandbox-fault",
    ("layerfs-sandbox", "namespaces", "destroy_fault"): "layerfs-sandbox/sandbox-fault",
    ("layerfs-storage", "save", "trial_fault"): "layerfs-storage/trial-fault",
    ("layerfs-store", "export_race"): "layerfs-store/store-fault",
    ("layerfs-store", "store_fault"): "layerfs-store/store-fault",
}


def metadata():
    words = ["cargo", "+1.85.1", "metadata", "--no-deps", "--format-version=1"]
    return json.loads(subprocess.run(words, cwd=ROOT, check=True, capture_output=True, text=True).stdout)


def test_targets(meta):
    """Yield (package, target, source path) for every integration test target."""
    for package in meta["packages"]:
        # The owner leaves the JavaScript API out of every tier.
        if package["name"] == "layerfs-node":
            continue
        for target in package["targets"]:
            if "test" in target["kind"]:
                yield package["name"], target["name"], Path(target["src_path"])


def mount_targets(meta):
    """`ROOT_TARGETS`, and what of the daemon's tests is Linux-only: they mount FUSE. In a
    program that joins portable and Linux-only modules it is each of these modules."""
    found = set(ROOT_TARGETS)
    for package, name, root in test_targets(meta):
        if package == "layerfs-daemon":
            linux = {path[:-2] for file, (path, _) in sources(root).items() if LINUX_ONLY in text_of(file).splitlines()}
            found |= {(package, name)} if "" in linux else {(package, name, path) for path in linux if "::" not in path}
    return sorted(found)


def slow_tests(meta):
    """The tests of `SLOW_SECONDS` or more, without those that run with `--mount`."""
    mount = set(mount_targets(meta))
    return sorted(key for key, took in recorded().items() if took >= SLOW_SECONDS and not among(key, mount))


def among(key, keys):
    """Whether the test `key` is one of `keys`, or in a program or a module of `keys`."""
    return key in keys or key[:2] in keys or (key[0], key[1], key[2].split("::")[0]) in keys


CFG = re.compile(r"#!\[cfg\((.*?)\)\]", re.DOTALL)
TEST = re.compile(r"((?:#\[[^\]]*\]\s*|//[^\n]*\n\s*)*)(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?fn (\w+)")
MODULE = re.compile(r"((?:#\[[^\]]*\]\s*|//[^\n]*\n\s*)*)(?:pub(?:\([^)]*\))?\s+)?mod\s+(\w+)\s*;")
# A path in the text of a test: `"../sql/schema.sql"`, `"/tests/data/x.json"`, `"list.txt"`.
NAMED = re.compile(r'"/?((?:[\w.@+-]+/)+[\w.@+-]+|[\w-]+\.\w+)"')


@functools.cache
def text_of(file):
    return file.read_text() if file.is_file() else None


@functools.cache
def sources(root):
    """`{file: (module path, conditions)}` of the Rust files the program at `root` is made
    of. The conditions are the text of the `cfg` of this file, of the program, and on the `mod`
    lines that lead here."""
    found, todo = {}, [(root, "", root.parent, " ".join(CFG.findall(text_of(root) or "")))]
    while todo:
        file, path, folder, above = todo.pop()
        text = text_of(file)
        if file in found or text is None:
            continue
        found[file] = path, " ".join([above, *CFG.findall(text)])
        for attributes, name in MODULE.findall(text):
            inside, conditions = f"{path}{name}::", f"{above} {attributes}"
            if elsewhere := re.search(r'#\[path\s*=\s*"([^"]+)"', attributes):
                child = Path(os.path.normpath(file.parent / elsewhere[1]))
                todo.append((child, inside, child.parent, conditions))
            else:
                todo += [
                    (folder / child, inside, folder / name, conditions) for child in (f"{name}.rs", f"{name}/mod.rs")
                ]
        for part in re.findall(r'\binclude!\("([^"]+)"\)', text):
            todo.append((Path(os.path.normpath(file.parent / part)), path, folder, above))
    return found


@functools.cache
def named(file, crate):
    """The files and folders of the repository that the text of `file` names."""
    found = set()
    for text in set(NAMED.findall(text_of(file))):
        # a bare name (`README.md`) is a file beside the test or in its crate
        for base in (file.parent, crate, ROOT) if "/" in text else (file.parent, crate):
            path = Path(os.path.normpath(base / text))
            if (
                path != ROOT
                and path.is_relative_to(ROOT)
                and path.exists()
                and path not in crate.parents
                and path != crate
            ):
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
    for package, name, root in test_targets(meta):
        for file, (path, _) in sources(root).items():
            if LOAD_MARK in text_of(file):
                found |= {(package, name, path + test) for marks, test in tests_of(text_of(file)) if LOAD_MARK in marks}
    return sorted(found)


# A comment, a text or a character: the first of them that starts holds the others.
LITERAL = re.compile(r"""//[^\n]*|/\*.*?\*/|r(#*)".*?"\1|"(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])'""", re.DOTALL)


def tests_of(text):
    """`(attributes, name)` of every test in the source `text`, but not of an example in a string or a comment."""
    # an empty comment stays in its place: it can stand between a test and its attributes
    empty = {"/": "//"}
    code = LITERAL.sub(lambda one: empty.get(one[0][0], '""') if "#[test]" in one[0] else one[0], text)
    return [(attributes, name) for attributes, name in TEST.findall(code) if "#[test]" in attributes]


def excuse(conditions, fault):
    """What the text of these `cfg` asks for that this build does not have, or None. It goes by
    the words alone, but for an `any(..)` that names this system: that one is met."""
    here = "macos" if sys.platform == "darwin" else "linux"
    # a comment, and what is compiled and only marked with `ignore`, leaves nothing out
    conditions = re.sub(r"//[^\n]*|cfg_attr\([^\]]*\)", "", conditions)
    conditions = re.sub(rf'(?<!not\()any\([^()]*target_os = "{here}"[^()]*\)', "", conditions)
    if fault:
        conditions = re.sub(r'feature = "[\w-]+-fault"', "", conditions)
    if "-fault" in conditions:
        return "a fault switch (`default --fault`)"
    other = ("linux",) if sys.platform == "darwin" else ("macos", 'not(target_os = "linux")')
    return "another system or cargo feature" if any(word in conditions for word in (*other, "feature")) else None


def not_compiled(meta, names, fault=False):
    """`{excuse: tests}` of the tests in the source that the built programs `names`
    (`{(package, program): its tests}`) do not have. Under None, nothing excuses them. A test
    that a macro writes is not seen."""
    left = {}
    for package, name, root in test_targets(meta):
        there = names.get((package, name))
        for file, (path, conditions) in sources(root).items() if there is not None else ():
            for attributes, test in tests_of(text_of(file)):
                # a macro can put its tests in modules of its own
                if not any(
                    one.startswith(path) and one.endswith(test) and one.split("::")[-1] == test for one in there
                ):
                    left.setdefault(excuse(f"{conditions} {attributes}", fault), []).append(
                        (package, name, path + test)
                    )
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
            any(self.takes(key) for key in FAULT_TESTS)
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
        return None, lambda key: key not in load
    names = {key[:2] for key in BASIC}
    names |= {(package, name) for package, name, _ in test_targets(meta) if change.takes((package, name, ""))}
    return sorted(names), lambda key: key in BASIC or change.takes(key) and key not in load and key not in slow
