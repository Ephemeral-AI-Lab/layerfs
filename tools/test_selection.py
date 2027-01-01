"""Which tests each tier takes. `tools/run_tests.py` builds and runs them
(docs/develop/test-speed.md, owner, 2026-12-28).

  fault    the named panic, crash, timeout and wire tests, plus Node suites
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
    return json.loads(subprocess.run(words, cwd=ROOT, check=True, capture_output=True, text=True, timeout=60).stdout)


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


def load_targets(meta):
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
RUST_HELPERS = {"skills/develop-in-layerfs/examples/rust_test.py", "skills/develop-in-layerfs/examples/rust_build.py"}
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
        elif parts[0] == "tools" or path in RUST_HELPERS or path in {"install.sh", "ruff.toml"}:
            self.tools.append(path)
        elif words or parts[:2] == ["core", "docs"] or parts[0] in DOCUMENTS:
            if not users:
                self.nothing.append(path)
        elif not users or path in {"Cargo.toml", "Cargo.lock"}:
            self.everything.append(path)

    def reaches_faults(self):
        """Whether a part that has a fault switch or a test of one changed, or what runs them."""
        runs_them = (*RUST_HELPERS, "tools/run_tests.py", "tools/test_selection.py", "tools/test_container")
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
    load, slow = set(load_targets(meta)), set(slow_tests(meta))
    if tier == "load":
        return sorted({key[:2] for key in load}), lambda key: key in load
    if tier == "default":
        return None, lambda key: key not in load
    names = {key[:2] for key in BASIC}
    names |= {(package, name) for package, name, _ in test_targets(meta) if change.takes((package, name, ""))}
    return sorted(names), lambda key: key in BASIC or change.takes(key) and key not in load and key not in slow


# The fault tier exercises the failure paths in #217. FAULT_TESTS above
# names the smaller set requiring compile-time switches, for default --fault.
FAULT_ORDINARY = table(
    """
    layerfs-api calls panic::a_panic_in_the_events_callback_is_unknown_and_logged
    layerfs-api calls panic::a_panic_outside_the_guard_is_the_same_unknown_text
    layerfs-api calls panic::panicked_call_is_unknown_and_the_next_call_runs
    layerfs-api calls panic::unknown_panic_json_is_a_wrapped_refusal_in_the_form_asked
    layerfs-api project_init threads::thread_limit_an_import_whose_constructor_did_not_start_is_refused
    layerfs-api reaper thread_limit_a_host_open_whose_reaper_did_not_start_claims_no_lease
    layerfs-api reaper thread_limit_an_open_whose_reaper_did_not_start_is_refused_with_nothing_held
    layerfs-api worker_fault connection::a_caller_that_never_closes_is_waited_for_once
    layerfs-api worker_fault connection::a_caller_that_stops_reading_is_cut_once_and_the_step_still_ends
    layerfs-api worker_fault connection::a_connection_that_gets_no_thread_is_closed_and_the_next_is_served
    layerfs-api worker_fault connection::a_hung_operation_holds_up_no_other_request
    layerfs-api worker_fault connection::a_panic_ends_its_connection_alone
    layerfs-api worker_fault connection::a_trickling_hello_is_closed_at_one_deadline
    layerfs-api worker_fault connection::accept_failures_that_pass_are_logged_once_a_kind_and_serving_goes_on
    layerfs-api worker_fault connection::an_accept_failure_of_the_listener_itself_ends_serve
    layerfs-api worker_fault inspect::a_panic_in_an_inspect_request_is_failed_and_the_next_is_served
    layerfs-api worker_fault inspect::a_worker_that_never_answers_is_unavailable_at_the_caller_s_budget
    layerfs-api worker_fault inspect::two_stuck_reads_hold_two_helpers_and_nothing_else
    layerfs-api worker_fault store::a_lost_init_names_its_copy_and_its_delete_removes_it
    layerfs-api worker_fault store::a_stalled_export_ends_and_gives_up_the_store
    layerfs-api worker_fault store::after_a_panic_in_a_store_call_the_next_calls_work
    layerfs-api worker_fault store::worker_cancel_ends_at_return_even_when_the_sink_panics
    layerfs-cli command_line closed_streams::a_stdout_that_cannot_be_written_exits_125_without_panicking
    layerfs-cli exec cancel_worker::an_unreachable_worker_answers_unknown_and_changes_nothing
    layerfs-cli host_worker crash::a_killed_cli_caller_does_not_strand_the_other_nine
    layerfs-cli host_worker_load calls::callers_queued_behind_slow_calls_wait_past_the_hello_deadline
    layerfs-cli host_worker_writes streamed::a_killed_worker_leaves_unsent_writes_refused_and_sent_ones_unknown
    layerfs-daemon application accept_failures::out_of_descriptors_the_daemon_keeps_serving_and_its_workspace
    layerfs-daemon application slot_state::a_panic_in_one_holder_leaves_the_table_whole_for_the_next
    layerfs-daemon store reader_lifecycle::a_poisoned_reader_keeps_one_original_cause_at_shutdown
    layerfs-daemon store reader_lifecycle::a_quarantined_pool_reader_keeps_its_cause_while_mount_intent_is_released
    layerfs-fuse request dispatch::later_failures_are_counted_and_a_panicking_destructor_does_not_poison_the_lock
    layerfs-fuse request dispatch::panic_drops_its_future_unlocked_keeps_the_first_cause_and_leaves_the_peer_usable
    layerfs-home call table_lock::a_table_lock_is_taken_back_from_a_holder_that_panicked
    layerfs-inspect reads inspect_admission::work_that_panics_is_failed_and_frees_its_permit
    layerfs-machine platform stop_force::apple_force_stops_running_failed_or_passing_container_without_grace
    layerfs-machine platform stop_force::apple_missing_or_stopped_container_does_not_start_or_delete
    layerfs-machine platform stop_force::docker_force_preserves_unowned_containers_and_reports_inspect_failure
    layerfs-machine platform stop_force::docker_force_stops_only_the_owned_worker_with_zero_grace
    layerfs-machine platform stop_force::docker_missing_or_stopped_worker_does_not_boot_or_remove_anything
    layerfs-machine platform stop_force::lima_force_stops_running_and_broken_instances_without_guest_calls
    layerfs-machine platform stop_force::lima_idle_force_and_normal_stop_do_not_change_disks
    layerfs-machine platform stop_force::native_force_stop_never_stops_the_host
    layerfs-machine platform stop_force::ordinary_apple_stop_retains_grace_and_leaves_a_passing_container
    layerfs-machine platform stop_force::ordinary_docker_stop_retains_grace_period
    layerfs-machine platform tool_threads::thread_limit_a_host_command_whose_stream_threads_did_not_start_runs_nothing
    layerfs-nfs export fence::a_panicking_call_fences_its_export_and_spares_another_workspace
    layerfs-nfs export fence::a_shutdown_with_a_deadline_returns_at_it_and_a_later_one_finishes
    layerfs-nfs export fence::revoked_export_refuses_even_a_cached_commit
    layerfs-nfs export fence::shutdown_deadline_includes_release_and_concurrent_waiters_share_the_result
    layerfs-nfs export fence::zero_wait_starts_cleanup_without_a_second_shutdown_or_client
    layerfs-nfs nfs_cases write::a_release_panic_keeps_the_current_and_later_tickets
    layerfs-persistence sqlite_compact compact::a_panic_releases_the_record_without_rewriting_it
    layerfs-persistence upgrade sqlite::a_panicking_phase_callback_unwinds_and_releases_the_writer_lane
    layerfs-sandbox daemon capacity_read::a_trickling_daemon_is_fenced_at_the_deadline
    layerfs-sandbox daemon capacity_read::thread_limit_a_fence_the_os_refused_refuses_the_read_unsent
    layerfs-sandbox daemon exec_start_race::a_cancel_before_registration_is_consumed_by_start
    layerfs-sandbox daemon exec_start_race::a_cancel_before_the_command_runs_is_answered_cancelled_and_its_owner_ends_it
    layerfs-sandbox daemon exec_start_race::a_claimed_detached_record_blocks_reuse_and_preserves_cas_across_concurrent_cancel
    layerfs-sandbox daemon exec_start_race::a_detached_exec_record_is_cancelled_settled_and_reaped_when_descendant_ends
    layerfs-sandbox daemon exec_start_race::expired_pending_cancel_does_not_affect_id_reuse_or_other_workspaces
    layerfs-sandbox daemon exec_start_race::settle_recheck_does_not_treat_newly_detached_record_as_stale
    layerfs-sandbox image lock::a_dead_owner_is_taken_over_and_a_reused_pid_holds_nothing
    layerfs-sandbox image threads::thread_limit_refused_docker_measure_fails_listing_instead_of_returning_compressed_sizes
    layerfs-sandbox image threads::thread_limit_refused_docker_reader_rejects_without_cache_fallback_or_invoking_docker
    layerfs-sandbox local exec_threads::drive_failure_from_output_sink_marks_command_attempted
    layerfs-sandbox local exec_threads::sink_panic_still_joins_waiter_before_unwinding
    layerfs-sandbox local exec_threads::thread_limit_a_command_whose_waiter_did_not_start_is_refused_with_nothing_launched
    layerfs-sandbox runtime stop_handle::a_group_and_its_background_children_end_with_sigterm
    layerfs-sandbox runtime stop_handle::a_group_that_ignores_sigterm_ends_with_sigkill_after_the_grace
    layerfs-sandbox runtime stop_handle::a_leader_id_that_names_another_process_is_ended
    layerfs-sandbox runtime stop_handle::an_ended_group_is_not_signalled
    layerfs-sandbox runtime stop_handle::stop_handle_names_are_one_plain_path_component
    layerfs-storage encoding codec_frames::every_truncation_of_a_valid_frame_is_refused_without_panicking
    layerfs-storage save trial_fault::a_trial_that_panics_fails_its_save_alone
    layerfs-store backup progress::a_panic_in_the_transfer_returns_an_error_after_its_updates
    layerfs-store backup progress::thread_limit_a_transfer_whose_thread_did_not_start_is_refused_unrun
    layerfs-store bucket doctor_deadline::expired_budget_sends_no_request
    layerfs-telemetry timer basic::a_panic_caught_inside_the_operation_leaves_the_recording_usable
    layerfs-telemetry timer basic::panic_unwinds_without_a_fabricated_report
    layerfs-vfs file read_ahead::a_fetch_after_one_that_panicked_is_made_on_another_thread
    layerfs-vfs file read_ahead::a_panic_in_a_fetch_ends_it_for_the_reads_that_wait
    """
)
FAULT_SERIAL = table(
    """
    layerfs-daemon application daemon_slots::concurrent_failures_do_not_deadlock_or_leak
    layerfs-daemon application daemon_slots::idle_control_connections_are_not_reaped_for_an_extra_client
    layerfs-daemon application daemon_slots::no_vacant_slot_writes_the_capacity_notice
    layerfs-daemon application daemon_slots::reserved_slot_mount_paths_preserve_literal_escapes
    layerfs-daemon application daemon_slots::reserved_slot_revokes_and_detaches_with_all_32_connections_held
    layerfs-daemon application daemon_slots::reserved_slot_serves_recovery_and_refuses_everything_else
    layerfs-daemon application daemon_slots::thirty_two_concurrent_commits_are_all_served
    layerfs-daemon application daemon_slots::thirty_two_concurrent_connections_admitted_and_one_recovery_then_capacity
    layerfs-daemon application daemon_slots::thread_limit_a_worker_the_os_refused_closes_its_connection_before_the_hello
    layerfs-daemon application daemon_slots::undecodable_records_do_not_consume_control_slots
    layerfs-daemon daemon_fault a_fold_stopped_by_a_panic_is_not_tried_again_by_a_commit
    layerfs-daemon daemon_fault commit_panic_clears_committing_and_allows_force_unmount
    layerfs-daemon daemon_fault interrupted_attach_never_becomes_a_clean_unattached_binding
    layerfs-daemon daemon_fault make_room_panic_preserves_state_lock_and_allows_unmount
    layerfs-daemon daemon_fault nfs_call_panic_breaks_only_its_workspace
    layerfs-daemon daemon_fault nfs_definite_refusal_allows_only_a_fresh_ticket_to_retry_detach
    layerfs-daemon daemon_fault post_publish_commit_panic_clears_committing_and_allows_force_unmount
    layerfs-daemon daemon_fault reclaim_step_panic_clears_poison_and_running_deletes_overlay_and_continues
    layerfs-daemon daemon_fault teardown_panic_clears_closing_and_allows_force_unmount
    layerfs-persistence store_fault sqlite_checkpointer_panic_clears_poison_and_keeps_serving
    layerfs-persistence store_fault sqlite_upgrade_panic_stops_watcher_and_releases_writer_lane
    layerfs-store store_fault backup_create_and_restore_transfer_panics_end_intents
    layerfs-store store_fault end_record::local_upgrade_panic_after_dispatch_keeps_format_evidence
    layerfs-store store_fault reaper_survives_tick_panic_and_closes_later_idle_stores
    layerfs-store store_fault worker_upgrade_panic_stops_watcher_and_leaves_unresolved
    """
)
FAULT_MACOS = table(
    """
    layerfs-sandbox lifecycle dead_daemon::a_dead_daemon_s_mount_intents_end_and_its_branch_removes
    layerfs-sandbox lifecycle dead_daemon::a_dead_daemon_s_mounts_are_cleared_before_its_store_s_next_daemon
    layerfs-sandbox lifecycle dead_daemon::a_live_daemon_stopped_by_reclaim_ends_its_mount_intent_and_unmount_keeps_unused_url
    layerfs-sandbox runtime stop_handle::a_command_cancelled_before_its_handle_was_told_ends_as_it_starts
    layerfs-sandbox runtime stop_handle::large_stdin_does_not_block_root_exit_when_descendant_holds_stdin_and_stop_ends_it
    layerfs-sandbox runtime stop_handle::root_exit_answers_while_background_child_holds_output_and_cancel_ends_it
    layerfs-sandbox runtime stop_handle::slow_sink_drains_all_closed_output_without_reporting_output_held
    layerfs-sandbox runtime stop_handle::slow_sink_overlapping_root_exit_does_not_extend_post_exit_drain_for_held_pipe
    """
)
FAULT_HOST_MOUNT = table(
    """
    layerfs-api sandbox lost::a_sandbox_killed_behind_controls_back_is_lost_until_removed
    """
)
FAULT_LINUX_FUSE = table(
    """
    layerfs-daemon application daemon_slots::reserved_slot_detaches_live_fuse_with_all_32_connections_held
    layerfs-daemon daemon_fault_fuse failed_attach_keeps_only_the_original_session_for_force
    layerfs-daemon daemon_fault_fuse mounted_fuse_close_panic_retains_the_detached_receipt
    layerfs-daemon daemon_fault_fuse mounted_fuse_commit_publish_panic_allows_force_unmount_and_removes_overlay
    layerfs-daemon daemon_fault_fuse mounted_fuse_post_publish_commit_panic_preserves_published_for_force_unmount
    layerfs-daemon kernel forget_underflow::fp31_a_kernel_forget_of_a_removed_row_is_retained_until_discard
    layerfs-daemon kernel forget_underflow::fp31_a_kernel_forget_of_two_against_a_row_of_one_underflows_and_the_row_keeps_exactly_one
    layerfs-daemon kernel reader_health::fp27_a_quarantined_pool_reader_is_excluded_and_later_reads_borrow_healthy_ones
    layerfs-daemon mounted failure_scope::a_quarantined_pool_reader_keeps_its_failure_while_workspaces_still_read
    layerfs-sandbox namespaces exec_threads::thread_limit_a_command_starts_no_task_of_its_caller_and_one_its_group_refuses_never_runs
    layerfs-sandbox namespaces lifecycle::a_command_running_when_its_sandbox_is_killed_ends_without_a_status
    """
)
FAULT_POSTGRES = table(
    """
    layerfs-persistence postgresql captured_save_fault::captured_save_drop_at_every_message
    layerfs-persistence postgresql captured_save_fault::captured_save_kill_at_every_message
    layerfs-persistence postgresql reserve_message::prepare_drop_at_every_message
    layerfs-persistence postgresql reserve_message::prepare_kill_at_every_message
    layerfs-persistence postgresql reserve_message::reservation_drop_at_every_message
    layerfs-persistence postgresql reserve_message::reservation_kill_at_every_message
    layerfs-persistence postgresql save_flight_fault::save_flight_drop_at_every_message
    layerfs-persistence postgresql save_flight_fault::save_flight_kill_at_every_message
    layerfs-persistence store_fault postgresql_upgrade_panic_stops_cancel_watcher
    layerfs-persistence upgrade postgresql_wire::a_connection_cut_at_every_reply_leaves_the_store_wholly_old_or_new
    layerfs-store postgresql held_sessions::a_panicking_call_gives_its_session_slot_back
    layerfs-store-service commit_fault base_files_drop::a_connection_dropped_at_any_message_of_a_batched_base_file_commit
    layerfs-store-service commit_fault base_files_drop::a_connection_dropped_at_any_message_of_a_commit_whose_lengths_are_not_located
    layerfs-store-service commit_fault base_files_drop::a_connection_dropped_at_any_step_of_a_commit_that_replaces_files
    layerfs-store-service commit_fault base_files_kill::a_backend_killed_at_any_message_of_a_batched_base_file_commit
    layerfs-store-service commit_fault base_files_kill::a_backend_killed_at_any_message_of_a_commit_that_replaces_files
    layerfs-store-service commit_fault base_files_kill::a_backend_killed_at_any_message_of_a_commit_whose_lengths_are_not_located
    layerfs-store-service commit_fault directories::a_connection_dropped_at_any_message_of_a_spread_commit
    layerfs-store-service commit_fault directories::the_backend_killed_at_any_message_of_a_spread_commit
    layerfs-store-service commit_fault drop::a_connection_dropped_at_any_message_of_a_warm_commit
    layerfs-store-service commit_fault first_drop::a_connection_dropped_at_any_message_of_a_first_commit
    layerfs-store-service commit_fault first_kill::the_backend_killed_at_any_message_of_a_first_commit
    layerfs-store-service commit_fault kill::the_backend_killed_at_any_message_of_a_warm_commit
    layerfs-store-service commit_fault race_drop::a_connection_dropped_at_any_message_of_a_raced_commit
    layerfs-store-service commit_fault race_kill::the_backend_killed_at_any_message_of_a_raced_commit_part_1
    layerfs-store-service commit_fault race_kill::the_backend_killed_at_any_message_of_a_raced_commit_part_2
    layerfs-store-service commit_fault similar_drop::a_connection_dropped_at_any_message_of_a_similar_files_commit
    layerfs-store-service commit_fault similar_kill::a_backend_killed_at_any_message_of_a_similar_files_commit
    layerfs-store-service commit_fault_wide drop::a_connection_dropped_at_a_wide_commit_step
    layerfs-store-service commit_fault_wide kill::the_backend_killed_at_a_wide_commit_step
    """
)

FAULT_CASES = FAULT_ORDINARY | FAULT_SERIAL | FAULT_POSTGRES | FAULT_MACOS | FAULT_LINUX_FUSE | FAULT_HOST_MOUNT
MCP = "api/mcp/test/protocol/concurrency.test.mjs"
FAULT_JS = (
    "api/node/test/calls/concurrency.test.mjs",
    "api/node/test/native/panic.test.mjs",
    "api/node/test/native/thread-budget.test.mjs",
    MCP,
)


def live_daemon():
    build = os.environ.get("LAYERFS_BUILD")
    if not build:
        return False
    folder = Path(build) / "bin"
    if sys.platform == "linux":
        arch = {"arm64": "aarch64", "amd64": "x86_64"}.get(os.uname().machine, os.uname().machine)
        folder = Path(build) / "bundle" / f"linux-{arch}"
    daemon = folder / "layerfs-daemon"
    return daemon.is_file() and os.access(daemon, os.X_OK)


def fault_plan(mount, include_wide):
    """Exact Rust keys for this half, and why a required key cannot run here."""
    mounts = FAULT_LINUX_FUSE | (FAULT_HOST_MOUNT if sys.platform == "linux" else set())
    picked = mounts if mount else FAULT_CASES - mounts
    missing = {}
    for key in picked:
        if key in FAULT_MACOS and sys.platform != "darwin":
            missing[key] = "only compiled on macOS"
        elif key in FAULT_HOST_MOUNT and not live_daemon():
            missing[key] = "set LAYERFS_BUILD to a build with the host daemon"
        elif key[1] == "commit_fault_wide" and not include_wide:
            missing[key] = "wide sweep needs --include-wide"
        elif key in FAULT_POSTGRES and not os.environ.get("LAYERFS_TEST_POSTGRES_URL"):
            missing[key] = "LAYERFS_TEST_POSTGRES_URL unset"
    return picked - missing.keys(), missing


def fault_builds(keys):
    """Keep fault switches out of ordinary test programs, even in a shared Cargo target."""
    binaries = {key[:2] for key in keys}
    switched = {key[:2] for key in keys if among(key, FAULT_TESTS)}
    if binaries - switched:
        yield sorted(binaries - switched), ()
    if switched:
        features = {flag for pattern, flag in FAULT_TESTS.items() if pattern[:2] in switched}
        yield sorted(switched), features
