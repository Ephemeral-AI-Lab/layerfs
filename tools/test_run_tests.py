import contextlib
import io
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import run_tests  # noqa: E402

# Answers as a Rust test program does: `--exact <name>` runs one test.
PROGRAM = """#!/bin/sh
case "$2" in
  good) echo "test good ... ok"; echo "test result: ok. 1 passed; 0 failed" ;;
  bad) echo "thread 'bad' panicked: left 1 right 2"; exit 101 ;;
  absent) echo "test result: ok. 0 passed; 0 failed" ;;
  skips) echo "test skips ... NOT_RUN: no server"; echo "test result: ok. 1 passed; 0 failed" ;;
  away) echo "test away ... NOT_RUN: LAYERFS_REMOTE_ENDPOINT unset"; echo "test result: ok. 1 passed; 0 failed" ;;
  both) echo "NOT_RUN: LAYERFS_REMOTE_ENDPOINT unset"; echo "NOT_RUN: no server"; echo "1 passed" ;;
  crashes) kill -SEGV $$ ;;
  field) echo "SIZES asked=7 measured=NOT_RUN(no tool)"; echo "1 passed" ;;
  late) echo "not a server: its reads are NOT_RUN here"; echo "1 passed" ;;
  slow) sleep 30 ;;
  leaves|leaves_and_hangs)
    "$PYTHON" -c 'import subprocess; subprocess.Popen(["sleep", "90"], start_new_session=True)'
    [ "$2" = leaves ] || sleep 30
    echo "test result: ok. 1 passed; 0 failed" ;;
  place) echo "url=$LAYERFS_TEST_POSTGRES_URL"; echo "1 passed"; exit 1 ;;
esac
"""


class OneProcessForEachTest(unittest.TestCase):
    def run_all(self, *names, jobs=2, limit=120):
        with tempfile.TemporaryDirectory() as folder:
            program = Path(folder) / "program"
            program.write_text(PROGRAM)
            program.chmod(0o755)
            runner = run_tests.Runner({("p", "b"): (Path(folder), str(program))}, jobs, False, False)
            said = io.StringIO()
            python = mock.patch.dict("os.environ", PYTHON=sys.executable)
            with contextlib.redirect_stdout(said), python, mock.patch.object(run_tests, "LIMIT", limit):
                runner.run([("p", "b", name) for name in names])
        return runner, said.getvalue()

    def test_only_a_test_that_ran_and_passed_counts_as_passed(self):
        runner, said = self.run_all("good", "bad", "absent", "skips")
        self.assertEqual(runner.passed, 1)
        self.assertEqual({key[2] for key in runner.failed}, {"bad", "absent"})
        self.assertEqual(runner.skipped, [(("p", "b", "skips"), "NOT_RUN: no server")])
        self.assertIn("left 1 right 2", said)

    def verdict(self, *names, may_be_empty=False, **more):
        runner, _ = self.run_all(*names, **more)
        code, missing = run_tests.verdict(runner, 0, names, may_be_empty)
        return run_tests.VERDICT[code], [(key[2], why) for key, why in missing]

    def test_only_a_run_that_missed_nothing_required_passes(self):
        self.assertEqual(self.verdict("good"), ("PASS", []))
        self.assertEqual(self.verdict("good", "away"), ("PASS", []))
        self.assertEqual(self.verdict("good", "skips"), ("INCOMPLETE", [("skips", "NOT_RUN: no server")]))
        # a test with two cases that did not run is as good as the required one
        self.assertEqual(self.verdict("good", "both"), ("INCOMPLETE", [("both", "NOT_RUN: no server")]))
        self.assertEqual(self.verdict("good", "late")[0], "INCOMPLETE")
        self.assertEqual(self.verdict("good", "field"), ("PASS", []))
        self.assertEqual(self.verdict("good", "skips", "crashes")[0], "FAIL")
        self.assertEqual(self.verdict("good", "slow", limit=0.3)[0], "FAIL")

    def test_a_missing_fault_switch_is_an_excuse_only_where_none_is_built(self):
        why = "NOT_RUN: the worker was built without layerfs-api/worker-fault"
        self.assertEqual((run_tests.outside(why), run_tests.outside(why, True)), (run_tests.FAULT, None))
        self.assertIsNone(run_tests.outside("NOT_RUN: not root"))
        self.assertIsNone(run_tests.outside("NOT_RUN: LAYERFS_TEST_POSTGRES_URL is unset"))

    def test_a_run_without_a_test_does_not_pass(self):
        self.assertEqual(self.verdict()[0], "INCOMPLETE")
        self.assertEqual(self.verdict("away")[0], "INCOMPLETE")
        self.assertEqual(self.verdict(may_be_empty=True)[0], "PASS")

    def test_a_program_that_does_not_start_leaves_the_run_incomplete(self):
        runner = run_tests.Runner({("p", "b"): (Path("/"), "/no/such/program")}, 1, False, False)
        runner.run([("p", "b", "x"), ("p", "b", "y")])
        code, missing = run_tests.verdict(runner, 0, [1], False)
        self.assertEqual((code, len(missing)), (run_tests.INCOMPLETE, 2))
        self.assertIn("could not start", missing[0][1])

    def test_a_test_past_the_limit_is_stopped_and_fails(self):
        runner, said = self.run_all("slow", limit=0.3)
        self.assertEqual([key[2] for key in runner.failed], ["slow"])
        self.assertIn("stopped after 0.3 s", said)
        self.assertLess(runner.took[("p", "b", "slow")], 10)

    def test_a_daemon_left_behind_holds_no_run_up(self):
        # apart: only the one that hangs may meet a short limit, however busy this computer is
        ends, _ = self.run_all("leaves")
        hangs, _ = self.run_all("leaves_and_hangs", limit=5)
        self.assertEqual((ends.passed, ends.failed), (1, []))
        self.assertEqual((hangs.passed, [key[2] for key in hangs.failed]), (0, ["leaves_and_hangs"]))
        self.assertLess(max(*ends.took.values(), *hangs.took.values()), 60)

    def test_each_worker_has_its_own_database(self):
        with mock.patch.dict("os.environ", LAYERFS_TEST_POSTGRES_URL="host=x dbname=DBNAME"):
            _, said = self.run_all("place", jobs=1)
        self.assertIn("url=host=x dbname=lfs_test_0", said)


