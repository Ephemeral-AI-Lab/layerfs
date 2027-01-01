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

import concurrent.futures
import functools
import json
import os
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
from collections import Counter
from pathlib import Path
from typing import NamedTuple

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
    layerfs-daemon application daemon_slots::reserved_slot_detaches_live_fuse_with_all_32_connections_held
    layerfs-inspect doctor_747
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


class Fault(NamedTuple):
    package: str
    features: tuple
    binary: str
    requires: str | None
    serial: bool
    wide: bool
    tests: tuple


def fault(package, binary, *tests, features=(), requires=None, serial=False, wide=False):
    """One FAULT row: tests of one test binary of `package`, built with `features`."""
    return Fault(package, features, binary, requires, serial, wide, tests)


# layerfs-project#217: panic, crash, hang, thread-limit, and wire-fault tests on main.
# `fault` runs every admitted test individually (non-serial in parallel when --jobs > 1,
# serial isolated), counts NOT_RUN/SKIPPED/skipped: and TAP # SKIP as not_run (never passed),
# and builds with --workspace per feature profile so warm builds are reused instead of 30+ `-p` builds.
FAULT = (
    fault("layerfs-telemetry", "timer", "basic::panic_unwinds_without_a_fabricated_report", "basic::a_panic_caught_inside_the_operation_leaves_the_recording_usable"),
    fault("layerfs-storage", "encoding", "codec_frames::every_truncation_of_a_valid_frame_is_refused_without_panicking"),
    fault("layerfs-storage", "save", "trial_fault::a_trial_that_panics_fails_its_save_alone", features=("trial-fault",)),
    fault("layerfs-home", "call", "table_lock::a_table_lock_is_taken_back_from_a_holder_that_panicked"),
    fault("layerfs-cli", "command_line", "closed_streams::a_stdout_that_cannot_be_written_exits_125_without_panicking"),
    fault("layerfs-cli", "host_worker", "crash::a_killed_cli_caller_does_not_strand_the_other_nine"),
    fault("layerfs-cli", "host_worker_writes", "streamed::a_killed_worker_leaves_unsent_writes_refused_and_sent_ones_unknown"),
    fault("layerfs-cli", "exec", "cancel_worker::an_unreachable_worker_answers_unknown_and_changes_nothing"),
    fault(
        "layerfs-daemon",
        "store",
        "reader_lifecycle::a_poisoned_reader_keeps_one_original_cause_at_shutdown",
        "reader_lifecycle::a_quarantined_pool_reader_keeps_its_cause_while_mount_intent_is_released",
    ),
    fault(
        "layerfs-daemon",
        "application",
        "accept_failures::out_of_descriptors_the_daemon_keeps_serving_and_its_workspace",
        "slot_state::a_panic_in_one_holder_leaves_the_table_whole_for_the_next",
    ),
    fault(
        "layerfs-daemon",
        "application",
        "daemon_slots::concurrent_failures_do_not_deadlock_or_leak",
        "daemon_slots::no_vacant_slot_writes_the_capacity_notice",
        "daemon_slots::reserved_slot_serves_recovery_and_refuses_everything_else",
        "daemon_slots::thread_limit_a_worker_the_os_refused_closes_its_connection_before_the_hello",
        "daemon_slots::undecodable_records_do_not_consume_control_slots",
        serial=True,
    ),
    fault(
        "layerfs-fuse",
        "request",
        "dispatch::panic_drops_its_future_unlocked_keeps_the_first_cause_and_leaves_the_peer_usable",
        "dispatch::later_failures_are_counted_and_a_panicking_destructor_does_not_poison_the_lock",
    ),
    fault(
        "layerfs-vfs",
        "file",
        "read_ahead::a_fetch_after_one_that_panicked_is_made_on_another_thread",
        "read_ahead::a_panic_in_a_fetch_ends_it_for_the_reads_that_wait",
    ),
    fault(
        "layerfs-nfs",
        "export",
        "fence::a_panicking_call_fences_its_export_and_spares_another_workspace",
        "fence::a_shutdown_with_a_deadline_returns_at_it_and_a_later_one_finishes",
        "fence::shutdown_deadline_includes_release_and_concurrent_waiters_share_the_result",
        "fence::revoked_export_refuses_even_a_cached_commit",
        "fence::zero_wait_starts_cleanup_without_a_second_shutdown_or_client",
    ),
    fault("layerfs-nfs", "write", "a_release_panic_keeps_the_current_and_later_tickets"),
    fault(
        "layerfs-daemon",
        "daemon_fault",
        "commit_panic_clears_committing_and_allows_force_unmount",
        "post_publish_commit_panic_clears_committing_and_allows_force_unmount",
        "teardown_panic_clears_closing_and_allows_force_unmount",
        "reclaim_step_panic_clears_poison_and_running_deletes_overlay_and_continues",
        "a_fold_stopped_by_a_panic_is_not_tried_again_by_a_commit",
        "make_room_panic_preserves_state_lock_and_allows_unmount",
        "nfs_definite_refusal_allows_only_a_fresh_ticket_to_retry_detach",
        "nfs_call_panic_breaks_only_its_workspace",
        "interrupted_attach_never_becomes_a_clean_unattached_binding",
        features=("daemon-fault",),
        serial=True,
    ),
    fault(
        "layerfs-persistence",
        "store_fault",
        "sqlite_upgrade_panic_stops_watcher_and_releases_writer_lane",
        "sqlite_checkpointer_panic_clears_poison_and_keeps_serving",
        features=("store-fault",),
        serial=True,
    ),
    fault("layerfs-persistence", "sqlite_compact", "compact::a_panic_releases_the_record_without_rewriting_it"),
    fault("layerfs-persistence", "upgrade", "sqlite::a_panicking_phase_callback_unwinds_and_releases_the_writer_lane"),
    fault(
        "layerfs-machine",
        "platform",
        "stop_force::apple_force_stops_running_failed_or_passing_container_without_grace",
        "stop_force::apple_missing_or_stopped_container_does_not_start_or_delete",
        "stop_force::docker_force_preserves_unowned_containers_and_reports_inspect_failure",
        "stop_force::docker_force_stops_only_the_owned_worker_with_zero_grace",
        "stop_force::docker_missing_or_stopped_worker_does_not_boot_or_remove_anything",
        "stop_force::lima_force_stops_running_and_broken_instances_without_guest_calls",
        "stop_force::lima_idle_force_and_normal_stop_do_not_change_disks",
        "stop_force::native_force_stop_never_stops_the_host",
        "stop_force::ordinary_apple_stop_retains_grace_and_leaves_a_passing_container",
        "stop_force::ordinary_docker_stop_retains_grace_period",
        "tool_threads::thread_limit_a_host_command_whose_stream_threads_did_not_start_runs_nothing",
        features=("machine",),
    ),
    fault(
        "layerfs-store",
        "store_fault",
        "backup_create_and_restore_transfer_panics_end_intents",
        "reaper_survives_tick_panic_and_closes_later_idle_stores",
        "worker_upgrade_panic_stops_watcher_and_leaves_unresolved",
        "end_record::local_upgrade_panic_after_dispatch_keeps_format_evidence",
        features=("store-fault",),
        serial=True,
    ),
    fault("layerfs-store", "bucket", "doctor_deadline::expired_budget_sends_no_request"),
    fault(
        "layerfs-store",
        "backup",
        "progress::a_panic_in_the_transfer_returns_an_error_after_its_updates",
        "progress::thread_limit_a_transfer_whose_thread_did_not_start_is_refused_unrun",
    ),
    fault(
        "layerfs-inspect",
        "inspect_admission",
        "work_that_panics_is_failed_and_frees_its_permit",
    ),
    fault(
        "layerfs-sandbox",
        "lifecycle",
        "dead_daemon::a_dead_daemon_s_mounts_are_cleared_before_its_store_s_next_daemon",
        "dead_daemon::a_dead_daemon_s_mount_intents_end_and_its_branch_removes",
        "dead_daemon::a_live_daemon_stopped_by_reclaim_ends_its_mount_intent_and_unmount_keeps_unused_url",
    ),
    fault(
        "layerfs-sandbox",
        "daemon",
        "capacity_read::a_trickling_daemon_is_fenced_at_the_deadline",
        "capacity_read::thread_limit_a_fence_the_os_refused_refuses_the_read_unsent",
        "exec_start_race::a_cancel_before_registration_is_consumed_by_start",
        "exec_start_race::a_cancel_before_the_command_runs_is_answered_cancelled_and_its_owner_ends_it",
        "exec_start_race::a_claimed_detached_record_blocks_reuse_and_preserves_cas_across_concurrent_cancel",
        "exec_start_race::a_detached_exec_record_is_cancelled_settled_and_reaped_when_descendant_ends",
        "exec_start_race::expired_pending_cancel_does_not_affect_id_reuse_or_other_workspaces",
        "exec_start_race::settle_recheck_does_not_treat_newly_detached_record_as_stale",
    ),
    fault(
        "layerfs-sandbox",
        "runtime",
        "stop_handle::a_command_cancelled_before_its_handle_was_told_ends_as_it_starts",
        "stop_handle::a_group_and_its_background_children_end_with_sigterm",
        "stop_handle::a_group_that_ignores_sigterm_ends_with_sigkill_after_the_grace",
        "stop_handle::a_leader_id_that_names_another_process_is_ended",
        "stop_handle::an_ended_group_is_not_signalled",
        "stop_handle::large_stdin_does_not_block_root_exit_when_descendant_holds_stdin_and_stop_ends_it",
        "stop_handle::root_exit_answers_while_background_child_holds_output_and_cancel_ends_it",
        "stop_handle::slow_sink_drains_all_closed_output_without_reporting_output_held",
        "stop_handle::slow_sink_overlapping_root_exit_does_not_extend_post_exit_drain_for_held_pipe",
        "stop_handle::stop_handle_names_are_one_plain_path_component",
    ),
    fault(
        "layerfs-sandbox",
        "local",
        "exec_threads::drive_failure_from_output_sink_marks_command_attempted",
        "exec_threads::sink_panic_still_joins_waiter_before_unwinding",
        "exec_threads::thread_limit_a_command_whose_waiter_did_not_start_is_refused_with_nothing_launched",
    ),
    fault(
        "layerfs-sandbox",
        "image",
        "lock::a_dead_owner_is_taken_over_and_a_reused_pid_holds_nothing",
        "threads::thread_limit_refused_docker_measure_fails_listing_instead_of_returning_compressed_sizes",
        "threads::thread_limit_refused_docker_reader_rejects_without_cache_fallback_or_invoking_docker",
    ),
    fault(
        "layerfs-api",
        "calls",
        "panic::a_panic_in_the_events_callback_is_unknown_and_logged",
        "panic::a_panic_outside_the_guard_is_the_same_unknown_text",
        "panic::panicked_call_is_unknown_and_the_next_call_runs",
        "panic::unknown_panic_json_is_a_wrapped_refusal_in_the_form_asked",
    ),
    fault("layerfs-api", "project_init", "threads::thread_limit_an_import_whose_constructor_did_not_start_is_refused"),
    fault(
        "layerfs-api",
        "reaper",
        "thread_limit_a_host_open_whose_reaper_did_not_start_claims_no_lease",
        "thread_limit_an_open_whose_reaper_did_not_start_is_refused_with_nothing_held",
    ),
    fault(
        "layerfs-api",
        "worker_fault",
        "connection::a_caller_that_never_closes_is_waited_for_once",
        "connection::a_caller_that_stops_reading_is_cut_once_and_the_step_still_ends",
        "connection::a_connection_that_gets_no_thread_is_closed_and_the_next_is_served",
        "connection::a_hung_operation_holds_up_no_other_request",
        "connection::a_panic_ends_its_connection_alone",
        "connection::a_trickling_hello_is_closed_at_one_deadline",
        "connection::accept_failures_that_pass_are_logged_once_a_kind_and_serving_goes_on",
        "connection::an_accept_failure_of_the_listener_itself_ends_serve",
        "inspect::a_panic_in_an_inspect_request_is_failed_and_the_next_is_served",
        "inspect::a_worker_that_never_answers_is_unavailable_at_the_caller_s_budget",
        "inspect::two_stuck_reads_hold_two_helpers_and_nothing_else",
        "store::a_lost_init_names_its_copy_and_its_delete_removes_it",
        "store::a_stalled_export_ends_and_gives_up_the_store",
        "store::after_a_panic_in_a_store_call_the_next_calls_work",
        "store::worker_cancel_ends_at_return_even_when_the_sink_panics",
        features=("worker-fault",),
    ),
    fault(
        "layerfs-api",
        "sandbox",
        "lost::a_sandbox_killed_behind_controls_back_is_lost_until_removed",
        features=("machine",),
        requires="host_mount",
    ),
    fault(
        "layerfs-sandbox",
        "namespaces",
        "exec_threads::thread_limit_a_command_starts_no_task_of_its_caller_and_one_its_group_refuses_never_runs",
        "lifecycle::a_command_running_when_its_sandbox_is_killed_ends_without_a_status",
        requires="linux",
    ),
    fault(
        "layerfs-daemon",
        "daemon_fault_fuse",
        "mounted_fuse_commit_publish_panic_allows_force_unmount_and_removes_overlay",
        "mounted_fuse_post_publish_commit_panic_preserves_published_for_force_unmount",
        "mounted_fuse_close_panic_retains_the_detached_receipt",
        "failed_attach_keeps_only_the_original_session_for_force",
        features=("daemon-fault",),
        requires="linux_fuse",
        serial=True,
    ),
    fault(
        "layerfs-daemon",
        "kernel",
        "forget_underflow::fp31_a_kernel_forget_of_a_removed_row_is_retained_until_discard",
        "forget_underflow::fp31_a_kernel_forget_of_two_against_a_row_of_one_underflows_and_the_row_keeps_exactly_one",
        "reader_health::fp27_a_quarantined_pool_reader_is_excluded_and_later_reads_borrow_healthy_ones",
        requires="linux_fuse",
    ),
    fault(
        "layerfs-daemon",
        "mounted",
        "failure_scope::a_quarantined_pool_reader_keeps_its_failure_while_workspaces_still_read",
        requires="linux_fuse",
    ),
    fault(
        "layerfs-persistence",
        "store_fault",
        "postgresql_upgrade_panic_stops_cancel_watcher",
        features=("store-fault",),
        requires="postgres",
        serial=True,
    ),
    fault(
        "layerfs-persistence",
        "postgresql",
        "captured_save_fault::captured_save_drop_at_every_message",
        "captured_save_fault::captured_save_kill_at_every_message",
        "reserve_message::prepare_drop_at_every_message",
        "reserve_message::prepare_kill_at_every_message",
        "reserve_message::reservation_drop_at_every_message",
        "reserve_message::reservation_kill_at_every_message",
        "save_flight_fault::save_flight_drop_at_every_message",
        "save_flight_fault::save_flight_kill_at_every_message",
        requires="postgres",
        serial=True,
    ),
    fault(
        "layerfs-persistence",
        "upgrade",
        "postgresql_wire::a_connection_cut_at_every_reply_leaves_the_store_wholly_old_or_new",
        requires="postgres",
        serial=True,
    ),
    fault(
        "layerfs-store",
        "postgresql",
        "held_sessions::a_panicking_call_gives_its_session_slot_back",
        requires="postgres",
        serial=True,
    ),
    fault(
        "layerfs-store-service",
        "commit_fault",
        "base_files_drop::a_connection_dropped_at_any_message_of_a_batched_base_file_commit",
        "base_files_drop::a_connection_dropped_at_any_message_of_a_commit_whose_lengths_are_not_located",
        "base_files_drop::a_connection_dropped_at_any_step_of_a_commit_that_replaces_files",
        "base_files_kill::a_backend_killed_at_any_message_of_a_batched_base_file_commit",
        "base_files_kill::a_backend_killed_at_any_message_of_a_commit_whose_lengths_are_not_located",
        "base_files_kill::a_backend_killed_at_any_message_of_a_commit_that_replaces_files",
        "directories::a_connection_dropped_at_any_message_of_a_spread_commit",
        "directories::the_backend_killed_at_any_message_of_a_spread_commit",
        "drop::a_connection_dropped_at_any_message_of_a_warm_commit",
        "first_drop::a_connection_dropped_at_any_message_of_a_first_commit",
        "first_kill::the_backend_killed_at_any_message_of_a_first_commit",
        "kill::the_backend_killed_at_any_message_of_a_warm_commit",
        "race_drop::a_connection_dropped_at_any_message_of_a_raced_commit",
        "race_kill::the_backend_killed_at_any_message_of_a_raced_commit_part_1",
        "race_kill::the_backend_killed_at_any_message_of_a_raced_commit_part_2",
        "similar_drop::a_connection_dropped_at_any_message_of_a_similar_files_commit",
        "similar_kill::a_backend_killed_at_any_message_of_a_similar_files_commit",
        requires="postgres",
        serial=True,
    ),
    fault(
        "layerfs-store-service",
        "commit_fault_wide",
        "drop::a_connection_dropped_at_a_wide_commit_step",
        "kill::the_backend_killed_at_a_wide_commit_step",
        requires="postgres",
        serial=True,
        wide=True,
    ),
)

