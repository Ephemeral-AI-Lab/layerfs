#!/usr/bin/env python3
"""Test selection for local runs. The GitHub CI that used it was removed on
2026-12-05; the groups below still split quick runs from slow ones.

One place decides which product test binaries make the fast selection and which
are slow. Building only the selected targets saves the most time: building, not
running, is what a run spends its time on.

  fast     every default (non-ignored) test except the three nightly groups
  slow     binaries that take 5 s or more to run (macOS host, 2026-10-23)
  heavy    binaries that take 5 s or more of build CPU (moved by the owner,
           2026-10-23)
  mount    daemon targets and the control mount targets that are Linux-only (`#![cfg(target_os =
           "linux")]`): they mount FUSE and need /dev/fuse, SYS_ADMIN and a
           fresh container each (forced_unavailable needs fusectl unmounted)
  nightly  slow and heavy together (the name of the removed nightly CI run)

Usage (from the repository root):
  ci_tests.py filter fast|nightly    nextest filterset expression
  ci_tests.py targets fast|nightly   `--test NAME` arguments for cargo
  ci_tests.py mount-targets          `--test NAME` arguments for cargo
  ci_tests.py featured               one line `<package>\t<feature>\t--test NAME...`
                                     for each group of targets that are empty
                                     without a cargo feature of their package
  ci_tests.py executables            read `cargo test --no-run --message-format
                                     json` on stdin, print `<dir>\\t<exe>\\t<filter>`
                                     for each mount run: a one-file binary, or one
                                     module of an area binary
  ci_tests.py fault [--include-wide]
                                     the panic, crash, hang and thread-limit tests of
                                     layerfs-project#210-#217, Rust and Node, one test
                                     at a time: what the host cannot run is not_run
                                     before anything is built; the rest is built with
                                     `--no-run`, checked against `--list`, run alone
                                     under 120 s and printed passed, failed or not_run;
                                     the exit code is 1 when any test failed

A key is `(package, binary)` or, for one module of an area binary that joins
several test files (`tests/<area>/main.rs`, #828), `(package, binary, module)`.
A module key leaves its binary in the push job's build and filters the module's
tests by name (`test(/^module::/)`); the mount lane runs each module of an area
binary on its own (libtest filter `module::`), one container and 120 s cap each.

`--test NAME` selects every package's target of that name. A name shared by two
packages (for example `postgresql` in layerfs-persistence and
layerfs-store-service) is built for both; the filter keeps each lane to its own.

`fault` is a local run too (there is no CI) and builds `layerfs-node`, which the
owner keeps out of the lanes above, for its own Node suites.
"""

import json
import os
import re
import shutil
import subprocess
import sys
import time
from collections import Counter
from pathlib import Path
from typing import NamedTuple

ROOT = Path(__file__).resolve().parents[1]
MANIFEST = ROOT / "Cargo.toml"
LINUX_ONLY = '#![cfg(target_os = "linux")]'
MOUNT_PACKAGE = "layerfs-daemon"
# The control layer's daemon mount targets (moved from layerfs-api, #536; from
# layerfs-control to layerfs-sandbox, r5_1_actual_daemon_commit renamed
# kernel_commit, #828).
CONTROL_PACKAGE = "layerfs-sandbox"
API_MOUNT_TARGETS = {"kernel_mount_routes", "kernel_application", "observed_application", "kernel_commit"}