class WhatChanged(unittest.TestCase):
    def test_changed_and_new_files_come_from_git(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder).resolve()

            def git(*words):
                name = ["-c", "user.name=t", "-c", "user.email=t@t"]
                subprocess.run(["git", "-C", str(root), *name, *words], check=True, capture_output=True)

            git("init", "-q")
            (root / "kept").write_text("1")
            (root / "edited").write_text("1")
            git("add", ".")
            git("commit", "-qm", "first")
            (root / "edited").write_text("2")
            (root / "new file").write_text("1")
            git("mv", "kept", "moved")
            with mock.patch.object(run_tests, "ROOT", root):
                paths, _ = run_tests.changed_files(None)
                # nothing to compare a commit with: `quick` takes what is not committed
                with self.assertRaisesRegex(SystemExit, "git cannot say"):
                    run_tests.changed_files(None, committed=True)
                git("commit", "-qam", "second")
                git("update-ref", "refs/remotes/origin/main", "HEAD~1")
                self.assertIn("edited", run_tests.changed_files(None, committed=True)[0])
            self.assertEqual(sorted(paths), ["edited", "kept", "moved", "new file"])

    def test_paths_can_be_named(self):
        with mock.patch("sys.stdin", io.StringIO("/core/a.rs\n\ntools/b.py\n")):
            self.assertEqual(run_tests.changed_files("-")[0], ["core/a.rs", "tools/b.py"])


class WholeRun(unittest.TestCase):
    """`main` with a program that is not built by cargo."""

    @classmethod
    def setUpClass(cls):
        cls.targets = list(run_tests.ci_tests.test_targets(run_tests.ci_tests.metadata()))

    def main(self, *words, tools=("OK", 0), changed="", also=(), left=None):
        """`also`: programs that the build leaves out. `left`: what `not_compiled` answers."""
        with tempfile.TemporaryDirectory() as folder:
            program = Path(folder) / "program"
            program.write_text(PROGRAM)
            program.chmod(0o755)
            built = []

            def build(binaries, features=()):
                built.append(set(features))
                return {("layerfs-api", "project_init"): (Path(folder), str(program))}

            real = subprocess.run

            def run(command, **more):
                if "unittest" not in command:
                    return real(command, **more)
                more["stdout"].write(tools[0] + "\n")
                return subprocess.CompletedProcess(command, tools[1])

            targets = [target for target in self.targets if target[:2] in {("layerfs-api", "project_init"), *also}]
            patches = [
                mock.patch.object(run_tests, "build", build),
                mock.patch.object(run_tests.ci_tests, "test_targets", lambda meta: targets),
                mock.patch.object(run_tests.ci_tests, "not_compiled", lambda meta, names, fault: dict(left or {})),
                mock.patch.object(run_tests, "listed", lambda program, *more: [] if more else ["good", "install::good"]),
                mock.patch.object(run_tests.ci_tests, "BASIC", set()),
                mock.patch.object(run_tests.subprocess, "run", run),
                mock.patch.object(run_tests.os, "geteuid", lambda: 0),
                mock.patch.object(run_tests.Runner, "command", lambda self, key: [str(program), "--exact", key[2].split("::")[-1]]),
                mock.patch.object(run_tests.shutil, "which", lambda name: name),
                mock.patch.object(run_tests.Path, "exists", lambda self: True),
                mock.patch("sys.argv", ["run_tests.py", *words]),
                mock.patch("sys.stdin", io.StringIO(changed)),
            ]
            said = io.StringIO()
            with contextlib.ExitStack() as stack, contextlib.redirect_stdout(said):
                for one in patches:
                    stack.enter_context(one)
                code = run_tests.main()
        return run_tests.VERDICT[code], built, said.getvalue()

    def test_a_tool_test_that_skips_itself_is_no_pass(self):
        self.assertEqual(self.main("default")[0], "PASS")
        code, _, said = self.main("default", tools=("OK (skipped=2)", 0))
        self.assertEqual(code, "INCOMPLETE")
        self.assertIn("REQUIRED, not run the tests of the tools (NOT_RUN: skipped=2)", said)
        self.assertEqual(self.main("default", tools=("FAILED (failures=1)", 1))[0], "FAIL")

    def test_what_the_build_left_out_is_named_and_is_no_pass(self):
        code, _, said = self.main("default", also=[("layerfs-api", "backup")])
        self.assertEqual(code, "INCOMPLETE")
        self.assertIn("REQUIRED, not run layerfs-api backup every test (the build left this program out)", said)
        lost, switched = ("layerfs-api", "project_init", "lost"), ("layerfs-api", "project_init", "switched")
        code, _, said = self.main("default", left={"a fault switch": [switched], "a Mac": [lost, lost]})
        self.assertEqual(code, "PASS")
        self.assertIn("not compiled here: 2 that need a Mac", said)
        self.assertIn("not compiled here: 1 that need a fault switch (`default --fault`)", said)
        code, _, said = self.main("default", left={None: [lost]})
        self.assertEqual(code, "INCOMPLETE")
        self.assertIn("REQUIRED, not run layerfs-api project_init lost (in the source", said)
        self.assertEqual(self.main("default", "--fault", left={None: [switched]})[0], "INCOMPLETE")

    def test_a_test_of_both_halves_runs_in_each(self):
        self.assertIn(": 2 tests of", self.main("default")[2])
        self.assertIn(": 1 tests of", self.main("default", "--mount")[2])

    def test_the_faults_run_unless_the_change_is_known_not_to_reach_them(self):
        for changed, builds in (("", 1), ("engine/crates/layerfs-store-service/src/lib.rs", 1), ("engine/crates/layerfs-vfs/src/lib.rs", 0)):
            self.assertEqual(len(self.main("default", "--fault", "--changed", "-", changed=changed)[1]), builds, changed)