FAULT_JS = (
    ("api/node/test/calls/concurrency.test.mjs", None),
    ("api/node/test/native/panic.test.mjs", None),
    ("api/node/test/native/thread-budget.test.mjs", None),
    ("api/mcp/test/protocol/concurrency.test.mjs", "mcp_deps"),
)

TEST_TIMEOUT = 120
LIST_TIMEOUT = 30
BUILD_TIMEOUT = 1800
# Match self-skip lines (never `field=NOT_RUN`, `NOT_RUN=1`, `"status":"NOT_RUN"`, or `skipped: 0`).
RUST_SKIP_RE = re.compile(
    r"^(?:test \S+ \.\.\. )?(.*(?<![=\w\"'])(?:NOT[_ ]RUN|SKIPPED)(?![=\w\"'])(?!\s*=)(?!:\s*0\s*$).*)",
    re.MULTILINE | re.IGNORECASE,
)
TAP_TEST_RE = re.compile(r"^\s*(not ok|ok) \d+ - (.+)$", re.MULTILINE)
TAP_DIRECTIVE_RE = re.compile(r" # ((?:SKIP|TODO)\b.*)$", re.IGNORECASE)
MCP_SDK_PLACES = ("api/mcp", "api", ".")
ADDON_BUILDS = (
    ("node", "api/scripts/native-addon.mjs", "--debug"),
    ("cargo", "+1.85.1", "build", "--locked", "-p", "layerfs-node", "--example", "test_addon"),
)