# (package, test target): run seconds on the macOS host, 2026-10-23.
SLOW = {
    # The diagnostic GET consumes its 10 s window before version-specific cleanup.
    ("layerfs-store", "bucket", "write_test"): 10.21,
    # Native CLI forwarded cancellation, phase 1 verification, 2026-11-09.
    ("layerfs-cli", "exec_cancel_forwarded"): 6.09,
    # Independent overwrite closure and interruption fixture (4096 Commits).
    ("layerfs-persistence", "diagnostic", "overwrite"): 15.33,
    ("layerfs-nfs", "helper_deadline"): 60.1,
    # Six Linux FUSE teardown cases, including two bounded Join observations.
    ("layerfs-daemon", "unmount_stalled"): 21.28,
    # Linux native binding proof, owner-excluded from CI; run explicitly.
    ("layerfs-node", "native_admission"): 60.52,
    # Linux native binding proof (#508), run in the runtime image, 2026-10-30.
    ("layerfs-node", "native_connection_wait"): 66.11,
    # Linux SDK mount proof after the ownership move, 2026-10-27.
    ("layerfs-sandbox", "observed_application"): 6.30,
    # Linux functional run at the relocated tree, 2026-10-27.
    ("layerfs-persistence", "sqlite_session", "writer_admission"): 9.74,
    # Two cases each hold a lane 3 s (finding #20), macOS host, 2026-11-23.
    ("layerfs-persistence", "sqlite_session", "counters_during_lane"): 6.06,
    # 40 random ancestor-list histories (#758 phase 2), macOS host, 2026-11-23.
    ("layerfs-persistence", "postgresql_metadata", "chain_property"): 21.83,
    # History scaling stage 1 of 5 (#758 phase 3); stages 2-5 are #[ignore]d
    # and run by name in the order the test file states, macOS host, 2026-11-23.
    ("layerfs-persistence", "postgresql", "history_scaling"): 6.05,
    ("layerfs-store-service", "history", "scale_lineage_cap"): 24.3,
    ("layerfs-store-service", "merge", "scale"): 23.8,
    ("layerfs-daemon", "install", "complete_installed_roots"): 9.0,
    ("layerfs-store-service", "compare", "diff_entries"): 8.1,
    ("layerfs-store-service", "history", "ancestry_oracle"): 7.6,
    ("layerfs-store-service", "filesystem", "list_entries"): 7.6,
    ("layerfs-store-service", "compare", "history_diff_oracle"): 6.0,
    ("layerfs-store-service", "filesystem", "text_scan"): 7.0,
    # Inspect admission waits out the 6 s hard deadline (layerfs-project#178), 2026-11-16.
    ("layerfs-inspect", "inspect_admission"): 11.58,
    # Two requests wait out the 4 s soft budget (layerfs-project#164), 2026-11-16.
    ("layerfs-inspect", "machine_stats"): 8.30,
    # Marks of 1.1 million objects and of 20,000 packs through sort files
    # (layerfs-project#41), 2026-11-18.
    ("layerfs-persistence", "gc_mark", "kept_objects_sort_files"): 24.54,
    # History closures of 9,000 Commits and 24,000 Branches against the one
    # recursive statement (layerfs-project#41), 2026-11-18.
    ("layerfs-persistence", "gc_mark", "kept_node_closure"): 5.32,
    # A provider call waits out its own 10 s and 30 s bounds (cp-platform
    # fix of tool::run's deadline), estimated from those bounds, 2026-11-23.
    ("layerfs-machine", "setup_tool_deadline"): 31.0,
    # #768 adversarial Commit tests against the private PostgreSQL test
    # server (each skips its PostgreSQL half without one), macOS host,
    # 2026-11-25: a fault at every server message of one Commit's flight.
    # Re-measured on stage 2b (fused Commit), slowest of three runs; the
    # raced sweeps run four shares of the flight in parallel.
    ("layerfs-store-service", "commit_fault", "drop"): 16.0,
    ("layerfs-store-service", "commit_fault", "kill"): 16.7,
    ("layerfs-store-service", "commit_fault", "first_drop"): 25.2,
    ("layerfs-store-service", "commit_fault", "first_kill"): 26.5,
    ("layerfs-store-service", "commit_fault", "race_drop"): 37.4,
    ("layerfs-store-service", "commit_fault", "race_kill"): 40.0,
    # The raced flight's fused replies after its refusal and the fallback's
    # writer messages, dropped and killed (#768 verification fixes).
    ("layerfs-store-service", "commit_fault", "race_custody"): 22.2,
    # #816 captured Save publication, all 34 messages per fault mode.
    ("layerfs-persistence", "postgresql", "captured_save_fault"): 19.10,
    # #818 Phase 0 round-trip pins, both backends, macOS with PostgreSQL,
    # 2026-11-27 (the probe fs_call_round_trips runs only with FS818_ARM).
    ("layerfs-store-service", "round_trips", "init_10k"): 38.8,
    ("layerfs-store-service", "history_round_trips", "counts"): 9.7,
    # #810 read batching pins and fault sweeps, macOS with PostgreSQL.
    ("layerfs-store-service", "commit", "batched_base_files"): 8.48,
    ("layerfs-store-service", "commit", "batched_reads"): 21.07,
    ("layerfs-store-service", "commit_fault", "directories"): 50.84,
    ("layerfs-store-service", "commit_fault_wide", "drop_0"): 39.81,
    ("layerfs-store-service", "commit_fault_wide", "drop_1"): 35.75,
    ("layerfs-store-service", "commit_fault_wide", "drop_2"): 44.07,
    ("layerfs-store-service", "commit_fault_wide", "drop_3"): 32.32,
    ("layerfs-store-service", "commit_fault_wide", "kill_0"): 33.89,
    ("layerfs-store-service", "commit_fault_wide", "kill_1"): 34.34,
    ("layerfs-store-service", "commit_fault_wide", "kill_2"): 42.82,
    ("layerfs-store-service", "commit_fault_wide", "kill_3"): 46.57,
    ("layerfs-store-service", "commit_race", "lane_kill"): 15.4,
    ("layerfs-store-service", "commit_model", "random_model"): 8.4,
    ("layerfs-store-service", "commit_model", "stress"): 6.7,
    # Fused Commits of 8,000 new files and of 400 rewrites over a 20,000-file
    # seed on both backends (#768 stage 2b review), macOS host, 2026-11-25.
    ("layerfs-store-service", "commit_fused", "held"): 45.1,
    # A 4,200-file Commit refused after its hints spilled, both backends
    # (#768 verification fixes), macOS host, 2026-11-25.
    ("layerfs-store-service", "commit_fused", "hint_spill"): 16.4,
    # Fused-versus-forced size-boundary matrix on both backends (#768 stage
    # 2b), slowest of the a36e9b997c runs, macOS host, 2026-11-25.
    ("layerfs-store-service", "commit_fused", "sizes"): 38.0,
    ("layerfs-store-service", "commit_fused", "sizes_bytes"): 23.5,
    ("layerfs-store-service", "commit_fused", "sizes_moves"): 47.0,
    ("layerfs-store-service", "commit_fused", "sizes_rounds"): 22.5,
    ("layerfs-store-service", "commit_fused_sizes_seeded"): 60.6,
    # Independent verification suite of the fused Commit (#768), serial runs on
    # the macOS host, 2026-11-25.
    # Split into nine binaries by the writer reopen's fix round (warm halves,
    # cold quarters, raced ninths), a direct Commit every fifth run of a part
    # and the audit deadline scaled by located objects (review round 2),
    # --test-threads 3, macOS host at a 1-minute load of 3-7 on 14 cores,
    # 2026-11-26.
    ("layerfs-store-service", "allocators", "cold_a"): 31.0,
    ("layerfs-store-service", "allocators", "cold_b"): 30.2,
    # Joined in one `allocators` binary (#828) the 21 sweeps ran past 120 s
    # (2026-12-08): the other modules are binaries of their own again, each
    # pair or triple of sweeps one binary; figures as for the modules above.
    ("layerfs-store-service", "allocators_cold_cd"): 31.0,
    ("layerfs-store-service", "allocators_warm"): 38.1,
    ("layerfs-store-service", "allocators_raced"): 38.5,
    ("layerfs-store-service", "allocators_raced_b"): 38.3,
    ("layerfs-store-service", "allocators_raced_c"): 38.4,
    ("layerfs-store-service", "commit_abort_paused_commit_sweeps"): 69.5,
    # Binaries of their own again (2026-12-08): joined in `commit_abort`
    # they ran its sweeps past 120 s.
    ("layerfs-store-service", "commit_abort_paused_third_a"): 45.6,
    ("layerfs-store-service", "commit_abort_paused_third_b"): 45.9,
    ("layerfs-store-service", "ids", "generation_and_kept_ids"): 29.7,
    ("layerfs-store-service", "commit_model", "differential_faults"): 16.1,
    ("layerfs-store-service", "commit_abort", "fused_injected_aborts"): 10.8,
    ("layerfs-store-service", "commit_model", "history_readback"): 10.0,
    ("layerfs-store-service", "commit_model", "two_daemons_one_branch"): 7.7,
    ("layerfs-store-service", "commit_model", "edge_commits"): 7.3,
    ("layerfs-store-service", "commit_abort", "fallback_custody"): 23.9,
    ("layerfs-store-service", "ids", "ordinal_cycles"): 11.2,
    ("layerfs-store-service", "ids", "two_services_rounds"): 55.2,
    # Third independent #768 round at 02059c5435, --test-threads 3, macOS host,
    # 2026-11-25. failed_save ran in three bounded invocations (its two
    # 6,000-file PostgreSQL halves alone); the figure is their sum.
    ("layerfs-store-service", "ids", "interleavings"): 33.5,
    # release_faults left `commit_abort` for two binaries of its own
    # (2026-12-08): the reverse sweeps with the held release, and the
    # in-order sweeps; 46.6 s for the module before the split.
    ("layerfs-store-service", "commit_abort_release"): 46.6,
    ("layerfs-store-service", "commit_abort_release_in_order"): 46.6,
    ("layerfs-store-service", "commit_abort_failed_save"): 192.5,
    # #768 review fixes, --test-threads 3, macOS host, 2026-11-25: the idle
    # reader's check waits its 5 s cap once.
    ("layerfs-store-service", "postgresql", "reader_idle"): 6.6,
    # The independent #768 tester's binaries, same host and day.
    ("layerfs-store-service", "postgresql", "stale_reader"): 9.1,
    ("layerfs-store-service", "postgresql", "interleave"): 7.0,
    # The independent writer-reopen tester's binaries, --test-threads 3,
    # macOS host at a 1-minute load of 13-25, 2026-11-26 (the reopen sweep is
    # four half-flight tests).
    ("layerfs-store-service", "writer_reopen_sweep"): 86.4,
    ("layerfs-store-service", "writer_reopen", "resolve_sweep"): 20.2,
    ("layerfs-store-service", "writer_reopen", "races"): 14.9,
    # The second writer-reopen round's audit measurement (one warm half-flight
    # sweep, then the audit), same host, load 5-6, 2026-11-26. Its other
    # binaries take under 5 s.
    ("layerfs-store-service", "writer_reopen", "audit_cost"): 38.2,
    # `store upgrade` on the PostgreSQL fixture, one restore per case, and
    # the cut at each of its 42 server messages (#804), macOS host, 2026-11-25.
    ("layerfs-persistence", "upgrade", "postgresql"): 5.0,
    ("layerfs-persistence", "upgrade", "postgresql_wire"): 12.16,
}