class NamedInTheRunner(unittest.TestCase):
    def test_what_changes_the_firewall_runs_alone_and_one_test_mounts_its_own_control_files(self):
        found = set()
        for package, name, root in run_tests.ci_tests.test_targets(run_tests.ci_tests.metadata()):
            for file, path in run_tests.ci_tests.sources(root).items():
                text = run_tests.ci_tests.text_of(file)
                tests = [path + test for _, test in run_tests.ci_tests.tests_of(text)]
                found |= {(package, name, test) for test in tests if run_tests.ALONE.search(test) or test == run_tests.MOUNTS_IT_ITSELF}
                if "LAYERFS_TEST_NETWORK_ALONE" in text:
                    self.assertTrue(any(run_tests.ALONE.search(test) for test in tests), file)
        (own,) = [key for key in found if key[2] == run_tests.MOUNTS_IT_ITSELF]
        self.assertTrue(any(key[2].endswith("refuses_the_start") for key in found))
        runner = run_tests.Runner({own[:2]: ("/", "/program")}, 1, True, False)
        self.assertNotIn(run_tests.OWN_MOUNTS, runner.command(own))
        self.assertIn(run_tests.OWN_MOUNTS, runner.command((*own[:2], "another")))


class WhatCargoBuilt(unittest.TestCase):
    def test_a_name_shared_by_two_packages_keeps_to_the_one_asked_for(self):
        def line(package):
            target = {"name": "store", "kind": ["test"]}
            return json.dumps(
                {"manifest_path": f"/w/{package}/Cargo.toml", "target": target, "profile": {"test": True}}
                | {"executable": f"/t/{package}"}
            )

        built = subprocess.CompletedProcess([], 0, stdout="\n".join([line("a"), line("b"), "not json"]))
        meta = {"packages": [{"name": name, "manifest_path": f"/w/{name}/Cargo.toml"} for name in "ab"]}
        with mock.patch.object(run_tests.subprocess, "run", return_value=built) as cargo:
            with mock.patch.object(run_tests.ci_tests, "metadata", return_value=meta):
                found = run_tests.build([("a", "store")])
        self.assertEqual(found, {("a", "store"): (Path("/w/a"), "/t/a")})
        self.assertIn("--test=store", cargo.call_args[0][0])
        self.assertIn("--workspace", cargo.call_args[0][0])
        self.assertNotIn("--features", cargo.call_args[0][0])

    def test_the_fault_switches_are_built_apart(self):
        built = subprocess.CompletedProcess([], 0, stdout="")
        with mock.patch.object(run_tests.subprocess, "run", return_value=built) as cargo:
            with mock.patch.object(run_tests.ci_tests, "metadata", return_value={"packages": []}):
                with mock.patch.dict("os.environ", CARGO_TARGET_DIR="/t"):
                    run_tests.build([("a", "store")], {"b/y", "a/x"})
        self.assertIn("a/x,b/y", cargo.call_args[0][0])
        self.assertEqual(cargo.call_args[1]["env"]["CARGO_TARGET_DIR"], "/t/fault")


if __name__ == "__main__":
    unittest.main()