class Host(NamedTuple):
    platform: str
    fuse: bool
    root: bool
    fusermount: str | None
    postgres: bool
    mcp_sdk: bool


def this_host():
    return Host(
        platform=sys.platform,
        fuse=os.access("/dev/fuse", os.R_OK | os.W_OK),
        root=os.geteuid() == 0,
        fusermount=shutil.which("fusermount3"),
        postgres=bool(os.environ.get("LAYERFS_TEST_POSTGRES_URL")),
        mcp_sdk=any((ROOT / place / "node_modules/@modelcontextprotocol/sdk").exists() for place in MCP_SDK_PLACES),
    )


def mountable(host):
    return host.platform == "darwin" or (host.platform == "linux" and host.fuse and not host.root and host.fusermount)


HOST_GATES = {
    "linux": lambda host: None if host.platform == "linux" else "requires Linux",
    "linux_fuse": lambda host: None if host.platform == "linux" and host.fuse else "requires writable Linux /dev/fuse",
    "host_mount": lambda host: None if mountable(host) else "requires a host mount",
    "postgres": lambda host: None if host.postgres else "LAYERFS_TEST_POSTGRES_URL unset",
    "mcp_deps": lambda host: None if host.mcp_sdk else "missing @modelcontextprotocol/sdk; run npm --prefix api/mcp ci",
}