# (package, test target): build CPU seconds in the cold mold build of CI run
# 39924955411 (4-CPU runner, test profile without debuginfo).
HEAVY = {
    ("layerfs-sandbox", "mount_control"): 20.6,
    ("layerfs-daemon", "store", "commit"): 19.1,
    # #828 joined eleven captured_namespace* binaries of layerfs-workspace
    # (9.3, 9.0, 9.0, 9.0, 8.4, 8.3, 7.2, 6.5, 6.4, 6.0, 5.7) into one: their sum,
    # an upper bound until the next CI run measures it.
    ("layerfs-vfs", "captured_namespace"): 84.8,
    # directory_links_install (6.0) is a module of the namespace binary (#828).
    ("layerfs-vfs", "namespace"): 6.0,
    ("layerfs-project", "acquisition", "backed"): 5.5,
    ("layerfs-project", "init", "complete_root"): 5.1,
    ("layerfs-content", "filesystem_pages_localized"): 5.0,
}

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
}

# SDK timings are recorded above without adding the owner-excluded API to CI.
# unmount_stalled's timing is recorded above; it runs in the mount lane.
NIGHTLY = {
    target
    for target in set(SLOW) | set(HEAVY)
    if target[0] != "layerfs-node"
    and not (target[0] == CONTROL_PACKAGE and target[1] in API_MOUNT_TARGETS)
    and target != (MOUNT_PACKAGE, "unmount_stalled")
}


class Fault(NamedTuple):
    package: str
    features: tuple
    binary: str
    requires: str | None
    serial: bool
    wide: bool
    tests: tuple


def fault(package, binary, *tests, features=(), requires=None, serial=False, wide=False):
    """One FAULT row: the tests of one test binary of `package`, built with its `features`.

    `requires` names the one host facility the tests need (HOST_GATES). `serial` tests hold
    one database or one process limit between them
    (docs/lesson/testing/one-database-one-test-binary.md). A `wide` sweep runs only on request.
    """
    return Fault(package, features, binary, requires, serial, wide, tests)


