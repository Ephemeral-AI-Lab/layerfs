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
  slow) sleep 30 ;;
  leaves|leaves_and_hangs)
    "$PYTHON" -c 'import subprocess; subprocess.Popen(["sleep", "20"], start_new_session=True)'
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

    def test_a_test_past_the_limit_is_stopped_and_fails(self):
        runner, said = self.run_all("slow", limit=0.3)
        self.assertEqual([key[2] for key in runner.failed], ["slow"])
        self.assertIn("stopped after 0.3 s", said)
        self.assertLess(runner.took[("p", "b", "slow")], 10)

    def test_a_daemon_left_behind_holds_no_run_up(self):
        runner, _ = self.run_all("leaves", "leaves_and_hangs", limit=5)
        self.assertEqual((runner.passed, [key[2] for key in runner.failed]), (1, ["leaves_and_hangs"]))
        self.assertLess(max(runner.took.values()), 15)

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
            self.assertEqual(sorted(paths), ["edited", "kept", "moved", "new file"])

    def test_paths_can_be_named(self):
        with mock.patch("sys.stdin", io.StringIO("/core/a.rs\n\ntools/b.py\n")):
            self.assertEqual(run_tests.changed_files("-")[0], ["core/a.rs", "tools/b.py"])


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


if __name__ == "__main__":
    unittest.main()