def host_refusal(requires, host):
    if requires is None:
        return None
    return HOST_GATES[requires](host)


def admitted_faults(host, include_wide):
    rows, refused = [], []
    for row in FAULT:
        reason = (
            "wide sweep: pass --include-wide" if row.wide and not include_wide else host_refusal(row.requires, host)
        )
        if reason:
            refused += [(f"{row.package} {row.binary} {name}", reason) for name in row.tests]
        else:
            rows.append(row)
    return rows, refused


def admitted_suites(host):
    suites, refused = [], []
    for path, requires in FAULT_JS:
        reason = host_refusal(requires, host)
        if reason:
            refused.append((f"node {path}", reason))
        else:
            suites.append((path, requires))
    return suites, refused


def workspace_build_groups(rows):
    """Collapse all rows into at most 3 workspace Cargo invocations."""
    buckets = {"plain": [set(), set()], "fault": [set(), set()], "extra": [set(), set()]}
    for row in rows:
        if not row.features:
            key = "plain"
        elif any(feat.endswith("-fault") for feat in row.features):
            key = "fault"
        else:
            key = "extra"
        buckets[key][0].update(f"{row.package}/{feat}" for feat in row.features)
        buckets[key][1].add(row.binary)
    return [
        (kind, tuple(sorted(feats)), sorted(bins))
        for kind, (feats, bins) in buckets.items()
        if bins
    ]