# layerfs-project#217: the tests behind #210-#217 that a panic, a crash, a hang or a refused
# thread must leave serving. `fault` runs each one alone.
FAULT = (
    fault(
        "layerfs-storage", "encoding", "codec_frames::every_truncation_of_a_valid_frame_is_refused_without_panicking"
    ),
    fault("layerfs-home", "call", "table_lock::a_table_lock_is_taken_back_from_a_holder_that_panicked"),
    fault("layerfs-cli", "command_line", "closed_streams::a_stdout_that_cannot_be_written_exits_125_without_panicking"),
    fault("layerfs-cli", "host_worker_load", "calls::callers_queued_behind_slow_calls_wait_past_the_hello_deadline"),
    fault("layerfs-cli", "host_worker", "crash::a_killed_cli_caller_does_not_strand_the_other_nine"),
    fault(
        "layerfs-cli",
        "host_worker_writes",
        "streamed::a_killed_worker_leaves_unsent_writes_refused_and_sent_ones_unknown",
    ),
    fault("layerfs-cli", "exec", "cancel_worker::an_unreachable_worker_answers_unknown_and_changes_nothing"),
    fault(
        "layerfs-daemon",
        "store",
        "reader_lifecycle::a_poisoned_reader_is_retained_with_one_original_cause_at_shutdown",
    ),
    fault(
        "layerfs-daemon",
        "application",
        "accept_failures::out_of_descriptors_the_daemon_keeps_serving_and_its_workspace",
        "slot_state::guard_drop_releases_the_slot_and_records_once",
        "slot_state::a_panic_in_one_holder_leaves_the_table_whole_for_the_next",
    ),
    fault(
        "layerfs-daemon",
        "application",
        "daemon_slots::concurrent_failures_do_not_deadlock_or_leak",
        "daemon_slots::idle_clients_are_reclaimed_for_a_new_connection",
        "daemon_slots::in_flight_expiry_records_expired_and_closes_the_socket",
        "daemon_slots::no_vacant_slot_writes_the_capacity_notice",
        "daemon_slots::reclaim_closes_the_named_worker_and_answers_invalid_on_mismatch",
        "daemon_slots::reserved_slot_serves_recovery_and_refuses_everything_else",
        "daemon_slots::thread_limit_a_worker_the_os_refused_closes_its_connection_before_the_hello",
        "daemon_slots::undecodable_records_do_not_consume_control_slots",
        serial=True,
    ),
    fault(
        "layerfs-fuse",
        "request",
        "dispatch::panic_keeps_its_original_future_and_leaves_the_peer_usable",
        "dispatch::panic_in_serve_with_runs_retained_and_panic_hooks_once_without_dropping_future",
        "dispatch::retained_in_serve_with_runs_retained_hook_before_dropping_future",
        "dispatch::panicking_hook_keeps_the_reply_hook_and_the_release_running",
    ),
    fault(
        "layerfs-nfs",
        "export",
        "fenced::terminal_io_replies_decode_cleanly_for_every_rfc1813_and_mount_class",
        "fenced::broken_stderr_pipe_still_fences_replies_io_and_releases_tickets",
        "fenced::panicking_retained_hook_still_fences_answers_io_and_keeps_tickets",
        "lifecycle::accept_flood_during_try_shutdown_drains_within_deadline",
        "lifecycle::accept_flood_during_try_shutdown_leaves_a_short_drain_wait_its_budget",
        "lifecycle::unjoined_try_shutdown_defers_kernel_release_until_last_worker_exits",
        "lifecycle::unjoined_export_releases_on_a_later_stop_once_its_last_call_ends",
        "lifecycle::try_shutdown_reports_release_panic_and_keeps_held_resources",
        "lifecycle::try_shutdown_with_a_drain_wait_beyond_the_clock_stops_the_export",
        "lifecycle::try_shutdown_with_zero_drain_wait_wakes_idle_accept_loop",
        "lifecycle::try_shutdown_succeeds_while_diagnostic_arc_is_held",
    ),
    fault(
        "layerfs-nfs",
        "write",
        "two_window_write_panic_notifies_retained_before_reply_and_releases_ticket_after",
        "ordinary_write_failure_is_kept_without_refusing_commit",
        "reply_attempted_panic_after_write_reply_keeps_single_reply_fences_terminal_and_wakes_capture",
        "reply_attempted_panic_keeps_its_ticket_and_releases_the_call_s_other_tickets",
        "panicking_retained_telling_keeps_its_ticket_and_releases_the_call_s_other_tickets",
        "first_panicking_release_fences_the_export_before_the_rest_are_released",
        "revoked_mount_with_owed_ticket_still_refuses_commit",
    ),
    fault(
        "layerfs-daemon",
        "daemon_fault",
        "commit_panic_clears_committing_and_allows_force_unmount",
        "make_room_panic_preserves_state_lock_and_allows_unmount",
        "nfs_failed_attach_panic_clears_after_unrelated_local_ticket_settles",
        "nfs_failed_attach_panic_clears_capture_fence_after_revoke",
        "nfs_failed_attach_panic_refuses_while_ticket_stays_pending_then_clears",
        "nfs_mutation_panic_wakes_commit_waiting_in_capture_readiness",
        "nfs_release_panic_keeps_lane_custody_and_never_revokes_mount",
        "nfs_request_panic_fences_export_and_refuses_commit_at_commit_kernel",
        "nfs_teardown_panic_retains_export_and_allows_force_unmount",
        "nfs_unjoined_teardown_retains_immutable_join_custody_and_releases_on_drop",
        "nfs_unmount_completes_while_export_held_diagnostics_runs",
        "nfs_uptodate_commit_racing_unmount_never_returns_missing",
        "post_publish_commit_panic_clears_committing_and_allows_force_unmount",
        "reclaim_step_panic_clears_poison_and_running_deletes_overlay_and_continues",
        "teardown_panic_clears_closing_and_allows_force_unmount",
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
    fault(
        "layerfs-persistence",
        "sqlite_compact",
        "compact::a_panic_out_of_a_run_marks_its_record_returned",
    ),
    fault(
        "layerfs-persistence",
        "upgrade",
        "sqlite::a_panicking_phase_callback_unwinds_and_releases_the_writer_lane",
    ),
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
        features=("store-fault",),
        serial=True,
    ),
    fault("layerfs-store", "bucket", "doctor_deadline::expired_budget_sends_no_request"),
    fault(
        "layerfs-inspect",
        "inspect_admission",
        "the_third_request_is_busy_and_a_stuck_one_is_abandoned_at_the_hard_deadline",
    ),
    fault(
        "layerfs-sandbox",
        "lifecycle",
        "dead_daemon::a_dead_daemon_s_mounts_are_cleared_before_its_store_s_next_daemon",
    ),
    fault(
        "layerfs-store",
        "backup",
        "progress::a_panic_in_the_transfer_returns_an_error_after_its_updates",
        "progress::thread_limit_a_transfer_whose_thread_did_not_start_is_refused_unrun",
    ),
    fault(
        "layerfs-sandbox",
        "daemon",
        "capacity_read::a_trickling_daemon_is_fenced_at_the_deadline",
        "capacity_read::thread_limit_a_fence_the_os_refused_refuses_the_read_unsent",
        "exec_start_race::a_cancel_before_registration_is_consumed_by_start_on_each_record_route",
        "exec_start_race::a_cancel_before_the_command_runs_is_answered_cancelled_and_its_owner_ends_it",
        "exec_start_race::a_claimed_detached_machine_record_without_stop_does_not_report_sigkill_on_concurrent_cancel",
        "exec_start_race::a_claimed_detached_record_blocks_reuse_and_preserves_cas_across_concurrent_cancel",
        "exec_start_race::a_command_told_its_handle_first_is_cancelled_through_it",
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
        features=("worker-fault",),
    ),
    fault(
        "layerfs-api",
        "sandbox",
        "lost::a_sandbox_killed_behind_controls_back_is_lost_until_removed",
        "exec_background::workspace_exec_answers_on_root_exit_reports_output_held_and_cancel_ends_descendant",
        "exec_background::sandbox_remove_force_ends_lingering_descendant",
        features=("machine",),
        requires="host_mount",
    ),
    fault(
        "layerfs-sandbox",
        "namespaces",
        "exec_threads::thread_limit_a_command_whose_waiter_did_not_start_is_refused_with_nothing_launched",
        "lifecycle::a_command_running_when_its_sandbox_is_killed_ends_without_a_status",
        requires="linux",
    ),
    fault(
        "layerfs-daemon",
        "daemon_fault_fuse",
        "fuse_mount_unmounted_from_outside_with_nothing_retained_keeps_commit_available",
        "fuse_post_applied_mutation_panic_wakes_commit_in_capture_and_force_unmount_stops_at_requests",
        "fuse_read_panic_sends_eio_and_refuses_commit_at_commit_kernel",
        "fuse_writeback_write_panic_during_fsync_fails_commit_at_commit_writeback",
        "mounted_fuse_commit_publish_panic_allows_force_unmount_and_removes_overlay",
        "mounted_fuse_post_publish_commit_panic_preserves_published_for_force_unmount",
        "mounted_fuse_teardown_panic_retains_session_and_allows_force_unmount",
        features=("daemon-fault",),
        requires="linux_fuse",
        serial=True,
    ),
    fault(
        "layerfs-daemon",
        "kernel",
        "forget_underflow::fp31_a_kernel_forget_of_a_row_the_owner_port_removed_is_retained_"
        "and_unmount_stops_at_requests",
        "forget_underflow::fp31_a_kernel_forget_of_two_against_a_row_of_one_underflows_and_the_row_keeps_exactly_one",
        "reader_health::fp27_a_quarantined_workspace_reader_is_never_reopened_or_borrowed_by_its_sibling",
        requires="linux_fuse",
    ),
    fault(
        "layerfs-daemon",
        "mounted",
        "failure_scope::a_quarantined_workspace_reader_keeps_its_failure_while_a_sibling_still_reads",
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
        "base_files_kill::a_backend_killed_at_any_message_of_a_batched_base_file_commit",
        "base_files_kill::a_backend_killed_at_any_message_of_a_commit_whose_lengths_are_not_located",
        "directories::a_connection_dropped_at_any_message_of_a_spread_commit",
        "directories::the_backend_killed_at_any_message_of_a_spread_commit",
        "drop::a_connection_dropped_at_any_message_of_a_warm_commit",
        "first_drop::a_connection_dropped_at_any_message_of_a_first_commit",
        "first_kill::the_backend_killed_at_any_message_of_a_first_commit",
        "kill::the_backend_killed_at_any_message_of_a_warm_commit",
        "race_custody::a_backend_killed_in_the_fallback_publication_keeps_the_workspace",
        "race_custody::a_connection_dropped_after_the_race_refusal_does_not_fall_back",
        "race_custody::a_connection_dropped_in_the_fallback_publication_keeps_the_workspace",
        "race_drop::a_connection_dropped_at_any_message_of_a_raced_commit_part_0",
        "race_drop::a_connection_dropped_at_any_message_of_a_raced_commit_part_1",
        "race_drop::a_connection_dropped_at_any_message_of_a_raced_commit_part_2",
        "race_drop::a_connection_dropped_at_any_message_of_a_raced_commit_part_3",
        "race_kill::the_backend_killed_at_any_message_of_a_raced_commit_part_0",
        "race_kill::the_backend_killed_at_any_message_of_a_raced_commit_part_1",
        "race_kill::the_backend_killed_at_any_message_of_a_raced_commit_part_2",
        "race_kill::the_backend_killed_at_any_message_of_a_raced_commit_part_3",
        "similar_drop::a_connection_dropped_at_any_message_of_a_similar_files_commit",
        "similar_kill::a_backend_killed_at_any_message_of_a_similar_files_commit",
        requires="postgres",
        serial=True,
    ),
    fault(
        "layerfs-store-service",
        "commit_fault_wide",
        "drop_0::a_connection_dropped_at_a_wide_commit_message_share_0",
        "drop_0::a_connection_dropped_at_a_wide_commit_message_share_1",
        "drop_1::a_connection_dropped_at_a_wide_commit_message_share_2",
        "drop_1::a_connection_dropped_at_a_wide_commit_message_share_3",
        "drop_2::a_connection_dropped_at_a_wide_commit_message_share_4",
        "drop_2::a_connection_dropped_at_a_wide_commit_message_share_5",
        "drop_3::a_connection_dropped_at_a_wide_commit_message_share_6",
        "drop_3::a_connection_dropped_at_a_wide_commit_message_share_7",
        "kill_0::the_backend_killed_at_a_wide_commit_message_share_0",
        "kill_0::the_backend_killed_at_a_wide_commit_message_share_1",
        "kill_1::the_backend_killed_at_a_wide_commit_message_share_2",
        "kill_1::the_backend_killed_at_a_wide_commit_message_share_3",
        "kill_2::the_backend_killed_at_a_wide_commit_message_share_4",
        "kill_2::the_backend_killed_at_a_wide_commit_message_share_5",
        "kill_3::the_backend_killed_at_a_wide_commit_message_share_6",
        "kill_3::the_backend_killed_at_a_wide_commit_message_share_7",
        requires="postgres",
        serial=True,
        wide=True,
    ),
)

