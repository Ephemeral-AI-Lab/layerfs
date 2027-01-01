import os
import re
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import test_selection
import sandbox_plan as sandbox

AWAY, FAULT = "another system or cargo feature", "a fault switch (`default --fault`)"


class SelectionAgainstTheTree(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.meta = test_selection.metadata()

    def test_what_the_lists_name_is_in_the_source(self):
        """A test that was renamed selects nothing, and nothing else says so."""
        tests, programs = set(), set()
        for package, name, root in test_selection.test_targets(self.meta):
            programs.add((package, name))
            for file, (path, _) in test_selection.sources(root).items():
                tests |= {
                    (package, name, path + test) for _, test in test_selection.tests_of(test_selection.text_of(file))
                }
        self.assertFalse(sandbox.LISTENER - tests)
        self.assertIn(sandbox.POSTGRES, tests)
        self.assertFalse(test_selection.FAULT_CASES - tests)
        self.assertIn(
            ("layerfs-cli", "host_worker_load", "calls::callers_queued_behind_slow_calls_wait_past_the_hello_deadline"),
            test_selection.FAULT_CASES,
        )
        for path in test_selection.FAULT_JS:
            self.assertTrue((test_selection.ROOT / path).is_file(), path)
        for key in {
            *test_selection.ROOT_TARGETS,
            *test_selection.BOTH_HALVES,
            *test_selection.FAULT_TESTS,
            *test_selection.BASIC,
        }:
            inside = [one for one in tests if one == key or one[:2] == key[:2] and one[2].startswith(f"{key[-1]}::")]
            self.assertTrue(inside or key in programs, f"no test is {key}")
        self.assertEqual({key[:2] for key in test_selection.recorded()} - programs, set())

    def test_no_slow_or_basic_test_runs_with_the_mounts(self):
        slow = test_selection.slow_tests(self.meta)
        self.assertTrue(slow)
        mount = set(test_selection.mount_targets(self.meta))
        self.assertFalse([key for key in slow if test_selection.among(key, mount)])
        self.assertFalse([key for key in test_selection.BASIC if test_selection.among(key, mount)])

    def test_a_load_test_is_marked_in_its_source_and_in_no_other_tier(self):
        load = test_selection.load_targets(self.meta)
        self.assertIn(("layerfs-sandbox", "full_pool", "many_callers_at_once_are_all_served"), load)
        self.assertIn(
            ("layerfs-daemon", "writeback_faults2", "memory::rss_after_20k_lookups_writeback_vs_default"), load
        )
        self.assertFalse(set(load) & test_selection.BASIC)
        self.assertFalse(
            set(load) & set(test_selection.recorded()), "record leaves them out: the default run skips them"
        )
        marks = sum(
            file.read_text().count(test_selection.LOAD_MARK)
            for file in test_selection.ROOT.glob("*/crates/*/tests/**/*.rs")
        )
        self.assertEqual(len(load), marks, "a mark in a file no program is made of")
        quick = test_selection.picked("quick", self.meta, test_selection.Change(["Cargo.lock"], self.meta))[1]
        default, only = test_selection.picked("default", self.meta)[1], test_selection.picked("load", self.meta)[1]
        for key in load:
            self.assertEqual((quick(key), default(key), only(key)), (False, False, True))

    def test_a_changed_file_brings_in_its_part_or_the_programs_that_use_it(self):
        def change(*paths):
            return test_selection.Change(paths, self.meta)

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

    def test_quick_can_build_the_protocol_wire_tests_without_other_crates_tests(self):
        # Cargo applies --test NAME across the workspace before the runner filters by package.
        path = "engine/crates/layerfs-protocol/tests/wire/protocol_wire_contract.rs"
        change = test_selection.Change([path], self.meta)
        self.assertEqual(list(change.programs), [("layerfs-protocol", "wire")])
        owners = [package for package, name, _ in test_selection.test_targets(self.meta) if name == "wire"]
        self.assertEqual(owners, ["layerfs-protocol"])

    def test_a_file_no_part_owns_brings_in_everything_and_a_document_nothing(self):
        for path in ("Cargo.lock", "Cargo.toml", ".cargo/config.toml", "new-folder/new.file"):
            self.assertEqual(test_selection.Change([path], self.meta).everything, [path])
        self.assertTrue(test_selection.Change(["Cargo.lock"], self.meta).takes(("layerfs-vfs", "file", "x")))
        calls = "core/docs/issues/call-surface-2-0/families/store.json"
        words = test_selection.Change(["README.md", "core/README.md", calls], self.meta)
        self.assertEqual((words.packages, words.programs, words.everything, len(words.nothing)), ({}, {}, [], 3))
        self.assertEqual(test_selection.Change(["tools/triage.py"], self.meta).tools, ["tools/triage.py"])
        self.assertTrue(test_selection.Change(["api/crates/layerfs-node/src/lib.rs"], self.meta).bindings)

    def test_quick_takes_the_basic_checks_and_no_other_slow_test(self):
        binaries, takes = test_selection.picked("quick", self.meta, test_selection.Change([], self.meta))
        self.assertEqual(set(binaries), {key[:2] for key in test_selection.BASIC})
        self.assertTrue(all(takes(key) for key in test_selection.BASIC))
        whole = test_selection.picked("quick", self.meta, test_selection.Change(["Cargo.lock"], self.meta))[1]
        for key in test_selection.slow_tests(self.meta):
            self.assertEqual(whole(key), key in test_selection.BASIC)

    def test_the_fault_run_takes_every_test_that_names_a_fault_switch(self):
        faults = test_selection.FAULT_TESTS
        features = {package["name"]: package["features"] for package in self.meta["packages"]}
        for feature in faults.values():
            package, _, name = feature.partition("/")
            self.assertIn(name, features[package])
        for package, name, source in test_selection.test_targets(self.meta):
            for file, (path, _) in test_selection.sources(source).items():
                gated = re.compile(r'cfg\([^\]]*feature = "[a-z]+-fault"')
                text, found = file.read_text(), []
                # a module that only a build with the switch has counts when it holds tests
                for module in [module for marks, module in test_selection.MODULE.findall(text) if gated.search(marks)]:
                    inside = [
                        one
                        for one, (at, _) in test_selection.sources(source).items()
                        if at.startswith(f"{path}{module}::")
                    ]
                    if any(test_selection.tests_of(test_selection.text_of(one)) for one in inside):
                        found.append(f"{path}{module}")
                if gated.search(test_selection.MODULE.sub("", text)):
                    found.append(path)
                for one in found:
                    self.assertTrue(test_selection.among((package, name, one), faults), f"no run takes {file} {one}")
        self.assertTrue(test_selection.Change(["engine/crates/layerfs-daemon/src/lib.rs"], self.meta).reaches_faults())
        step = "engine/crates/layerfs-store-service/src/workspace/owner/reclaim/step.rs"
        for path in ("tools/run_tests.py", "tools/test_container/Dockerfile", step, *test_selection.RUST_HELPERS):
            self.assertTrue(test_selection.Change([path], self.meta).reaches_faults(), path)
        self.assertFalse(test_selection.Change(["engine/crates/layerfs-vfs/src/lib.rs"], self.meta).reaches_faults())

    @mock.patch("sys.platform", "linux")
    def test_a_test_that_was_not_compiled_is_counted_with_what_it_needs(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder) / "main.rs"
            root.write_text("mod mac;\nmod plain;\n")
            (Path(folder) / "mac.rs").write_text(
                '#![cfg(target_os = "macos")]\n#[test]\nfn a() {}\n#[test]\nfn b() {}\n'
            )
            (Path(folder) / "plain.rs").write_text(
                '#[test]\nfn a() {}\n#[cfg(feature = "x-fault")]\n#[test]\npub(crate) fn c() {}\nfn helper() {}\n'
                'const EXAMPLE: &str = "\n#[cfg(target_os = \\"linux\\")]\n#[test]\nfn d() {}";\n'
                'const QUOTE: char = \'"\'; // it\'s\nconst RAW: &str = r#"\n#[test]\nfn e() {} "\n#[test]\nfn f() {}"#;\n'
            )
            meta = {"packages": [{"name": "p", "targets": [{"name": "b", "kind": ["test"], "src_path": str(root)}]}]}
            macs, fault = [("p", "b", "mac::a"), ("p", "b", "mac::b")], [("p", "b", "plain::c")]
            left = test_selection.not_compiled(meta, {("p", "b"): ["plain::a"]})
            self.assertEqual(left, {AWAY: macs, FAULT: fault})
            # a program that lists nothing: no `cfg` says why `plain::a` is not there
            left = test_selection.not_compiled(meta, {("p", "b"): []})
            self.assertEqual(left, {AWAY: macs, FAULT: fault, None: [("p", "b", "plain::a")]})
            self.assertEqual(test_selection.not_compiled(meta, {}), {})
            # built with the switches, a switch is no reason
            left = test_selection.not_compiled(meta, {("p", "b"): ["plain::a"]}, fault=True)
            self.assertEqual(left, {AWAY: macs, None: fault})
            # a condition on the `mod` line counts too, and what this system is excuses nothing
            root = Path(folder) / "another.rs"
            root.write_text('#[cfg(target_os = "macos")]\nmod late;\n')
            (Path(folder) / "late.rs").write_text("#[test]\nfn a() {}\n")
            meta["packages"][0]["targets"][0]["src_path"] = str(root)
            late = [("p", "b", "late::a")]
            self.assertEqual(test_selection.not_compiled(meta, {("p", "b"): []}), {AWAY: late})
            with mock.patch("sys.platform", "darwin"):
                self.assertEqual(test_selection.not_compiled(meta, {("p", "b"): []}), {None: late})
            # and so is a choice that holds this system
            root = Path(folder) / "both.rs"
            systems = 'any(target_os = "macos", target_os = "linux")'
            root.write_text(
                f"/// Counts #[test]\nfn no_test() {{}}\n#[cfg({systems})]\nmod late;\n"
                f"#[cfg(not({systems}))]\n#[test]\n// not #[test]\nfn b() {{}}\n"
            )
            meta["packages"][0]["targets"][0]["src_path"] = str(root)
            left = test_selection.not_compiled(meta, {("p", "b"): []})
            self.assertEqual(left, {AWAY: [("p", "b", "b")], None: late})
            # the words of a comment, and a test that is only ignored elsewhere, excuse nothing
            root = Path(folder) / "words.rs"
            root.write_text('// as on macos\n#[cfg_attr(not(feature = "x"), ignore = "x")]\n#[test]\nfn a() {}\n')
            meta["packages"][0]["targets"][0]["src_path"] = str(root)
            self.assertEqual(test_selection.not_compiled(meta, {("p", "b"): []}), {None: [("p", "b", "a")]})

    def test_mount_group_includes_moved_sdk_targets(self):
        mount = test_selection.mount_targets(self.meta)
        self.assertIn(("layerfs-sandbox", "kernel_application"), mount)
        self.assertIn(("layerfs-sandbox", "observed_application"), mount)
        self.assertIn(("layerfs-inspect", "doctor_747"), mount)
        self.assertIn(("layerfs-sandbox", "namespaces"), mount)
        self.assertIn(("layerfs-daemon", "unmount", "forced_smoke"), mount)
        self.assertIn(("layerfs-daemon", "unmount_stalled"), mount)
        self.assertIn(("layerfs-daemon", "daemon_fault_fuse"), mount)
        # a portable module of a mixed area binary stays out of the mount lane
        self.assertFalse([key for key in mount if key[-1] in {"lane_merge", "staged_lane_merge"}])
        self.assertNotIn(("layerfs-daemon", "unmount"), mount)

    def test_a_default_run_takes_every_test_but_the_load_tests_whatever_the_day(self):
        load, default = set(test_selection.load_targets(self.meta)), test_selection.picked("default", self.meta)[1]
        self.assertTrue(all(default(key) for key in test_selection.recorded()))
        self.assertFalse(any(default(key) for key in load))

    def test_the_sweeps_read_the_switch_and_nothing_that_changes(self):
        helper = (test_selection.ROOT / "core/crates/layerfs-storage/tests/support/take.rs").read_text()
        self.assertEqual(set(re.findall(r'env::var\w*\("(\w+)"', helper)), {test_selection.ALL_STEPS})
        self.assertNotIn("std::time", helper)

    def test_binding_tests_are_in_no_tier(self):
        self.assertNotIn("layerfs-node", {package for package, _, _ in test_selection.test_targets(self.meta)})


class FaultSelection(unittest.TestCase):
    def test_exact_inventory_and_switches(self):
        cases = test_selection.FAULT_CASES
        self.assertEqual(len(cases), 157)
        plain, switched = test_selection.fault_builds(cases)
        self.assertFalse(plain[1])
        self.assertFalse(set(plain[0]) & set(switched[0]))
        self.assertEqual(set(plain[0] + switched[0]), {key[:2] for key in cases})
        for key, flag in test_selection.FAULT_TESTS.items():
            if key[:2] in switched[0]:
                self.assertIn(flag, switched[1])
        self.assertIn(("layerfs-api", "worker_fault"), switched[0])

    def test_prerequisites_and_mount_partition(self):
        with mock.patch("sys.platform", "linux"), mock.patch.dict(os.environ, {}, clear=True):
            ordinary, missing = test_selection.fault_plan(False, False)
            mounts, live = test_selection.fault_plan(True, False)
            self.assertEqual(set(live), test_selection.FAULT_HOST_MOUNT)
            self.assertEqual(mounts, test_selection.FAULT_LINUX_FUSE)
            self.assertEqual(set(missing), test_selection.FAULT_MACOS | test_selection.FAULT_POSTGRES)
            self.assertEqual(len(test_selection.FAULT_MACOS), 8)
            self.assertFalse((ordinary | missing.keys()) & (mounts | live.keys()))
            self.assertEqual(ordinary | missing.keys() | mounts | live.keys(), test_selection.FAULT_CASES)
            os.environ["LAYERFS_TEST_POSTGRES_URL"] = "dbname=DBNAME"
            self.assertEqual(len(test_selection.fault_plan(False, False)[1]), 10)
            self.assertEqual(set(test_selection.fault_plan(False, True)[1]), test_selection.FAULT_MACOS)

    def test_live_daemon_uses_the_build_layout(self):
        with (
            tempfile.TemporaryDirectory() as d,
            mock.patch.dict(os.environ, LAYERFS_BUILD=d),
            mock.patch("sys.platform", "linux"),
            mock.patch("os.uname", return_value=mock.Mock(machine="aarch64")),
        ):
            self.assertFalse(test_selection.live_daemon())
            daemon = Path(d) / "bundle/linux-aarch64/layerfs-daemon"
            daemon.parent.mkdir(parents=True)
            daemon.touch(mode=0o755)
            self.assertTrue(test_selection.live_daemon())


if __name__ == "__main__":
    unittest.main()