def test_build_cmd(features, binaries):
    command = ["cargo", "+1.85.1", "test", "--locked", "--workspace"]
    if features:
        command += ["--features", ",".join(features)]
    for binary in binaries:
        command += [f"--test={binary}"]
    return [*command, "--no-run", "--message-format=json"]


def artifacts(output):
    """`{(package, target name, target kind): executable}` from cargo JSON output."""
    found = {}
    for line in output.splitlines():
        if not line.startswith("{"):
            continue
        try:
            message = json.loads(line)
        except json.JSONDecodeError:
            continue
        exe = message.get("executable")
        if exe:
            pkg = Path(message["manifest_path"]).parent.name
            found[(pkg, message["target"]["name"], message["target"]["kind"][0])] = exe
    return found


def bounded(run, command, timeout, **options):
    if run is subprocess.run:
        with tempfile.TemporaryFile() as out_file, tempfile.TemporaryFile() as err_file:
            with subprocess.Popen(
                command,
                stdout=out_file,
                stderr=err_file,
                start_new_session=True,
                **options,
            ) as proc:
                try:
                    code = proc.wait(timeout=timeout)
                except subprocess.TimeoutExpired:
                    try:
                        os.killpg(proc.pid, signal.SIGKILL)
                    except (ProcessLookupError, PermissionError):
                        pass
                    proc.wait()
                    code = None
            out_file.seek(0)
            err_file.seek(0)
            return code, out_file.read().decode(errors="replace"), err_file.read().decode(errors="replace")
    try:
        done = run(command, capture_output=True, text=True, timeout=timeout, **options)
    except subprocess.TimeoutExpired as expired:
        return None, settled(expired.stdout), settled(expired.stderr)
    return done.returncode, done.stdout, done.stderr