# `(file, requires)`: `node --test --test-reporter=tap` counts a `# SKIP` line as not_run.
FAULT_JS = (
    ("api/node/test/calls/concurrency.test.mjs", None),
    ("api/node/test/native/panic.test.mjs", None),
    ("api/node/test/native/thread-budget.test.mjs", None),
    ("api/mcp/test/protocol/concurrency.test.mjs", "mcp_deps"),
)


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
        if package == CONTROL_PACKAGE and name in API_MOUNT_TARGETS:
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


def fast_targets(meta):
    whole = {key for key in NIGHTLY | set(mount_targets(meta)) if len(key) == 2}
    return sorted({(package, name) for package, name, _ in test_targets(meta)} - whole)


def missing_listed(meta):
    """Listed keys whose binary, or whose module in it, no longer exists."""
    sources = {(package, name): source for package, name, source in test_targets(meta)}
    gone = []
    for key in NIGHTLY | set(FEATURED):
        source = sources.get(key[:2])
        if source is None:
            gone.append(key)
        elif len(key) == 3:
            path = source.parent / key[2].replace("::", "/")
            if not (path.with_suffix(".rs").exists() or (path / "mod.rs").exists()):
                gone.append(key)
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
    return whole if len(key) == 2 else f"({whole} & test(/^{key[2]}::/))"


