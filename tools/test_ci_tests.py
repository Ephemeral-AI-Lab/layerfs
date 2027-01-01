import io
import json
import os
import re
import subprocess
import sys
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import ci_tests  # noqa: E402


AWAY, FAULT = "another system or cargo feature", "a fault switch (`default --fault`)"


class SelectionAgainstTheTree(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.meta = ci_tests.metadata()

    def test_what_the_lists_name_is_in_the_source(self):
        """A test that was renamed selects nothing, and nothing else says so."""
        tests, programs = set(), set()
        for package, name, root in ci_tests.test_targets(self.meta):
            programs.add((package, name))
            for file, (path, _) in ci_tests.sources(root).items():
                tests |= {(package, name, path + test) for _, test in ci_tests.tests_of(ci_tests.text_of(file))}
        for key in {*ci_tests.ROOT_TARGETS, *ci_tests.BOTH_HALVES, *ci_tests.FAULT_TESTS, *ci_tests.BASIC}:
            inside = [one for one in tests if one == key or one[:2] == key[:2] and one[2].startswith(f"{key[-1]}::")]
            self.assertTrue(inside or key in programs, f"no test is {key}")
        self.assertEqual({key[:2] for key in ci_tests.recorded()} - programs, set())

    def test_no_slow_or_basic_test_runs_with_the_mounts(self):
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

    def test_the_fault_run_takes_every_test_that_names_a_fault_switch(self):
        faults = ci_tests.FAULT_TESTS
        features = {package["name"]: package["features"] for package in self.meta["packages"]}
        for feature in faults.values():
            package, _, name = feature.partition("/")
            self.assertIn(name, features[package])
        for package, name, source in ci_tests.test_targets(self.meta):
            for file, (path, _) in ci_tests.sources(source).items():
                gated = re.compile(r'cfg\([^\]]*feature = "[a-z]+-fault"')
                text, found = file.read_text(), []
                # a module that only a build with the switch has counts when it holds tests
                for module in [module for marks, module in ci_tests.MODULE.findall(text) if gated.search(marks)]:
                    inside = [
                        one for one, (at, _) in ci_tests.sources(source).items() if at.startswith(f"{path}{module}::")
                    ]
                    if any(ci_tests.tests_of(ci_tests.text_of(one)) for one in inside):
                        found.append(f"{path}{module}")
                if gated.search(ci_tests.MODULE.sub("", text)):
                    found.append(path)
                for one in found:
                    self.assertTrue(ci_tests.among((package, name, one), faults), f"no run takes {file} {one}")
        self.assertTrue(ci_tests.Change(["engine/crates/layerfs-daemon/src/lib.rs"], self.meta).reaches_faults())
        step = "engine/crates/layerfs-store-service/src/workspace/owner/reclaim/step.rs"
        for path in ("tools/run_tests.py", "tools/test_container/Dockerfile", step):
            self.assertTrue(ci_tests.Change([path], self.meta).reaches_faults(), path)
        self.assertFalse(ci_tests.Change(["engine/crates/layerfs-vfs/src/lib.rs"], self.meta).reaches_faults())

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
            left = ci_tests.not_compiled(meta, {("p", "b"): ["plain::a"]})
            self.assertEqual(left, {AWAY: macs, FAULT: fault})
            # a program that lists nothing: no `cfg` says why `plain::a` is not there
            left = ci_tests.not_compiled(meta, {("p", "b"): []})
            self.assertEqual(left, {AWAY: macs, FAULT: fault, None: [("p", "b", "plain::a")]})
            self.assertEqual(ci_tests.not_compiled(meta, {}), {})
            # built with the switches, a switch is no reason
            left = ci_tests.not_compiled(meta, {("p", "b"): ["plain::a"]}, fault=True)
            self.assertEqual(left, {AWAY: macs, None: fault})
            # a condition on the `mod` line counts too, and what this system is excuses nothing
            root = Path(folder) / "another.rs"
            root.write_text('#[cfg(target_os = "macos")]\nmod late;\n')
            (Path(folder) / "late.rs").write_text("#[test]\nfn a() {}\n")
            meta["packages"][0]["targets"][0]["src_path"] = str(root)
            late = [("p", "b", "late::a")]
            self.assertEqual(ci_tests.not_compiled(meta, {("p", "b"): []}), {AWAY: late})
            with mock.patch("sys.platform", "darwin"):
                self.assertEqual(ci_tests.not_compiled(meta, {("p", "b"): []}), {None: late})
            # and so is a choice that holds this system
            root = Path(folder) / "both.rs"
            systems = 'any(target_os = "macos", target_os = "linux")'
            root.write_text(
                f"/// Counts #[test]\nfn no_test() {{}}\n#[cfg({systems})]\nmod late;\n"
                f"#[cfg(not({systems}))]\n#[test]\n// not #[test]\nfn b() {{}}\n"
            )
            meta["packages"][0]["targets"][0]["src_path"] = str(root)
            left = ci_tests.not_compiled(meta, {("p", "b"): []})
            self.assertEqual(left, {AWAY: [("p", "b", "b")], None: late})
            # the words of a comment, and a test that is only ignored elsewhere, excuse nothing
            root = Path(folder) / "words.rs"
            root.write_text('// as on macos\n#[cfg_attr(not(feature = "x"), ignore = "x")]\n#[test]\nfn a() {}\n')
            meta["packages"][0]["targets"][0]["src_path"] = str(root)
            self.assertEqual(ci_tests.not_compiled(meta, {("p", "b"): []}), {None: [("p", "b", "a")]})

    def test_mount_group_includes_moved_sdk_targets(self):
        mount = ci_tests.mount_targets(self.meta)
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
        load, default = set(ci_tests.load_tests(self.meta)), ci_tests.picked("default", self.meta)[1]
        self.assertTrue(all(default(key) for key in ci_tests.recorded()))
        self.assertFalse(any(default(key) for key in load))

    def test_the_sweeps_read_the_switch_and_nothing_that_changes(self):
        helper = (ci_tests.ROOT / "core/crates/layerfs-storage/tests/support/take.rs").read_text()
        self.assertEqual(set(re.findall(r'env::var\w*\("(\w+)"', helper)), {ci_tests.ALL_STEPS})
        self.assertNotIn("std::time", helper)

    def test_binding_tests_are_in_no_tier(self):
        self.assertNotIn("layerfs-node", {package for package, _, _ in ci_tests.test_targets(self.meta)})


class FaultSelectionTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.meta = ci_tests.metadata()
        cls.tests = set()
        cls.targets = set()
        for package, name, root in ci_tests.test_targets(cls.meta):
            cls.targets.add((package, name))
            for file, (path, _) in ci_tests.sources(root).items():
                cls.tests |= {(package, name, path + test) for _, test in ci_tests.tests_of(ci_tests.text_of(file))}
        cls.features = {package["name"]: package["features"] for package in cls.meta["packages"]}

    def test_every_fault_row_names_a_real_test_feature_and_gate(self):
        for row in ci_tests.FAULT:
            with self.subTest(row=f"{row.package} {row.binary}"):
                self.assertIn((row.package, row.binary), self.targets)
                self.assertTrue(set(row.features) <= set(self.features[row.package]))
                self.assertFalse(set(row.features) & set(self.features[row.package].get("default", [])))
                self.assertIn(row.requires, (None, *ci_tests.HOST_GATES))
                for name in row.tests:
                    self.assertIn((row.package, row.binary, name), self.tests, f"missing {row.package} {row.binary} {name}")
        for path, requires in ci_tests.FAULT_JS:
            self.assertTrue((ci_tests.ROOT / path).is_file(), path)
            self.assertIn(requires, (None, *ci_tests.HOST_GATES))

    def test_workspace_build_groups_collapse_to_at_most_three_invocations(self):
        groups = ci_tests.workspace_build_groups(ci_tests.FAULT)
        self.assertLessEqual(len(groups), 3)
        self.assertEqual([g[0] for g in groups], ["plain", "fault", "extra"])
        mixed = ci_tests.fault("layerfs-api", "x", "t", features=("machine", "worker-fault"))
        mg = ci_tests.workspace_build_groups([mixed])
        self.assertEqual([g[0] for g in mg], ["fault"])

    def test_skip_detection_counts_not_run_and_ignores_metric_fields(self):
        name = "x::y"
        ok = f"running 1 test\ntest {name} ... ok\n"
        self.assertEqual(ci_tests.rust_verdict(name, 0, ok, ""), ("passed", ""))
        self.assertEqual(ci_tests.rust_verdict(name, 0, ok, "NOT_RUN: missing binary\n")[0], "not_run")
        self.assertEqual(ci_tests.rust_verdict(name, 0, ok, "SKIPPED not root\n")[0], "not_run")
        self.assertEqual(ci_tests.rust_verdict(name, 0, ok, "NOT RUN: absent\n")[0], "not_run")
        self.assertEqual(ci_tests.rust_verdict(name, 0, ok, "skipped: env unset\n")[0], "not_run")
        self.assertEqual(ci_tests.rust_verdict(name, 0, ok, "foo: SKIPPED x\n")[0], "not_run")
        self.assertEqual(ci_tests.rust_verdict(name, 0, ok, "result: skipped: x\n")[0], "not_run")
        self.assertEqual(ci_tests.rust_verdict(name, 0, ok, "not_run: missing tool\n")[0], "not_run")
        self.assertEqual(ci_tests.rust_verdict(name, 0, ok, "NOT_RUN: 123\n")[0], "not_run")
        self.assertEqual(ci_tests.rust_verdict(name, 0, ok, "NOT RUN: 1 missing\n")[0], "not_run")
        self.assertEqual(ci_tests.rust_verdict(name, 0, ok, "NOT_RUN: \"foo\"\n")[0], "not_run")
        self.assertEqual(ci_tests.rust_verdict(name, 0, ok, "NOT_RUN: 'foo'\n")[0], "not_run")
        self.assertEqual(ci_tests.rust_verdict(name, 0, ok, "SKIPPED: \"no docker\"\n")[0], "not_run")
        self.assertEqual(ci_tests.rust_verdict(name, 0, ok + "skipped: 0\nSKIPPED: 0\nnot_run: 0\n", ""), ("passed", ""))
        self.assertEqual(ci_tests.rust_verdict(name, 0, ok + "metric=NOT_RUN\n", ""), ("passed", ""))
        self.assertEqual(ci_tests.rust_verdict(name, 0, ok + "{\"status\":\"NOT_RUN\"}\n", ""), ("passed", ""))
        self.assertEqual(ci_tests.rust_verdict(name, 0, ok + "NOT_RUN=1\nSKIPPED=1\n", ""), ("passed", ""))
        self.assertEqual(ci_tests.rust_verdict(name, None, ok, "")[0], "failed")
        self.assertEqual(ci_tests.rust_verdict(name, 0, "test x::y ... ignored\n", "")[0], "failed")

    def test_tap_counts_skip_todo_case_insensitive_and_nested_subtests(self):
        tap = (
            "TAP version 13\n"
            "# Subtest: parent\n"
            "    ok 1 - child # skip nested reason\n"
            "ok 2 - parent\n"
            "ok 3 - pids # SKIP NOT_RUN: needs pids limit\n"
            "ok 4 - name with # hash inside # SKIP real\n"
            "ok 5 - pending # TODO later\n"
            "ok 6 - tag # SKIP_FOO\n"
            "not ok 7 - boom\n"
        )
        self.assertEqual(
            ci_tests.tap_results(tap),
            [
                ("child", "not_run", "skip nested reason"),
                ("parent", "passed", ""),
                ("pids", "not_run", "SKIP NOT_RUN: needs pids limit"),
                ("name with # hash inside", "not_run", "SKIP real"),
                ("pending", "not_run", "TODO later"),
                ("tag # SKIP_FOO", "passed", ""),
                ("boom", "failed", ""),
            ],
        )

    def test_fault_runner_batched_builds_skips_and_exit_codes(self):
        host = ci_tests.Host("linux", False, False, None, False, False)
        tap = "TAP version 13\nok 1 - ok\nok 2 - lim # SKIP NOT_RUN: pids\n1..2\n"
        seen = []

        def fake_run(cmd, **opts):
            seen.append((cmd, opts))
            if cmd[0] == "cargo" and "--no-run" in cmd:
                want = {w.split("=", 1)[1] for w in cmd if w.startswith("--test=")}
                lines = []
                for row in ci_tests.FAULT:
                    if row.binary in want:
                        lines.append(json.dumps({
                            "manifest_path": f"/r/{row.package}/Cargo.toml",
                            "executable": f"/t/{row.package}-{row.binary}",
                            "target": {"name": row.binary, "kind": ["test"]},
                        }))
                return subprocess.CompletedProcess(cmd, 0, "\n".join(lines), "")
            if cmd[-3:] == ["--list", "--format", "terse"]:
                pkg, _, binary = cmd[0].rsplit("/", 1)[1].split("-", 1)[0], "", cmd[0].rsplit("/", 1)[1]
                names = [
                    n for r in ci_tests.FAULT if f"{r.package}-{r.binary}" == binary for n in r.tests
                ]
                return subprocess.CompletedProcess(cmd, 0, "".join(f"{n}: test\n" for n in names), "")
            if "--exact" in cmd:
                name = cmd[cmd.index("--exact") + 1]
                extra = "NOT_RUN: self-skip\n" if "table_lock" in name else ""
                return subprocess.CompletedProcess(cmd, 0, f"test {name} ... ok\n", extra)
            if cmd[:2] == ["node", "--test"]:
                return subprocess.CompletedProcess(cmd, 0, tap, "")
            return subprocess.CompletedProcess(cmd, 0, "", "")

        with redirect_stdout(io.StringIO()) as buf:
            rc = ci_tests.main(["fault", "--jobs", "2"], run=fake_run, host=host)
        self.assertEqual(rc, 2)  # INCOMPLETE: host-gated + self-skipped rows exist
        self.assertIn("NOT_RUN layerfs-home call table_lock::", buf.getvalue())
        self.assertIn("NOT_RUN node api/node/test/calls/concurrency.test.mjs lim", buf.getvalue())
        cargo_builds = [c for c, _ in seen if c[0] == "cargo" and "--no-run" in c]
        self.assertLessEqual(len(cargo_builds), 3)
        self.assertTrue(all("--workspace" in c for c in cargo_builds))

        with redirect_stdout(io.StringIO()):
            show_rc = ci_tests.main(["fault", "--show"], run=fake_run, host=host)
        self.assertEqual(show_rc, 0)

        full_host = ci_tests.Host("linux", True, False, "/usr/bin/fusermount3", True, True)
        def full_run(cmd, **opts):
            if cmd[:4] == ["cargo", "+1.85.1", "build", "--locked"]:
                if "--bin" in cmd:
                    name = cmd[cmd.index("--bin") + 1]
                    pkg = cmd[cmd.index("-p") + 1]
                    return subprocess.CompletedProcess(
                        cmd, 0,
                        json.dumps({
                            "manifest_path": f"/r/{pkg}/Cargo.toml",
                            "executable": f"/t/{name}",
                            "target": {"name": name, "kind": ["bin"]},
                        }),
                        "",
                    )
                return subprocess.CompletedProcess(cmd, 0, "", "")
            if "--exact" in cmd and "wide" in cmd[cmd.index("--exact") + 1]:
                return subprocess.CompletedProcess(cmd, 1, "", "boom\n")
            return fake_run(cmd, **opts)
        with redirect_stdout(io.StringIO()) as full_buf:
            full_rc = ci_tests.main(["fault", "--include-wide", "--jobs", "2"], run=full_run, host=full_host)
        self.assertEqual(full_rc, 1)
        self.assertIn("FAILED  layerfs-store-service commit_fault_wide", full_buf.getvalue())

        def pass_run(cmd, **opts):
            if cmd[:2] == ["node", "--test"]:
                return subprocess.CompletedProcess(cmd, 0, "TAP version 13\nok 1 - ok\n1..1\n", "")
            if "--exact" in cmd:
                name = cmd[cmd.index("--exact") + 1]
                return subprocess.CompletedProcess(cmd, 0, f"test {name} ... ok\n", "")
            return full_run(cmd, **opts)

        with redirect_stdout(io.StringIO()):
            pass_rc = ci_tests.main(["fault", "--include-wide", "--jobs=2"], run=pass_run, host=full_host)
        self.assertEqual(pass_rc, 0)
        with self.assertRaises(SystemExit):
            ci_tests.main(["fault", "--jobs=bad"], run=pass_run, host=full_host)
        code, out, err = ci_tests.bounded(
            subprocess.run,
            [sys.executable, "-c", "import sys, time; sys.stdout.buffer.write(b\"\\xffok\\n\"); sys.stdout.flush(); time.sleep(5)"],
            0.3,
        )
        self.assertIsNone(code)
        self.assertIn("ok", out)


if __name__ == "__main__":
    unittest.main()
