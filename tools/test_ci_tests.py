import json
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import ci_tests  # noqa: E402


class SelectionAgainstTheTree(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.meta = ci_tests.metadata()

    def test_every_listed_target_exists_and_lanes_do_not_overlap(self):
        self.assertEqual(ci_tests.missing_listed(self.meta), [])
        slow = ci_tests.nightly_tests(self.meta)
        self.assertTrue(slow)
        self.assertFalse(set(slow) & ci_tests.FAST_KEPT)
        mount = set(ci_tests.mount_targets(self.meta))
        self.assertFalse({key[:2] for key in slow} & mount)
        self.assertFalse({(key[0], key[1], key[2].split("::")[0]) for key in slow} & mount)

    def test_only_tests_under_the_limit_or_kept_run_on_every_change(self):
        seconds = ci_tests.recorded()
        slow = set(ci_tests.nightly_tests(self.meta))
        self.assertTrue(all(seconds[key] >= ci_tests.FAST_SECONDS for key in slow))
        for key in ci_tests.FAST_KEPT:
            self.assertIn(key, seconds, "a kept test under the limit needs no line in FAST_KEPT")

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
        self.assertIn(("layerfs-daemon", "unmount", "forced_unavailable"), mount)
        self.assertIn(("layerfs-daemon", "unmount_stalled"), mount)
        self.assertIn(("layerfs-daemon", "daemon_fault_fuse"), mount)
        # a portable module of a mixed area binary stays out of the mount lane
        self.assertFalse([key for key in mount if key[-1] in {"lane_merge", "staged_lane_merge"}])
        self.assertNotIn(("layerfs-daemon", "unmount"), mount)

    def test_fast_leaves_out_what_nightly_selects_and_the_mount_lane(self):
        fast = ci_tests.filter_for("fast", self.meta)
        nightly = ci_tests.filter_for("nightly", self.meta)
        self.assertTrue(fast.startswith("not ("))
        slow = ci_tests.tests_filter(ci_tests.nightly_tests(self.meta))
        self.assertIn(slow, fast)
        self.assertIn("(binary_id(layerfs-daemon::unmount) & test(/^forced_unavailable::/))", fast)
        self.assertNotIn("forced_unavailable", nightly)
        self.assertEqual(slow.count("test(="), len(ci_tests.nightly_tests(self.meta)))
        self.assertLess(nightly.count("test(="), slow.count("test(="))
        # One argument of a Linux command holds 128 KiB.
        self.assertLess(len(fast), 120_000)

    def test_the_turns_together_take_every_slow_test(self):
        slow = ci_tests.nightly_tests(self.meta)
        turns = [ci_tests.due(slow, turn) for turn in range(ci_tests.TURNS)]
        self.assertEqual(sorted(set().union(*turns)), slow)
        self.assertEqual(ci_tests.due(slow, None), slow)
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


if __name__ == "__main__":
    unittest.main()