def ids(keys):
    return " | ".join(ident(key) for key in sorted(keys))


def lane_targets(lane, meta):
    if lane == "fast":
        return fast_targets(meta)
    if lane == "nightly":
        return sorted({key[:2] for key in NIGHTLY})
    raise SystemExit(f"unknown lane {lane!r}: use fast or nightly")


def filter_for(lane, meta):
    if lane == "nightly":
        return ids(NIGHTLY)
    if lane == "fast":
        return f"not ({ids(NIGHTLY | set(mount_targets(meta)))})"
    raise SystemExit(f"unknown lane {lane!r}: use fast or nightly")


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


TEST_TIMEOUT = 120
LIST_TIMEOUT = 30
# A cold build of the whole inventory is long; the bound is for a cargo that hangs.
BUILD_TIMEOUT = 1800
RUST_SKIP_RE = re.compile(r"^\s*(?:NOT_RUN|SKIPPED)(?:[:(\s]|$)", re.MULTILINE)
TAP_TEST_RE = re.compile(r"^(not ok|ok) \d+ - (.+)$", re.MULTILINE)
MCP_SDK_PLACES = ("api/mcp", "api", ".")
ADDON_BUILDS = (
    ("node", "api/scripts/native-addon.mjs", "--debug"),
    ("cargo", "+1.85.1", "build", "--locked", "-p", "layerfs-node", "--example", "test_addon"),
)


class Host(NamedTuple):
    """What the host gates read; `this_host()` reads the machine the runner is on."""

    platform: str
    fuse: bool
    root: bool
    fusermount: str | None
    postgres: bool
    mcp_sdk: bool


def this_host():
    return Host(
        platform=sys.platform,
        fuse=Path("/dev/fuse").exists(),
        root=os.geteuid() == 0,
        fusermount=shutil.which("fusermount3"),
        postgres=bool(os.environ.get("LAYERFS_TEST_POSTGRES_URL")),
        mcp_sdk=any((ROOT / place / "node_modules/@modelcontextprotocol/sdk").exists() for place in MCP_SDK_PLACES),
    )


def mountable(host):
    """macOS, or Linux where an ordinary user's FUSE mount works: /dev/fuse, not root and fusermount3."""
    return host.platform == "darwin" or (host.platform == "linux" and host.fuse and not host.root and host.fusermount)


HOST_GATES = {
    "linux": lambda host: None if host.platform == "linux" else "requires Linux",
    "linux_fuse": lambda host: None if host.platform == "linux" and host.fuse else "requires Linux /dev/fuse",
    "host_mount": lambda host: None if mountable(host) else "requires a host mount",
    "postgres": lambda host: None if host.postgres else "LAYERFS_TEST_POSTGRES_URL unset",
    "mcp_deps": lambda host: None if host.mcp_sdk else "missing @modelcontextprotocol/sdk; run npm --prefix api/mcp ci",
}


