import json
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import ci_tests


class SelectionAgainstTheTree(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.meta = ci_tests.metadata()

    def test_every_listed_target_exists_and_mount_tests_run_apart(self):
        self.assertEqual(ci_tests.missing_listed(self.meta), [])
        slow = ci_tests.slow_tests(self.meta)
        self.assertTrue(slow)
        mount = set(ci_tests.mount_targets(self.meta))
        self.assertFalse([key for key in slow if ci_tests.among(key, mount)])
        self.assertFalse([key for key in ci_tests.BASIC if ci_tests.among(key, mount)])

    def test_a_load_test_is_marked_in_its_source_and_in_no_other_tier(self):
        load = ci_tests.load_tests(self.meta)
        self.assertIn(("layerfs-sandbox", "full_pool", "many_callers_at_once_are_all_served"), load)
        self.assertIn(
            ("layerfs-daemon", "writeback_faults2", "memory::rss_after_20k_lookups_writeback_vs_default"), load
        )
        self.assertIn(("layerfs-store-service", "postgresql", "phase_attribution::postgresql_case_attribution"), load)
        self.assertFalse(set(load) & ci_tests.BASIC)
        self.assertFalse(set(load) & set(ci_tests.recorded()), "record leaves them out: the default run skips them")
        marks = sum(
            file.read_text().count(ci_tests.LOAD_MARK) for file in ci_tests.ROOT.glob("*/crates/*/tests/**/*.rs")
        )
        self.assertEqual(len(load), marks, "a mark in a file no program is made of")
        quick = ci_tests.picked("quick", self.meta, ci_tests.Change(["Cargo.lock"], self.meta))[1]
        default, only = ci_tests.picked("default", self.meta)[1], ci_tests.picked("load", self.meta)[1]
        for key in load:
            self.assertEqual((quick(key), default(key), only(key)), (False, False, True))

    def test_default_keeps_boundary_cases_and_load_keeps_the_sweeps(self):
        default = ci_tests.picked("default", self.meta)[1]
        load = ci_tests.picked("load", self.meta)[1]
        for package, binary, boundary, sweep in [
            (
                "layerfs-store-service",
                "allocators",
                "lost_reply::drop_at_race_boundaries",
                "lost_reply::drop_raced",
            ),
            (
                "layerfs-store-service",
                "commit_fault",
                "race_drop::a_connection_dropped_at_race_and_fallback_boundaries",
                "race_drop::a_connection_dropped_at_any_message_of_a_raced_commit",
            ),
            (
                "layerfs-store-service",
                "commit_abort_paused_commit_sweeps",
                "swap_at_race_boundaries",
                "swap_at_every_pause_of_a_raced_commit",
            ),
            (
                "layerfs-store-service",
                "commit_abort_paused_commit_sweeps",
                "third_writer_at_race_boundaries",
                "third_writer_at_every_pause_of_a_raced_commit",
            ),
            (
                "layerfs-store-service",
                "compare",
                "history_diff_oracle::change_walk_equals_the_full_walk",
                "history_diff_oracle::change_walk_equals_the_full_walk_all_seeds",
            ),
            (
                "layerfs-persistence",
                "acquisition",
                "placement::sqlite_placement_equals_the_per_row_loop",
                "placement::sqlite_placement_equals_the_per_row_loop_wide",
            ),
            (
                "layerfs-persistence",
                "history",
                "sent_ahead::postgresql_answers_a_script_as_sqlite",
                "sent_ahead::postgresql_answers_all_scripts_as_sqlite",
            ),
            (
                "layerfs-persistence",
                "sqlite_session",
                "reads_beside_writes::reads_on_other_connections_refuse_no_write",
                "reads_beside_writes::reads_on_other_connections_refuse_no_write_stress",
            ),
            (
                "layerfs-persistence",
                "sqlite_session",
                "background_checkpoint::back_to_back_writes_meet_no_busy_from_the_log_probe",
                "background_checkpoint::back_to_back_writes_meet_no_busy_from_the_log_probe_stress",
            ),
            (
                "layerfs-store-service",
                "commit_fault",
                "race_kill::the_backend_killed_at_race_and_fallback_boundaries",
                "race_kill::the_backend_killed_at_any_message_of_a_raced_commit",
            ),
        ]:
            key = (package, binary, boundary)
            with self.subTest(key=key):
                self.assertIn(key, ci_tests.recorded())
                self.assertTrue(default(key))
                self.assertFalse(load(key))
                self.assertTrue(load((package, binary, sweep)))
                self.assertFalse(default((package, binary, sweep)))

    def test_a_changed_file_brings_in_its_part_or_the_programs_that_use_it(self):
        def change(*paths):
            return ci_tests.Change(paths, self.meta)

        source = change("control/crates/layerfs-store/src/lib.rs")
        self.assertEqual((list(source.packages), source.everything), (["layerfs-store"], []))
        self.assertTrue(source.takes(("layerfs-store", "bucket", "x")))
        self.assertFalse(source.takes(("layerfs-api", "store", "x")))
        test = change("control/crates/layerfs-sandbox/tests/standalone/full_pool.rs")
        self.assertEqual((test.packages, list(test.programs)), ({}, [("layerfs-sandbox", "full_pool")]))
        shared = change("engine/crates/layerfs-store-service/tests/support/installed_store.rs")
        self.assertIn(("layerfs-daemon", "store"), shared.programs)
        self.assertIn(("layerfs-store-service", "commit"), shared.programs)
        self.assertEqual(shared.packages, {})
        read = change("docs/architecture/control/doctor/checks.md")
        self.assertEqual(list(read.programs), [("layerfs-inspect", "doctor")])
        gone = change("engine/crates/layerfs-vfs/tests/file/gone.rs")
        self.assertEqual(list(gone.packages), ["layerfs-vfs"])

    def test_a_file_no_part_owns_brings_in_everything_and_a_document_nothing(self):
        for path in ("Cargo.lock", "Cargo.toml", ".cargo/config.toml", "new-folder/new.file"):
            self.assertEqual(ci_tests.Change([path], self.meta).everything, [path])
        self.assertTrue(ci_tests.Change(["Cargo.lock"], self.meta).takes(("layerfs-vfs", "file", "x")))
        calls = "core/docs/issues/call-surface-2-0/families/store.json"
        words = ci_tests.Change(["README.md", "core/README.md", calls], self.meta)
        self.assertEqual((words.packages, words.programs, words.everything, len(words.nothing)), ({}, {}, [], 3))
        self.assertEqual(ci_tests.Change(["tools/triage.py"], self.meta).tools, ["tools/triage.py"])
        self.assertTrue(ci_tests.Change(["api/crates/layerfs-node/src/lib.rs"], self.meta).bindings)

    def test_quick_takes_the_basic_checks_and_no_other_slow_test(self):
        binaries, takes = ci_tests.picked("quick", self.meta, ci_tests.Change([], self.meta))
        self.assertEqual(set(binaries), {key[:2] for key in ci_tests.BASIC})
        self.assertTrue(all(takes(key) for key in ci_tests.BASIC))
        whole = ci_tests.picked("quick", self.meta, ci_tests.Change(["Cargo.lock"], self.meta))[1]
        for key in ci_tests.slow_tests(self.meta):
            self.assertEqual(whole(key), key in ci_tests.BASIC)

    def test_featured_targets_exist_are_gated_and_grouped_by_feature(self):
        sources = {(package, name): source for package, name, source in ci_tests.test_targets(self.meta)}
        features = {package["name"]: package["features"] for package in self.meta["packages"]}
        for (package, name), (feature, _) in ci_tests.FEATURED.items():
            self.assertIn(feature, features[package])
            self.assertNotIn(feature, features[package].get("default", []))
            source = sources[(package, name)]
            gate = f'#![cfg(feature = "{feature}")]'
            whole = gate in source.read_text().splitlines()
            # an area binary may gate only the tests that need the feature
            ignored = f'#[cfg_attr(not(feature = "{feature}"), ignore'
            some = source.name == "main.rs" and any(
                gate in text.splitlines() or ignored in text
                for text in (file.read_text() for _, file in ci_tests.modules(source))
            )
            self.assertTrue(whole or some, f"{package} {name} is not gated on {feature}")
        groups = list(ci_tests.featured_groups())
        self.assertIn(("layerfs-api", "machine", "--test doctors --test project --test sandbox --test store"), groups)
        self.assertIn(("layerfs-api", "worker-fault", "--test worker_fault"), groups)
        self.assertIn(("layerfs-cli", "store-fault", "--test stage_stop"), groups)
        self.assertIn(("layerfs-daemon", "daemon-fault", "--test daemon_fault --test daemon_fault_fuse"), groups)
        self.assertIn(("layerfs-persistence", "store-fault", "--test store_fault"), groups)
        self.assertIn(("layerfs-store", "store-fault", "--test export_race --test store_fault"), groups)
        self.assertIn(("layerfs-storage", "trial-fault", "--test trial_fault"), groups)
        self.assertEqual(len(groups), len({(package, feature) for package, feature, _ in groups}))

    def test_mount_group_includes_moved_sdk_targets(self):
        mount = ci_tests.mount_targets(self.meta)
        self.assertIn(("layerfs-sandbox", "kernel_application"), mount)
        self.assertIn(("layerfs-sandbox", "observed_application"), mount)
        self.assertIn(("layerfs-inspect", "doctor_747"), mount)
        self.assertIn(("layerfs-daemon", "unmount", "forced_smoke"), mount)
        self.assertIn(("layerfs-daemon", "unmount_stalled"), mount)
        self.assertIn(("layerfs-daemon", "daemon_fault_fuse"), mount)
        # a portable module of a mixed area binary stays out of the mount lane
        self.assertFalse([key for key in mount if key[-1] in {"lane_merge", "staged_lane_merge"}])
        self.assertNotIn(("layerfs-daemon", "unmount"), mount)

    def test_the_filters_say_the_same_for_nextest(self):
        default = ci_tests.filter_for("default", self.meta)
        self.assertTrue(default.startswith("not ("))
        self.assertIn("binary_id(layerfs-daemon::mounted)", default)
        slow = ci_tests.slow_tests(self.meta)
        self.assertEqual(default.count("test(="), len(slow) - len(ci_tests.due(slow, ci_tests.turn())))
        quick = ci_tests.filter_for("quick", self.meta, ["control/crates/layerfs-store/src/lib.rs"])
        self.assertTrue(quick.startswith("((package(=layerfs-store)) & not ("))
        self.assertTrue(quick.endswith(ci_tests.tests_filter(ci_tests.BASIC)))
        load = ci_tests.filter_for("load", self.meta)
        self.assertIn("many_callers_at_once_are_all_served", load)
        # One argument of a Linux command holds 128 KiB.
        self.assertLess(max(map(len, (default, quick, load))), 120_000)

    def test_the_turns_together_take_every_slow_test(self):
        slow = ci_tests.slow_tests(self.meta)
        turns = [ci_tests.due(slow, turn) for turn in range(ci_tests.TURNS)]
        self.assertEqual(sorted(set().union(*turns)), slow)
        self.assertEqual(ci_tests.due(slow, None), slow)
        self.assertEqual([i + 1 for i, keys in enumerate(turns) if ci_tests.EXTRA_TREE in keys], [2, 3, 4])
        held = ("layerfs-store-service", "commit_fused", "held::spread_rewrites_over_a_large_tree_commit_fused")
        self.assertTrue(all(held in keys for keys in turns))
        modules = {(key[0], key[1], key[2].split("::")[0]) for key in slow}
        self.assertFalse(ci_tests.TURNED - modules, "a turned module has no slow test")
        for turn in turns:
            left = {(key[0], key[1], key[2].split("::")[0]) for key in slow if key not in turn}
            self.assertFalse(left - ci_tests.TURNED)
        helper = ci_tests.ROOT / "core/crates/layerfs-storage/tests/support/turn.rs"
        self.assertIn(f"pub const TURNS: usize = {ci_tests.TURNS};", helper.read_text())

    def test_a_filter_names_a_binary_once_and_unit_tests_by_package(self):
        keys = [("p", "b", "m::x"), ("p", "b", "m::a"), ("p", "-", "u")]
        self.assertEqual(
            ci_tests.tests_filter(keys),
            "(binary_id(p) & (test(=u))) | (binary_id(p::b) & (test(=m::a) | test(=m::x)))",
        )

    def test_record_keeps_the_slow_tests_of_a_junit_report(self):
        report = """<testsuites><testsuite name="p::b"><testcase name="m::x" time="1.26"/>
        <testcase name="m::y" time="0.1"/></testsuite>
        <testsuite name="p"><testcase name="u" time="0.5"/></testsuite>
        <testsuite name="p::bin/c"><testcase name="v" time="2"/></testsuite>
        <testsuite name="layerfs-node::n"><testcase name="w" time="2"/></testsuite></testsuites>"""
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / "junit.xml"
            path.write_text(report)
            self.assertEqual(ci_tests.record(path), ["p\t-\tu\t0.5", "p\tb\tm::x\t1.3"])


class ExecutablesFromCargoJson(unittest.TestCase):
    def test_binding_tests_are_in_no_tier(self):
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


if __name__ == "__main__":
    unittest.main()