def settled(part):
    return part.decode(errors="replace") if isinstance(part, bytes) else part or ""


def tail(output, lines=20):
    return "\n".join(output.splitlines()[-lines:]).strip()


def unfinished(code, timeout, output):
    if code is None:
        return f"reached {timeout} s and was stopped"
    if code != 0:
        return f"exit {code}: {tail(output)}"
    return None


def report(tally, lock, verdict, subject, detail=""):
    first, _, evidence = detail.partition("\n")
    with lock:
        tally[verdict] += 1
        print(f"{verdict.upper():<7} {subject}" + (f" ({first})" if first else ""), flush=True)
        if evidence:
            print("\n".join(f"    {line}" for line in evidence.splitlines()), flush=True)


def rust_verdict(name, code, stdout, stderr):
    if code is None:
        return "failed", f"reached {TEST_TIMEOUT} s and was stopped"
    if code != 0:
        return "failed", f"exit {code}"
    if f"test {name} ... ok" not in stdout:
        return "failed", "exit 0 without its ok line"
    output = stdout + "\n" + stderr
    skip = RUST_SKIP_RE.search(output)
    if skip is None:
        return "passed", ""
    return "not_run", skip.group(1).strip()


def tap_results(output):
    results = []
    for status, text in TAP_TEST_RE.findall(output):
        found = TAP_DIRECTIVE_RE.search(text)
        if found:
            name, directive = text[: found.start()], found.group(1)
            skipped = status == "ok"
        else:
            name, directive, skipped = text, "", False
        verdict = "not_run" if skipped else "passed" if status == "ok" else "failed"
        results.append((name, verdict, directive))
    return results


def listed(run, exe):
    code, out, err = bounded(run, [exe, "--list", "--format", "terse"], LIST_TIMEOUT)
    if code is None:
        return set(), f"--list reached {LIST_TIMEOUT} s and was stopped"
    if code != 0:
        return set(), f"--list exit {code}: {tail(err or out)}"
    return {line.removesuffix(": test") for line in out.splitlines() if line.endswith(": test")}, None