def host_refusal(requires, host):
    """Why a test that `requires` a host facility cannot run on `host`; None when it can."""
    if requires is None:
        return None
    return HOST_GATES[requires](host)


def admitted_faults(host, include_wide):
    """`(rows, refused)`: the FAULT rows whose gates let them run on `host`, and
    `(subject, reason)` for each test the gates refuse."""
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
    """`(suites, refused)`: the FAULT_JS `(file, requires)` rows the host may run, and
    `(subject, reason)` for the rest."""
    suites, refused = [], []
    for path, requires in FAULT_JS:
        reason = host_refusal(requires, host)
        if reason:
            refused.append((f"node {path}", reason))
        else:
            suites.append((path, requires))
    return suites, refused


def test_builds(rows):
    """`[(package, features, binaries)]`: one build per package and feature set, in FAULT order."""
    groups = {}
    for row in rows:
        binaries = groups.setdefault((row.package, row.features), [])
        if row.binary not in binaries:
            binaries.append(row.binary)
    return [(package, features, binaries) for (package, features), binaries in groups.items()]


def test_build(package, features, binaries):
    """The cargo command that builds one package's test binaries without running them."""
    command = ["cargo", "+1.85.1", "test", "--locked", "-p", package]
    if features:
        command += ["--features", ",".join(features)]
    for binary in binaries:
        command += ["--test", binary]
    return [*command, "--no-run", "--message-format=json"]


def artifacts(output):
    """`{(target name, target kind): executable}` of what cargo built, read from its
    `--message-format json` output."""
    found = {}
    for line in output.splitlines():
        try:
            message = json.loads(line)
        except json.JSONDecodeError:
            continue
        if message.get("executable"):
            found[(message["target"]["name"], message["target"]["kind"][0])] = message["executable"]
    return found


def bounded(run, command, timeout, **options):
    """`(exit code, stdout, stderr)` of a command stopped at `timeout` seconds; the code is
    None when it reached it."""
    try:
        done = run(command, capture_output=True, text=True, timeout=timeout, **options)
    except subprocess.TimeoutExpired as expired:
        return None, settled(expired.stdout), settled(expired.stderr)
    return done.returncode, done.stdout, done.stderr


def settled(part):
    """A stopped command's partial output as text (it is bytes even under `text=True`)."""
    return part.decode(errors="replace") if isinstance(part, bytes) else part or ""


def tail(output, lines=20):
    """The last `lines` lines of a command's output, what a failure is read from."""
    return "\n".join(output.splitlines()[-lines:]).strip()


def unfinished(code, timeout, output):
    """Why a command that was to exit 0 did not; None when it did."""
    if code is None:
        return f"reached {timeout} s and was stopped"
    if code != 0:
        return f"exit {code}: {tail(output)}"
    return None


def indented(text):
    return "\n".join(f"    {line}" for line in text.splitlines())


def report(tally, verdict, subject, detail=""):
    """Count one outcome and print it, the evidence under its line."""
    tally[verdict] += 1
    first, _, evidence = detail.partition("\n")
    print(f"{verdict.upper():<7} {subject}" + (f" ({first})" if first else ""), flush=True)
    if evidence:
        print(indented(evidence))


def prerequisite(run, command):
    """`(why the build did not exit 0 in time, or None, its stdout, its stderr)`."""
    print(f"fault: {' '.join(command)}", flush=True)
    code, out, err = bounded(run, list(command), BUILD_TIMEOUT, cwd=ROOT)
    return unfinished(code, BUILD_TIMEOUT, err or out), out, err


def listed(run, exe):
    """`(names, why)`: the tests `exe` lists; `why` is None, or why the listing cannot be trusted."""
    code, out, err = bounded(run, [exe, "--list", "--format", "terse"], LIST_TIMEOUT)
    if code is None:
        return set(), f"--list reached {LIST_TIMEOUT} s and was stopped"
    if code != 0:
        return set(), f"--list exit {code}: {tail(err or out)}"
    return {line.removesuffix(": test") for line in out.splitlines() if line.endswith(": test")}, None


def rust_verdict(name, code, stdout, stderr):
    """`(verdict, detail)` of one libtest run: `not_run` when the `ok` line comes with a
    `NOT_RUN` or `SKIPPED` line, `failed` when the run did not exit 0 with that line, else `passed`."""
    if code is None:
        return "failed", f"reached {TEST_TIMEOUT} s and was stopped"
    if code != 0:
        return "failed", f"exit {code}"
    if f"test {name} ... ok" not in stdout:
        return "failed", "exit 0 without its ok line"
    output = stdout + stderr
    skip = RUST_SKIP_RE.search(output)
    if skip is None:
        return "passed", ""
    return "not_run", output[skip.end() :].partition("\n")[0].strip() or skip.group().strip()


def tap_results(output):
    """`[(name, verdict, directive)]` of a TAP run's top-level tests: an `ok` line that carries
    `# SKIP` is `not_run`, a `not ok` line `failed` and any other `ok` line `passed`."""
    results = []
    for status, text in TAP_TEST_RE.findall(output):
        name, _, directive = text.partition(" # ")
        skipped = status == "ok" and directive.startswith("SKIP")
        verdict = "not_run" if skipped else "passed" if status == "ok" else "failed"
        results.append((name, verdict, directive))
    return results


def build_binary(run, package, binary):
    """Build `binary` of `package` and return `(executable, why it failed or None)`."""
    command = ["cargo", "+1.85.1", "build", "--locked", "-p", package, "--bin", binary, "--message-format=json"]
    why, out, _ = prerequisite(run, command)
    executable = artifacts(out).get((binary, "bin")) if why is None else None
    if why is None and executable is None:
        why = f"left no {binary} binary"
    return executable, why


