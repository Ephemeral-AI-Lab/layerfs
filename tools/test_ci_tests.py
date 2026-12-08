import io
import json
import os
import subprocess
import sys
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import ci_tests  # noqa: E402


class SelectionAgainstTheTree(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.meta = ci_tests.metadata()

    def test_every_listed_target_exists_and_groups_do_not_overlap(self):
        self.assertEqual(ci_tests.missing_listed(self.meta), [])
        mount = set(ci_tests.mount_targets(self.meta))
        self.assertFalse(set(ci_tests.SLOW) & set(ci_tests.HEAVY))
        self.assertFalse(ci_tests.NIGHTLY & mount)

    def test_fast_targets_leave_out_every_nightly_and_mount_target(self):
        fast = set(ci_tests.fast_targets(self.meta))
        self.assertFalse(fast & (ci_tests.NIGHTLY | set(ci_tests.mount_targets(self.meta))))
        self.assertIn(("layerfs-overlay", "custody"), fast)
        self.assertNotIn(("layerfs-vfs", "captured_namespace"), fast)
        # an area binary with only some modules listed is built, its modules filtered
        self.assertIn(("layerfs-store-service", "history"), fast)
        self.assertIn(("layerfs-daemon", "unmount"), fast)
        flags = ci_tests.test_flags(ci_tests.lane_targets("fast", self.meta)).split()
        self.assertEqual(flags.count("--test"), len({name for _, name in fast}))
        self.assertNotIn("mount_control", flags)

    def test_featured_targets_exist_are_gated_and_grouped_by_feature(self):
        sources = {(package, name): source for package, name, source in ci_tests.test_targets(self.meta)}
        features = {package["name"]: package["features"] for package in self.meta["packages"]}
        for (package, name), (feature, _) in ci_tests.FEATURED.items():
            self.assertIn(feature, features[package])
            self.assertNotIn(feature, features[package].get("default", []))
            source = sources[(package, name)]
            whole = f'#![cfg(feature = "{feature}")]' in source.read_text().splitlines()
            # an area binary may gate only the tests that need the feature
            ignored = f'#[cfg_attr(not(feature = "{feature}"), ignore'
            some = source.name == "main.rs" and any(ignored in file.read_text() for _, file in ci_tests.modules(source))
            self.assertTrue(whole or some, f"{package} {name} is not gated on {feature}")
            self.assertNotIn((package, name), ci_tests.NIGHTLY)
        groups = list(ci_tests.featured_groups())
        self.assertIn(("layerfs-api", "machine", "--test doctors --test project --test sandbox --test store"), groups)
        self.assertIn(("layerfs-api", "worker-fault", "--test worker_fault"), groups)
        self.assertIn(("layerfs-cli", "store-fault", "--test stage_stop"), groups)
        self.assertIn(("layerfs-daemon", "daemon-fault", "--test daemon_fault --test daemon_fault_fuse"), groups)
        self.assertIn(("layerfs-persistence", "store-fault", "--test store_fault"), groups)
        self.assertIn(("layerfs-store", "store-fault", "--test export_race --test store_fault"), groups)
        self.assertEqual(len(groups), len({(package, feature) for package, feature, _ in groups}))

    def test_mount_group_includes_moved_sdk_targets(self):
        mount = ci_tests.mount_targets(self.meta)
        self.assertIn(("layerfs-sandbox", "kernel_application"), mount)
        self.assertIn(("layerfs-sandbox", "observed_application"), mount)
        self.assertIn(("layerfs-daemon", "unmount", "forced_unavailable"), mount)
        self.assertIn(("layerfs-daemon", "unmount_stalled"), mount)
        self.assertIn(("layerfs-daemon", "daemon_fault_fuse"), mount)
        # a portable module of a mixed area binary stays out of the mount lane
        self.assertFalse([key for key in mount if key[-1] in {"lane_merge", "staged_lane_merge"}])
        self.assertNotIn(("layerfs-daemon", "unmount"), mount)

    def test_fast_filter_excludes_the_nightly_groups_and_nightly_selects_them(self):
        fast = ci_tests.filter_for("fast", self.meta)
        nightly = ci_tests.filter_for("nightly", self.meta)
        self.assertTrue(fast.startswith("not ("))
        self.assertIn("(binary_id(layerfs-store-service::history) & test(/^scale_lineage_cap::/))", fast)
        self.assertIn("binary_id(layerfs-sandbox::mount_control)", fast)
        self.assertIn("(binary_id(layerfs-daemon::unmount) & test(/^forced_unavailable::/))", fast)
        self.assertNotIn("forced_unavailable", nightly)
        self.assertEqual(nightly.count("binary_id("), len(ci_tests.NIGHTLY))

    def test_every_fault_row_names_a_test_target_its_features_and_a_declared_gate(self):
        targets = {
            (package["name"], target["name"])
            for package in self.meta["packages"]
            for target in package["targets"]
            if "test" in target["kind"]
        }
        features = {package["name"]: package["features"] for package in self.meta["packages"]}
        for row in ci_tests.FAULT:
            with self.subTest(row=f"{row.package} {row.binary}"):
                self.assertIn((row.package, row.binary), targets)
                self.assertTrue(set(row.features) <= set(features[row.package]))
                self.assertFalse(set(row.features) & set(features[row.package].get("default", [])))
                self.assertIn(row.requires, (None, *ci_tests.HOST_GATES))
                self.assertTrue(row.tests)
        for path, requires in ci_tests.FAULT_JS:
            self.assertTrue((ci_tests.ROOT / path).is_file(), path)
            self.assertIn(requires, (None, *ci_tests.HOST_GATES))


class ExecutablesFromCargoJson(unittest.TestCase):
    def test_binding_tests_stay_out_of_the_ci_lanes(self):
        meta = {
            "packages": [
                {
                    "name": "layerfs-node",
                    "targets": [
                        {
                            "name": "native_discovery",
                            "kind": ["test"],
                            "src_path": "/w/api/crates/layerfs-node/tests/native_discovery.rs",
                        },
                        {
                            "name": "native_admission",
                            "kind": ["test"],
                            "src_path": "/w/api/crates/layerfs-node/tests/native_admission.rs",
                        },
                    ],
                }
            ]
        }
        self.assertEqual(list(ci_tests.test_targets(meta)), [])

    def test_keeps_only_mount_test_binaries(self):
        meta = {"packages": [{"name": "layerfs-daemon", "manifest_path": "/w/engine/crates/layerfs-daemon/Cargo.toml"}]}

        def artifact(name, kind, exe, src_path=None):
            target = {"name": name, "kind": [kind]}
            if src_path:
                target["src_path"] = src_path
            return json.dumps(
                {
                    "reason": "compiler-artifact",
                    "manifest_path": "/w/engine/crates/layerfs-daemon/Cargo.toml",
                    "target": target,
                    "executable": exe,
                }
            )

        lines = [
            "not json",
            artifact("mounted_commit", "test", "/t/mounted_commit-1"),
            artifact("unmount", "test", "/t/unmount-1"),
            artifact("lane_merge", "test", "/t/lane_merge-1"),
            artifact("layerfs-daemon", "bin", "/t/layerfs-daemon"),
        ]
        mount = [
            ("layerfs-daemon", "mounted_commit"),
            ("layerfs-daemon", "unmount", "forced_smoke"),
            ("layerfs-daemon", "unmount", "detach_stages"),
        ]
        found = list(ci_tests.executables(lines, mount, meta))
        daemon = Path("/w/engine/crates/layerfs-daemon")
        self.assertEqual(
            found,
            [
                (daemon, "/t/mounted_commit-1", ""),
                (daemon, "/t/unmount-1", "detach_stages::"),
                (daemon, "/t/unmount-1", "forced_smoke::"),
            ],
        )

    def test_an_area_binary_listed_whole_runs_one_module_per_run(self):
        meta = {"packages": [{"name": "layerfs-daemon", "manifest_path": "/w/d/Cargo.toml"}]}
        with tempfile.TemporaryDirectory() as folder:
            area = Path(folder) / "mounted"
            area.mkdir()
            for name in ("main", "store_read", "coherence"):
                (area / f"{name}.rs").write_text("")
            line = json.dumps(
                {
                    "reason": "compiler-artifact",
                    "manifest_path": "/w/d/Cargo.toml",
                    "target": {"name": "mounted", "kind": ["test"], "src_path": str(area / "main.rs")},
                    "executable": "/t/mounted-1",
                }
            )
            found = list(ci_tests.executables([line], [("layerfs-daemon", "mounted")], meta))
        self.assertEqual(
            found,
            [(Path("/w/d"), "/t/mounted-1", "coherence::"), (Path("/w/d"), "/t/mounted-1", "store_read::")],
        )

    def test_a_module_filter_that_selects_a_sibling_is_refused(self):
        with self.assertRaises(SystemExit):
            ci_tests.module_filter("unmount", ["forced_unmount", "unmount"])


def artifact(name, kind, executable):
    """One cargo `--message-format json` line: what was built for target `name`."""
    return json.dumps({"executable": executable, "target": {"name": name, "kind": [kind]}})


def libtest_ok(name, stderr=""):
    """A libtest run of `name` that passes, with what it wrote to stderr beside it."""
    return 0, f"\nrunning 1 test\ntest {name} ... ok\n\ntest result: ok. 1 passed; 0 failed\n", stderr


TAP = (
    "TAP version 13\n"
    "ok 1 - stays serving\n"
    "ok 2 - under a pids limit # SKIP NOT_RUN: needs a Linux container PIDs limit\n"
    "1..2\n"
)
ALL_SKIPPED = "TAP version 13\nok 1 - under a pids limit # SKIP NOT_RUN: needs a Linux container PIDs limit\n1..1\n"
MCP_SUITE = "api/mcp/test/protocol/concurrency.test.mjs"
# Host(platform, /dev/fuse, root, fusermount3, LAYERFS_TEST_POSTGRES_URL, @modelcontextprotocol/sdk)
MACOS = ci_tests.Host("darwin", False, False, None, False, False)
LINUX = ci_tests.Host("linux", True, False, "/usr/bin/fusermount3", True, True)


class RecordedRuns:
    """A stand-in for `subprocess.run` that answers from cargo's artifact messages, libtest's
    `--list` and `--exact` output and TAP.

    `outcomes` maps a test name to `(exit code, stdout, stderr)`, as `default` does for the
    rest; `listings` replaces a binary's `--list` output and `taps` a suite's
    `(exit code, stdout, stderr)`; `failures` answers `(exit code, stderr)` to every command
    holding each word of its key (a string is one word). `timeout` in place of an answer
    stops the command at its ceiling. Each test binary is `/t/<package>-<binary>-1`.
    """

    def __init__(self, default=libtest_ok, outcomes=None, listings=None, taps=None, tap=(0, TAP, ""), failures=None):
        self.default, self.outcomes, self.listings = default, outcomes or {}, listings or {}
        self.taps, self.tap = taps or {}, tap
        self.failures = {
            ((mark,) if isinstance(mark, str) else mark): answer for mark, answer in (failures or {}).items()
        }
        self.commands = []

    def __call__(self, command, **options):
        self.commands.append((command, options))
        for mark, answer in self.failures.items():
            if all(word in command for word in mark):
                return self.stopped(command, options, answer)
        if command[0] == "cargo" and "--no-run" in command:
            built = [command[at + 1] for at, word in enumerate(command) if word == "--test"]
            lines = "\n".join(artifact(name, "test", f"/t/{command[5]}-{name}-1") for name in built)
            return subprocess.CompletedProcess(command, 0, lines, "")
        if command[:2] == ["cargo", "+1.85.1"] and "--bin" in command:
            binary = command[command.index("--bin") + 1]
            return subprocess.CompletedProcess(command, 0, artifact(binary, "bin", f"/t/{binary}"), "")
        if command[-3:] == ["--list", "--format", "terse"]:
            package, _, binary = command[0].rsplit("/", 1)[1].removesuffix("-1").rpartition("-")
            names = [
                name for row in ci_tests.FAULT if (row.package, row.binary) == (package, binary) for name in row.tests
            ]
            listing = self.listings.get(command[0], "".join(f"{name}: test\n" for name in names))
            return subprocess.CompletedProcess(command, 0, listing, "")
        if "--exact" in command:
            name = command[command.index("--exact") + 1]
            return self.stopped(command, options, self.outcomes.get(name) or self.default(name))
        if command[:2] == ["node", "--test"]:
            return self.stopped(command, options, self.taps.get(command[-1], self.tap))
        return subprocess.CompletedProcess(command, 0, "", "")

    @staticmethod
    def stopped(command, options, answer):
        """`answer` carried out: a timeout raises with the bytes it had written so far."""
        if answer == "timeout":
            raise subprocess.TimeoutExpired(command, options["timeout"], output=b"half a line", stderr=None)
        return subprocess.CompletedProcess(command, *answer)

    def recorded(self, *words):
        """`[(command, its options)]` of the recorded commands that hold each of `words`."""
        return [(command, options) for command, options in self.commands if all(word in command for word in words)]

    def ran(self, *words):
        """The recorded commands that hold each of `words`."""
        return [command for command, _ in self.recorded(*words)]


class FaultGates(unittest.TestCase):
    """Phase 1 of `ci_tests.py fault`: the host admits or refuses each test before anything is built."""

    def test_this_host_reads_the_machine_the_runner_is_on(self):
        host = ci_tests.this_host()
        self.assertEqual(host.platform, sys.platform)
        sdk = any(
            (ci_tests.ROOT / place / "node_modules/@modelcontextprotocol/sdk").exists()
            for place in ci_tests.MCP_SDK_PLACES
        )
        self.assertEqual(host.mcp_sdk, sdk)

    def test_each_gate_names_what_the_host_lacks(self):
        nowhere = ci_tests.Host("win32", False, False, None, False, False)
        for requires, reason in (
            ("linux", "requires Linux"),
            ("linux_fuse", "requires Linux /dev/fuse"),
            ("host_mount", "requires a host mount"),
            ("postgres", "LAYERFS_TEST_POSTGRES_URL unset"),
            ("mcp_deps", "missing @modelcontextprotocol/sdk; run npm --prefix api/mcp ci"),
        ):
            with self.subTest(requires=requires):
                self.assertEqual(ci_tests.host_refusal(requires, nowhere), reason)
                self.assertIsNone(ci_tests.host_refusal(requires, LINUX))
        self.assertIsNone(ci_tests.host_refusal(None, nowhere))

    def test_linux_fuse_needs_the_device_and_a_host_mount_an_ordinary_user(self):
        without = ci_tests.Host("linux", False, False, None, False, False)
        self.assertEqual(ci_tests.host_refusal("linux_fuse", without), "requires Linux /dev/fuse")
        self.assertIsNone(ci_tests.host_refusal("host_mount", ci_tests.Host("darwin", False, True, None, False, False)))
        self.assertIsNone(ci_tests.host_refusal("host_mount", LINUX))
        for host in (
            ci_tests.Host("linux", False, False, "/usr/bin/fusermount3", False, False),
            ci_tests.Host("linux", True, True, "/usr/bin/fusermount3", False, False),
            ci_tests.Host("linux", True, False, None, False, False),
        ):
            with self.subTest(host=host):
                self.assertEqual(ci_tests.host_refusal("host_mount", host), "requires a host mount")

    def test_a_gate_nobody_declared_is_refused_loudly(self):
        with self.assertRaises(KeyError):
            ci_tests.host_refusal("linxu", LINUX)

    def test_the_inventory_splits_between_what_the_host_admits_and_refuses(self):
        every = sum(len(row.tests) for row in ci_tests.FAULT)
        rows, refused = ci_tests.admitted_faults(MACOS, include_wide=False)
        self.assertEqual(sum(len(row.tests) for row in rows) + len(refused), every)
        self.assertEqual(
            {reason for _, reason in refused},
            {
                "requires Linux",
                "requires Linux /dev/fuse",
                "LAYERFS_TEST_POSTGRES_URL unset",
                "wide sweep: pass --include-wide",
            },
        )
        self.assertTrue(all(not row.wide and ci_tests.host_refusal(row.requires, MACOS) is None for row in rows))
        # macOS mounts through its own backend, so the host-mount tests are admitted
        self.assertIn(("layerfs-api", "sandbox"), {(row.package, row.binary) for row in rows})
        wide = "layerfs-store-service commit_fault_wide drop_0::a_connection_dropped_at_a_wide_commit_message_share_0"
        self.assertIn((wide, "wide sweep: pass --include-wide"), refused)
        # asking for the sweep leaves its database gate
        _, refused = ci_tests.admitted_faults(MACOS, include_wide=True)
        self.assertNotIn("wide sweep: pass --include-wide", {reason for _, reason in refused})
        # Linux with /dev/fuse, a database and the SDK admits everything
        self.assertEqual(ci_tests.admitted_faults(LINUX, include_wide=True), (list(ci_tests.FAULT), []))

    def test_the_mcp_suite_waits_for_its_sdk(self):
        self.assertEqual(
            ci_tests.admitted_suites(MACOS),
            (
                [suite for suite in ci_tests.FAULT_JS if suite[1] is None],
                [(f"node {MCP_SUITE}", "missing @modelcontextprotocol/sdk; run npm --prefix api/mcp ci")],
            ),
        )
        self.assertEqual(ci_tests.admitted_suites(LINUX), (list(ci_tests.FAULT_JS), []))

    def test_one_build_covers_a_package_and_feature_set_over_its_admitted_binaries(self):
        self.assertEqual(
            ci_tests.test_build("layerfs-api", ("worker-fault",), ["worker_fault"]),
            [
                "cargo",
                "+1.85.1",
                "test",
                "--locked",
                "-p",
                "layerfs-api",
                "--features",
                "worker-fault",
                "--test",
                "worker_fault",
                "--no-run",
                "--message-format=json",
            ],
        )
        groups = ci_tests.test_builds(ci_tests.FAULT)
        self.assertEqual(len(groups), len({(row.package, row.features) for row in ci_tests.FAULT}))
        self.assertIn(("layerfs-daemon", ("daemon-fault",), ["daemon_fault", "daemon_fault_fuse"]), groups)
        # two rows of one binary build it once
        self.assertIn(("layerfs-persistence", ("store-fault",), ["store_fault"]), groups)
        rows, _ = ci_tests.admitted_faults(MACOS, False)
        self.assertIn(("layerfs-daemon", ("daemon-fault",), ["daemon_fault"]), ci_tests.test_builds(rows))


class FaultOutput(unittest.TestCase):
    """How `fault` reads what cargo, libtest and node print."""

    def test_artifacts_hold_what_cargo_built_and_pass_over_the_rest(self):
        lines = "\n".join(
            [
                "not json",
                json.dumps({"reason": "compiler-message", "message": {"level": "warning"}}),
                json.dumps({"executable": None, "target": {"name": "layerfs_daemon", "kind": ["lib"]}}),
                artifact("layerfs-daemon", "bin", "/t/layerfs-daemon"),
                artifact("store", "test", "/t/store-1"),
            ]
        )
        self.assertEqual(
            ci_tests.artifacts(lines),
            {("layerfs-daemon", "bin"): "/t/layerfs-daemon", ("store", "test"): "/t/store-1"},
        )

    def test_a_libtest_run_is_read_from_its_ok_line_and_a_skip_line_at_the_start_of_a_line(self):
        name = "dispatch::panic_keeps_its_original_future_and_leaves_the_peer_usable"
        ok = f"\nrunning 1 test\ntest {name} ... ok\n\ntest result: ok. 1 passed\n"
        self.assertEqual(
            ci_tests.rust_verdict(name, 0, ok, "thread panicked at dispatch.rs:9:\noriginal"), ("passed", "")
        )
        self.assertEqual(
            ci_tests.rust_verdict(
                name, 0, ok, "  NOT_RUN thread_limit: only Linux counts a non-root process's threads\n"
            ),
            ("not_run", "thread_limit: only Linux counts a non-root process's threads"),
        )
        # a line that only mentions NOT_RUN is a log line, not the test's report
        self.assertEqual(ci_tests.rust_verdict(name, 0, ok + "wrote NOT_RUN: 3 rows\n", ""), ("passed", ""))
        self.assertEqual(ci_tests.rust_verdict(name, 0, "SKIPPED\n" + ok, ""), ("not_run", "SKIPPED"))
        self.assertEqual(ci_tests.rust_verdict(name, None, ok, ""), ("failed", "reached 120 s and was stopped"))

    def test_tap_counts_its_top_level_lines_and_no_subtest(self):
        tap = (
            "TAP version 13\n"
            "# Subtest: a parent\n"
            "    # Subtest: its child\n"
            "    ok 1 - its child\n"
            "    1..1\n"
            "not ok 2 - a parent\n"
            "ok 3 - under a pids limit # SKIP NOT_RUN: needs a Linux container PIDs limit\n"
            "ok 4 - plain\n"
        )
        self.assertEqual(
            ci_tests.tap_results(tap),
            [
                ("a parent", "failed", ""),
                ("under a pids limit", "not_run", "SKIP NOT_RUN: needs a Linux container PIDs limit"),
                ("plain", "passed", ""),
            ],
        )


class FaultRun(unittest.TestCase):
    """Phases 2 to 4 of `ci_tests.py fault`, over a runner whose every command is recorded."""

    def run_fault(self, runner, host=MACOS, include_wide=False):
        """`((passed, failed, not_run), what was printed)`."""
        with redirect_stdout(io.StringIO()) as printed:
            counts = ci_tests.run_fault(include_wide=include_wide, run=runner, host=host)
        return counts, printed.getvalue()

    def baseline(self):
        return self.run_fault(RecordedRuns())[0]

    def test_every_admitted_test_runs_alone_under_the_ceiling_and_is_counted_once(self):
        runner = RecordedRuns()
        counts, _ = self.run_fault(runner)
        rows, refused = ci_tests.admitted_faults(MACOS, False)
        suites, refused_suites = ci_tests.admitted_suites(MACOS)
        runs = runner.recorded("--exact")
        self.assertEqual([command[2] for command, _ in runs], [name for row in rows for name in row.tests])
        serial = {name for row in rows if row.serial for name in row.tests}
        for command, options in runs:
            self.assertEqual(
                command[1:],
                ["--exact", command[2], "--nocapture", *(["--test-threads=1"] if command[2] in serial else [])],
            )
            self.assertEqual((options["timeout"], options["cwd"]), (ci_tests.TEST_TIMEOUT, ci_tests.ROOT))
        binaries = {(row.package, row.features, row.binary) for row in rows}
        self.assertEqual(len(runner.ran("--list", "--format", "terse")), len(binaries))
        self.assertEqual(
            counts,
            (sum(len(row.tests) for row in rows) + len(suites), 0, len(refused) + len(suites) + len(refused_suites)),
        )
        builds = runner.ran("--no-run")
        selected = {
            (command[5], command[at + 1]) for command in builds for at, word in enumerate(command) if word == "--test"
        }
        self.assertEqual(selected, {(row.package, row.binary) for row in rows})
        self.assertEqual(len(builds), len({(row.package, row.features) for row in rows}))
        # with /dev/fuse, a database and the sweep asked for, everything runs
        runner = RecordedRuns()
        counts, _ = self.run_fault(runner, host=LINUX, include_wide=True)
        self.assertEqual(len(runner.ran("--exact")), sum(len(row.tests) for row in ci_tests.FAULT))
        self.assertEqual(len(runner.ran("--no-run")), len({(row.package, row.features) for row in ci_tests.FAULT}))
        self.assertEqual(counts[1], 0)

    def test_the_verbatim_not_run_and_skipped_lines_count_as_not_run(self):
        lines = {
            "threads::thread_limit_an_import_whose_constructor_did_not_start_is_refused": (
                "NOT_RUN thread_limit: only Linux, through prlimit, denies a copy its threads"
            ),
            "lost::a_sandbox_killed_behind_controls_back_is_lost_until_removed": (
                "NOT_RUN: LAYERFS_DAEMON unset, no live Sandbox"
            ),
            "exec_threads::thread_limit_a_command_whose_waiter_did_not_start_is_refused_with_nothing_launched": (
                "SKIPPED namespaces exec thread limit: not root"
            ),
            "progress::thread_limit_a_transfer_whose_thread_did_not_start_is_refused_unrun": (
                "NOT_RUN (docker half): LAYERFS_TEST_IMAGE / LAYERFS_BUNDLE unset"
            ),
        }
        runner = RecordedRuns(outcomes={name: libtest_ok(name, line) for name, line in lines.items()})
        counts, printed = self.run_fault(runner, host=LINUX, include_wide=True)
        every = sum(len(row.tests) for row in ci_tests.FAULT)
        skipped = sum(1 for row in ci_tests.FAULT for name in row.tests if name in lines)
        self.assertEqual(counts, (every - skipped + len(ci_tests.FAULT_JS), 0, skipped + len(ci_tests.FAULT_JS)))
        for line in (
            "NOT_RUN layerfs-api project_init threads::"
            "thread_limit_an_import_whose_constructor_did_not_start_is_refused "
            + "(thread_limit: only Linux, through prlimit, denies a copy its threads)",
            "NOT_RUN layerfs-api sandbox lost::a_sandbox_killed_behind_controls_back_is_lost_until_removed "
            + "(LAYERFS_DAEMON unset, no live Sandbox)",
            "NOT_RUN layerfs-sandbox namespaces exec_threads::"
            "thread_limit_a_command_whose_waiter_did_not_start_is_refused_with_nothing_launched "
            + "(namespaces exec thread limit: not root)",
            "NOT_RUN layerfs-store backup progress::"
            "thread_limit_a_transfer_whose_thread_did_not_start_is_refused_unrun "
            + "((docker half): LAYERFS_TEST_IMAGE / LAYERFS_BUNDLE unset)",
        ):
            self.assertIn(line + "\n", printed)
        # a run in which every test reports itself not run passes nothing
        runner = RecordedRuns(
            default=lambda name: libtest_ok(name, "NOT_RUN: LAYERFS_DAEMON unset, no live Sandbox"),
            tap=(0, ALL_SKIPPED, ""),
        )
        counts, _ = self.run_fault(runner, host=LINUX, include_wide=True)
        self.assertEqual(counts, (0, 0, every + len(ci_tests.FAULT_JS)))

    def test_a_failing_a_hanging_and_a_silent_test_fail_with_what_they_left(self):
        failing = "table_lock::a_table_lock_is_taken_back_from_a_holder_that_panicked"
        hanging = "codec_frames::every_truncation_of_a_valid_frame_is_refused_without_panicking"
        silent = "closed_streams::a_stdout_that_cannot_be_written_exits_125_without_panicking"
        runner = RecordedRuns(
            outcomes={
                failing: (101, f"\nrunning 1 test\ntest {failing} ... FAILED\n", "assertion `left == right` failed\n"),
                hanging: "timeout",
                silent: (0, f"\nrunning 0 tests\ntest {silent} ... ignored\n", ""),
            }
        )
        counts, printed = self.run_fault(runner)
        baseline = self.baseline()
        self.assertEqual(counts, (baseline[0] - 3, 3, baseline[2]))
        for line in (
            f"FAILED  layerfs-home call {failing} (exit 101)",
            "    assertion `left == right` failed",
            f"FAILED  layerfs-storage encoding {hanging} (reached 120 s and was stopped)",
            "    half a line",
            f"FAILED  layerfs-cli command_line {silent} (exit 0 without its ok line)",
        ):
            self.assertIn(line + "\n", printed)

    def test_a_name_the_binary_does_not_list_fails_before_the_test_runs(self):
        runner = RecordedRuns(
            listings={
                "/t/layerfs-storage-encoding-1": "another::test: test\n1 test, 0 benchmarks\n",
                "/t/layerfs-home-call-1": "0 tests, 0 benchmarks\n",
            }
        )
        counts, printed = self.run_fault(runner)
        baseline = self.baseline()
        self.assertEqual(counts, (baseline[0] - 2, 2, baseline[2]))
        self.assertEqual(runner.ran("--exact", "codec_frames::every_truncation"), [])
        self.assertEqual(runner.ran("--exact", "table_lock::"), [])
        self.assertIn("--list names 1 tests, not this one", printed)
        self.assertIn("--list names 0 tests, not this one", printed)
        # a listing that hangs fails every test of its binary and runs none
        runner = RecordedRuns(failures={"--list": "timeout"})
        counts, printed = self.run_fault(runner)
        self.assertEqual(counts[1], sum(len(row.tests) for row in ci_tests.admitted_faults(MACOS, False)[0]))
        self.assertIn("(--list reached 30 s and was stopped)", printed)
        self.assertEqual(runner.ran("--exact"), [])

    def test_a_failed_build_fails_its_tests_and_nothing_is_built_twice(self):
        runner = RecordedRuns(failures={"layerfs-nfs": (101, "error: could not compile `layerfs-nfs`")})
        counts, printed = self.run_fault(runner)
        baseline = self.baseline()
        self.assertEqual(counts, (baseline[0] - 18, 18, baseline[2]))
        self.assertEqual(runner.ran("/t/layerfs-nfs-export-1"), [])
        self.assertEqual(runner.ran("/t/layerfs-nfs-write-1"), [])
        self.assertIn(
            "FAILED  layerfs-nfs export fenced::terminal_io_replies_decode_cleanly_for_every_rfc1813_and_mount_class "
            + "(exit 101: error: could not compile `layerfs-nfs`)\n",
            printed,
        )

    def test_host_mount_tests_get_the_daemon_the_runner_built(self):
        lost = "lost::a_sandbox_killed_behind_controls_back_is_lost_until_removed"
        runner = RecordedRuns()
        self.run_fault(runner)
        self.assertEqual(
            runner.ran("--bin", "layerfs-daemon"),
            [
                [
                    "cargo",
                    "+1.85.1",
                    "build",
                    "--locked",
                    "-p",
                    "layerfs-daemon",
                    "--bin",
                    "layerfs-daemon",
                    "--message-format=json",
                ]
            ],
        )
        self.assertEqual(
            [options["env"]["LAYERFS_DAEMON"] for _, options in runner.recorded("--exact", lost)], ["/t/layerfs-daemon"]
        )
        # a daemon the caller already named stays
        with mock.patch.dict(os.environ, {"LAYERFS_DAEMON": "/elsewhere/layerfs-daemon"}):
            runner = RecordedRuns()
            self.run_fault(runner)
        self.assertEqual(
            [options["env"]["LAYERFS_DAEMON"] for _, options in runner.recorded("--exact", lost)],
            ["/elsewhere/layerfs-daemon"],
        )
        # a failed build fails them instead of letting them answer NOT_RUN
        runner = RecordedRuns(failures={("--bin", "layerfs-daemon"): (101, "error: linking failed")})
        counts, printed = self.run_fault(runner)
        baseline = self.baseline()
        self.assertEqual(counts, (baseline[0] - 3, 3, baseline[2]))
        self.assertEqual(printed.count("(the daemon build exit 101: error: linking failed)\n"), 3)
        self.assertEqual(runner.ran("--exact", lost), [])
        # where no ordinary user can mount, they are not run and no daemon is built
        root = ci_tests.Host("linux", True, True, "/usr/bin/fusermount3", True, True)
        runner = RecordedRuns()
        _, printed = self.run_fault(runner, host=root, include_wide=True)
        self.assertEqual(runner.ran("--bin", "layerfs-daemon"), [])
        self.assertIn(f"NOT_RUN layerfs-api sandbox {lost} (requires a host mount)\n", printed)

    def test_the_mcp_suite_needs_its_sdk_and_the_cli_binary(self):
        runner = RecordedRuns()
        _, printed = self.run_fault(runner)
        self.assertEqual(runner.ran("--bin", "layerfs"), [])
        self.assertIn(
            f"NOT_RUN node {MCP_SUITE} (missing @modelcontextprotocol/sdk; run npm --prefix api/mcp ci)\n", printed
        )
        runner = RecordedRuns()
        self.run_fault(runner, host=LINUX)
        self.assertEqual(
            runner.ran("--bin", "layerfs"),
            [
                [
                    "cargo",
                    "+1.85.1",
                    "build",
                    "--locked",
                    "-p",
                    "layerfs-cli",
                    "--bin",
                    "layerfs",
                    "--message-format=json",
                ]
            ],
        )
        self.assertEqual(
            [options["env"]["LAYERFS_CLI"] for _, options in runner.recorded("--test-reporter=tap", MCP_SUITE)],
            ["/t/layerfs"],
        )
        with mock.patch.dict(os.environ, {"LAYERFS_CLI": "/elsewhere/layerfs"}):
            runner = RecordedRuns()
            self.run_fault(runner, host=LINUX)
        self.assertEqual(
            [options["env"]["LAYERFS_CLI"] for _, options in runner.recorded("--test-reporter=tap", MCP_SUITE)],
            ["/elsewhere/layerfs"],
        )
        runner = RecordedRuns(failures={("--bin", "layerfs"): (101, "error: linking failed")})
        _, printed = self.run_fault(runner, host=LINUX)
        self.assertIn(f"FAILED  node {MCP_SUITE} (the cli build exit 101: error: linking failed)\n", printed)
        self.assertEqual(runner.ran("--test-reporter=tap", MCP_SUITE), [])

    def test_every_test_started_here_gets_an_author_the_caller_has_not_named(self):
        # .cargo/config.toml gives cargo's own processes one (#1104); the fault lane starts its own
        with mock.patch.dict(os.environ):
            os.environ.pop("LAYERFS_AUTHOR", None)
            runner = RecordedRuns()
            self.run_fault(runner, host=LINUX)
        rust, node = runner.recorded("--exact"), runner.recorded("--test-reporter=tap")
        self.assertTrue(rust and node)
        self.assertEqual({options["env"]["LAYERFS_AUTHOR"] for _, options in rust + node}, {"cargo"})
        # an author the caller already named stays
        with mock.patch.dict(os.environ, {"LAYERFS_AUTHOR": "someone"}):
            runner = RecordedRuns()
            self.run_fault(runner, host=LINUX)
        rust, node = runner.recorded("--exact"), runner.recorded("--test-reporter=tap")
        self.assertEqual({options["env"]["LAYERFS_AUTHOR"] for _, options in rust + node}, {"someone"})

    def test_the_node_addon_is_built_before_any_suite_runs(self):
        runner = RecordedRuns()
        self.run_fault(runner)
        order = [command for command, _ in runner.commands]
        addon = order.index(["node", "api/scripts/native-addon.mjs", "--debug"])
        example = order.index(list(ci_tests.ADDON_BUILDS[1]))
        first = order.index(next(command for command in order if command[:2] == ["node", "--test"]))
        self.assertLess(addon, first)
        self.assertLess(example, first)
        runner = RecordedRuns(failures={"test_addon": (101, "error: linking failed")})
        counts, printed = self.run_fault(runner)
        baseline = self.baseline()
        self.assertEqual(counts, (baseline[0] - 3, 3, baseline[2] - 3))
        self.assertEqual(runner.ran("--test-reporter=tap"), [])
        self.assertEqual(printed.count("(the addon build exit 101: error: linking failed)\n"), 3)

    def test_tap_counts_a_skip_as_not_run_and_a_not_ok_line_once(self):
        path = "api/node/test/native/thread-budget.test.mjs"
        tap = (
            "TAP version 13\n"
            "# Subtest: a parent\n"
            "    # Subtest: its child\n"
            "    ok 1 - its child\n"
            "    1..1\n"
            "ok 2 - a parent\n"
            "ok 3 - under a pids limit # SKIP NOT_RUN: needs a Linux container PIDs limit\n"
            "not ok 4 - broken\n"
            "  ---\n"
            "  error: 'boom'\n"
            "  ...\n"
            "1..4\n"
        )
        baseline = self.baseline()
        counts, printed = self.run_fault(RecordedRuns(taps={path: (1, tap, "")}))
        # one pass, one skip and one failure, as before the failure: the indented subtest is no test
        self.assertEqual(counts, (baseline[0], 1, baseline[2]))
        self.assertIn(f"FAILED  node {path} broken\n", printed)
        self.assertIn("    error: 'boom'\n", printed)
        for answer, detail in (
            ((1, "", "node: SyntaxError: unexpected token\n"), "exit 1: node: SyntaxError: unexpected token"),
            ((0, "", ""), "ran no test"),
            ("timeout", "reached 120 s and was stopped"),
        ):
            with self.subTest(answer=answer):
                counts, printed = self.run_fault(RecordedRuns(taps={path: answer}))
                self.assertEqual(counts, (baseline[0] - 1, 1, baseline[2] - 1))
                self.assertIn(f"FAILED  node {path} ({detail})\n", printed)

    def test_main_exits_1_only_when_something_failed_and_the_sweep_runs_only_when_asked_for(self):
        with redirect_stdout(io.StringIO()):
            self.assertEqual(ci_tests.main(["fault"], run=RecordedRuns()), 0)
            self.assertEqual(ci_tests.main(["fault", "--include-wide"], run=RecordedRuns()), 0)
            failing = "table_lock::a_table_lock_is_taken_back_from_a_holder_that_panicked"
            self.assertEqual(ci_tests.main(["fault"], run=RecordedRuns(outcomes={failing: (101, "", "")})), 1)
        with self.assertRaises(SystemExit):
            ci_tests.main(["fault", "--wide"])
        runner = RecordedRuns()
        self.run_fault(runner, host=LINUX, include_wide=True)
        self.assertTrue(runner.ran("--exact", "drop_0::a_connection_dropped_at_a_wide_commit_message_share_0"))
        runner = RecordedRuns()
        _, printed = self.run_fault(runner, host=LINUX)
        self.assertEqual(runner.ran("--exact", "drop_0::"), [])
        self.assertIn(
            "NOT_RUN layerfs-store-service commit_fault_wide drop_0::"
            "a_connection_dropped_at_a_wide_commit_message_share_0 (wide sweep: pass --include-wide)\n",
            printed,
        )


if __name__ == "__main__":
    unittest.main()