def run_fault(include_wide=False, show=False, jobs=1, run=subprocess.run, host=None):
    """Run the fault selection, reporting passed/failed/not_run separately."""
    host = this_host() if host is None else host
    tally = Counter()
    lock = threading.Lock()
    rows, refused = admitted_faults(host, include_wide)
    suites, refused_suites = admitted_suites(host)
    for subject, reason in [*refused_suites, *refused]:
        report(tally, lock, "not_run", subject, reason)
    if show:
        for row in rows:
            for name in row.tests:
                print(f"ADMIT   {row.package} {row.binary} {name}")
        for path, _ in suites:
            print(f"ADMIT   node {path}")
        print(f"fault plan: admitted={sum(len(r.tests) for r in rows) + len(suites)} not_run={tally['not_run']} builds={len(workspace_build_groups(rows))}")
        return 0, 0, tally["not_run"]

    env = dict(os.environ)
    env.setdefault("LAYERFS_CALLER", "cargo")
    if "LAYERFS_TEST_POSTGRES_URL" in env and "DBNAME" in env["LAYERFS_TEST_POSTGRES_URL"]:
        env["LAYERFS_TEST_POSTGRES_URL"] = env["LAYERFS_TEST_POSTGRES_URL"].replace("DBNAME", "lfs_test_0")
    if any(row.requires == "host_mount" for row in rows) and "LAYERFS_DAEMON" not in env:
        cmd = ["cargo", "+1.85.1", "build", "--locked", "-p", "layerfs-daemon", "--bin", "layerfs-daemon", "--message-format=json"]
        print(f"fault: {' '.join(cmd)}", flush=True)
        code, out, err = bounded(run, cmd, BUILD_TIMEOUT, cwd=ROOT, env=env)
        why = unfinished(code, BUILD_TIMEOUT, err or out)
        daemon = artifacts(out).get(("layerfs-daemon", "layerfs-daemon", "bin")) if why is None else None
        if daemon:
            env["LAYERFS_DAEMON"] = daemon
        else:
            for row in [r for r in rows if r.requires == "host_mount"]:
                for name in row.tests:
                    report(tally, lock, "failed", f"{row.package} {row.binary} {name}", f"the daemon build {why or 'left no binary'}")
            rows = [r for r in rows if r.requires != "host_mount"]
    if any(req == "mcp_deps" for _, req in suites) and "LAYERFS_CLI" not in env:
        cmd = ["cargo", "+1.85.1", "build", "--locked", "-p", "layerfs-cli", "--bin", "layerfs", "--message-format=json"]
        print(f"fault: {' '.join(cmd)}", flush=True)
        code, out, err = bounded(run, cmd, BUILD_TIMEOUT, cwd=ROOT, env=env)
        why = unfinished(code, BUILD_TIMEOUT, err or out)
        cli = artifacts(out).get(("layerfs-cli", "layerfs", "bin")) if why is None else None
        if cli:
            env["LAYERFS_CLI"] = cli
        else:
            for path, req in [s for s in suites if s[1] == "mcp_deps"]:
                report(tally, lock, "failed", f"node {path}", f"the cli build {why or 'left no binary'}")
            suites = [s for s in suites if s[1] != "mcp_deps"]
    binaries = {}
    base_target = Path(env.get("CARGO_TARGET_DIR") or ROOT / "target")
    for kind, feats, bins in workspace_build_groups(rows):
        benv = dict(env)
        if kind == "fault":
            benv["CARGO_TARGET_DIR"] = str(base_target / "fault")
        cmd = test_build_cmd(feats, bins)
        print(f"fault: {' '.join(cmd)}", flush=True)
        code, out, err = bounded(run, cmd, BUILD_TIMEOUT, cwd=ROOT, env=benv)
        why = unfinished(code, BUILD_TIMEOUT, err or out)
        found = {} if why else artifacts(out)
        for row in rows:
            rkind = "plain" if not row.features else ("fault" if any(f.endswith("-fault") for f in row.features) else "extra")
            if rkind == kind:
                exe = None if why else found.get((row.package, row.binary, "test"))
                binaries[(row.package, row.features, row.binary)] = (exe, why or (None if exe else f"cargo built no {row.binary} test binary"))

    unique_exes = sorted({exe for exe, why in binaries.values() if exe and why is None})
    with concurrent.futures.ThreadPoolExecutor(max_workers=max(1, jobs)) as pool:
        listings = dict(zip(unique_exes, pool.map(lambda exe: listed(run, exe), unique_exes)))

    parallel_items, serial_items = [], []
    for row in rows:
        exe, why = binaries[(row.package, row.features, row.binary)]
        names, list_why = listings.get(exe, (set(), why)) if why is None else (set(), why)
        for name in row.tests:
            missing = list_why or (f"--list names {len(names)} tests, not this one" if name not in names else None)
            if missing:
                report(tally, lock, "failed", f"{row.package} {row.binary} {name}", missing)
            elif row.serial:
                serial_items.append((row, exe, name))
            else:
                parallel_items.append((row, exe, name))

    def exec_one(item):
        row, exe, name = item
        command = [exe, "--exact", name, "--nocapture", *(["--test-threads=1"] if row.serial else [])]
        started = time.monotonic()
        code, out, err = bounded(run, command, TEST_TIMEOUT, cwd=ROOT, env=env)
        verdict, detail = rust_verdict(name, code, out, err)
        if verdict == "failed":
            detail += "\n" + tail(f"{out}\n{err}")
        report(tally, lock, verdict, f"{row.package} {row.binary} {name}", detail or f"{time.monotonic() - started:.2f} s")

    if jobs > 1 and parallel_items:
        with concurrent.futures.ThreadPoolExecutor(max_workers=jobs) as pool:
            list(pool.map(exec_one, parallel_items))
    else:
        for item in parallel_items:
            exec_one(item)
    for item in serial_items:
        exec_one(item)

    if suites:
        addon_err = None
        for cmd in ADDON_BUILDS:
            print(f"fault: {' '.join(cmd)}", flush=True)
            code, out, err = bounded(run, list(cmd), BUILD_TIMEOUT, cwd=ROOT, env=env)
            addon_err = unfinished(code, BUILD_TIMEOUT, err or out)
            if addon_err:
                break
        for path, _ in suites:
            subject = f"node {path}"
            if addon_err:
                report(tally, lock, "failed", subject, f"the addon build {addon_err}")
                continue
            code, out, err = bounded(run, ["node", "--test", "--test-reporter=tap", path], TEST_TIMEOUT, cwd=ROOT, env=env)
            results = tap_results(out)
            failed = [name for name, verdict, _ in results if verdict == "failed"]
            for name, verdict, directive in results:
                report(tally, lock, verdict, f"{subject} {name}", directive)
            if not results or (code != 0 and not failed):
                report(tally, lock, "failed", subject, unfinished(code, TEST_TIMEOUT, out + err) or "ran no test")

    passed, failed, not_run = (tally[v] for v in ("passed", "failed", "not_run"))
    print(f"fault summary: passed={passed} failed={failed} not_run={not_run}")
    return passed, failed, not_run