def build_prerequisites(run, tally, rows, suites):
    """Build the binaries the tests launch; one that fails fails its tests at once.
    `(the rows and suites left to run, the environment their commands run with)`."""
    env = dict(os.environ)
    # `.cargo/config.toml` gives cargo's own processes an author (#1104); these are started here.
    env.setdefault("LAYERFS_AUTHOR", "cargo")
    if any(row.requires == "host_mount" for row in rows):
        daemon, why = build_binary(run, "layerfs-daemon", "layerfs-daemon")
        if daemon:
            env.setdefault("LAYERFS_DAEMON", daemon)
        else:
            for row in rows:
                if row.requires == "host_mount":
                    for name in row.tests:
                        report(tally, "failed", f"{row.package} {row.binary} {name}", f"the daemon build {why}")
            rows = [row for row in rows if row.requires != "host_mount"]
    if any(requires == "mcp_deps" for _, requires in suites):
        cli, why = build_binary(run, "layerfs-cli", "layerfs")
        if cli:
            env.setdefault("LAYERFS_CLI", cli)
        else:
            for path, requires in suites:
                if requires == "mcp_deps":
                    report(tally, "failed", f"node {path}", f"the cli build {why}")
            suites = [suite for suite in suites if suite[1] != "mcp_deps"]
    return rows, suites, env


def build_tests(run, rows):
    """`{(package, features, binary): (executable, why its tests cannot run or None)}`: one
    `--no-run` build per package and feature set."""
    binaries = {}
    for package, features, names in test_builds(rows):
        command = test_build(package, features, names)
        print(f"fault: {' '.join(command)}", flush=True)
        code, out, err = bounded(run, command, BUILD_TIMEOUT, cwd=ROOT)
        why = unfinished(code, BUILD_TIMEOUT, err or out)
        found = {} if why else artifacts(out)
        for name in names:
            executable = None if why else found.get((name, "test"))
            missing = why or (None if executable else f"cargo built no {name} test binary")
            binaries[(package, features, name)] = (executable, missing)
    return binaries


def run_rust(run, tally, rows, binaries, env):
    """Run each admitted Rust test alone, once `--list` names it."""
    listings = {}
    for row in rows:
        subject = f"{row.package} {row.binary}"
        executable, why = binaries[(row.package, row.features, row.binary)]
        names = set()
        if why is None:
            if executable not in listings:
                listings[executable] = listed(run, executable)
            names, why = listings[executable]
        for name in row.tests:
            missing = why or (f"--list names {len(names)} tests, not this one" if name not in names else None)
            if missing:
                report(tally, "failed", f"{subject} {name}", missing)
                continue
            command = [executable, "--exact", name, "--nocapture", *(["--test-threads=1"] if row.serial else [])]
            started = time.monotonic()
            code, out, err = bounded(run, command, TEST_TIMEOUT, cwd=ROOT, env=env)
            verdict, detail = rust_verdict(name, code, out, err)
            if verdict == "failed":
                detail += "\n" + tail(f"{out}\n{err}")
            report(tally, verdict, f"{subject} {name}", detail or f"{time.monotonic() - started:.2f} s")


def run_node(run, tally, suites, env, addon):
    """Run each admitted Node suite under TAP and count its top-level tests."""
    for path, _ in suites:
        subject = f"node {path}"
        if addon:
            report(tally, "failed", subject, f"the addon build {addon}")
            continue
        command = ["node", "--test", "--test-reporter=tap", path]
        code, out, err = bounded(run, command, TEST_TIMEOUT, cwd=ROOT, env=env)
        results = tap_results(out)
        failed = [name for name, verdict, _ in results if verdict == "failed"]
        for name, verdict, directive in results:
            report(tally, verdict, f"{subject} {name}", directive)
        if not results or (code != 0 and not failed):
            report(tally, "failed", subject, unfinished(code, TEST_TIMEOUT, out + err) or "ran no test")
        elif failed:
            print(indented(tail(f"{out}\n{err}")))


def run_fault(include_wide=False, run=subprocess.run, host=None):
    """Run the fault inventory on `host`, printing every outcome; `(passed, failed, not_run)`."""
    host = this_host() if host is None else host
    tally = Counter()
    rows, refused = admitted_faults(host, include_wide)
    suites, refused_suites = admitted_suites(host)
    for subject, reason in [*refused_suites, *refused]:
        report(tally, "not_run", subject, reason)
    rows, suites, env = build_prerequisites(run, tally, rows, suites)
    binaries = build_tests(run, rows)
    addon = None
    if suites:
        for command in ADDON_BUILDS:
            addon, _, _ = prerequisite(run, list(command))
            if addon:
                break
    run_rust(run, tally, rows, binaries, env)
    run_node(run, tally, suites, env, addon)
    passed, failed, not_run = (tally[verdict] for verdict in ("passed", "failed", "not_run"))
    print(f"fault summary: passed={passed} failed={failed} not_run={not_run}")
    return passed, failed, not_run


def main(argv, run=subprocess.run):
    if not argv:
        raise SystemExit(__doc__)
    if argv[0] == "fault" and argv[1:] in ([], ["--include-wide"]):
        return int(run_fault("--include-wide" in argv, run)[1] > 0)
    meta = metadata()
    gone = missing_listed(meta)
    if gone:
        raise SystemExit(f"SLOW or HEAVY names targets that no longer exist: {gone}")
    if argv[0] == "filter" and len(argv) == 2:
        print(filter_for(argv[1], meta))
    elif argv[0] == "targets" and len(argv) == 2:
        print(test_flags(lane_targets(argv[1], meta)))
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
    sys.exit(main(sys.argv[1:]))