def main(argv, run=subprocess.run, host=None):
    if argv and argv[0] == "fault":
        rest = argv[1:]
        include_wide = "--include-wide" in rest
        show = "--show" in rest
        jobs = 1
        i = 0
        while i < len(rest):
            if rest[i] in ("--include-wide", "--show"):
                i += 1
            elif rest[i] == "--jobs" and i + 1 < len(rest):
                try:
                    jobs = int(rest[i + 1])
                except ValueError as err:
                    raise SystemExit(f"--jobs must be a positive integer: {rest[i + 1]!r}") from err
                if jobs < 1:
                    raise SystemExit(f"--jobs must be >= 1, got {jobs}")
                i += 2
            elif rest[i].startswith("--jobs="):
                raw = rest[i].split("=", 1)[1]
                try:
                    jobs = int(raw)
                except ValueError as err:
                    raise SystemExit(f"--jobs must be a positive integer: {raw!r}") from err
                if jobs < 1:
                    raise SystemExit(f"--jobs must be >= 1, got {jobs}")
                i += 1
            else:
                raise SystemExit(f"unknown fault option: {rest[i]}")
        passed, failed, not_run = run_fault(include_wide=include_wide, show=show, jobs=jobs, run=run, host=host)
        if show:
            return 0
        if failed > 0:
            return 1
        if not_run > 0 or passed == 0:
            return 2
        return 0
    raise SystemExit(__doc__)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
