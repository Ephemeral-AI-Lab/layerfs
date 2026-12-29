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
import pg_sessions
import run_tests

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


class WorkerSessions(unittest.TestCase):
    def test_match_by_slot_and_time_without_guessing_at_boundaries(self):
        windows = [
            "0\t1000000000\t1005500000\tp\tb\ta",
            "1\t1000000000\t1008000000\tp\tb\tb",
            "0\t1005500000\t1009000000\tp\tb\tc",
        ]
        log = [
            f"1.00{ms} lfs_test_{slot} LOG:  connection authorized: user=test"
            for ms, slot in [(2, 0), (3, 0), (3, 1), (5, 0), (7, 0), (9, 2)]
        ]
        log.append("1.003 lfs_test_1 LOG:  connection received: host=localhost")
        counts, unmatched = pg_sessions.attribute(windows, log)
        self.assertEqual(counts, {("p", "b", "a"): 2, ("p", "b", "b"): 1, ("p", "b", "c"): 1})
        self.assertEqual(unmatched, 2)
        with self.assertRaises(ValueError):
            pg_sessions.attribute(windows + windows, log)


class OneProcessForEachTest(unittest.TestCase):
    def run_all(self, *names, jobs=2, limit=120, windows=False):
        with tempfile.TemporaryDirectory() as folder:
            program = Path(folder) / "program"
            program.write_text(PROGRAM)
            program.chmod(0o755)
            runner = run_tests.Runner({("p", "b"): (Path(folder), str(program))}, jobs, False, False)
            if windows:
                runner.windows = []
            said = io.StringIO()
            python = mock.patch.dict("os.environ", PYTHON=sys.executable)
            with contextlib.redirect_stdout(said), python, mock.patch.object(run_tests, "LIMIT", limit):
                runner.run([("p", "b", name) for name in names])
        return runner, said.getvalue()

    def test_worker_windows_include_failed_and_skipped_cases_and_never_overlap_per_slot(self):
        runner, _ = self.run_all("good", "bad", "absent", "skips", windows=True)
        self.assertEqual(len(runner.windows), 4)
        self.assertEqual({tuple(row[3:]) for row in runner.windows}, set(runner.took))
        end = {0: 0, 1: 0}
        for slot, start, stop, *_ in runner.windows:
            self.assertLessEqual(end[slot], start)
            self.assertLessEqual(start, stop)
            end[slot] = stop

    def test_only_a_test_that_ran_and_passed_counts_as_passed(self):
        runner, said = self.run_all("good", "bad", "absent", "skips")
        self.assertEqual(runner.passed, 1)
        self.assertEqual({key[2] for key in runner.failed}, {"bad", "absent"})
        self.assertEqual(runner.skipped, [(("p", "b", "skips"), "NOT_RUN: no server")])
        self.assertIn("left 1 right 2", said)

    def test_skips_are_incomplete_and_failures_take_priority(self):
        runner, _ = self.run_all("good", "skips")
        self.assertEqual(run_tests.result(runner, 0, False), 2)
        self.assertEqual(run_tests.result(runner, 1, False), 1)
        runner, _ = self.run_all("bad", "skips")
        self.assertEqual(run_tests.result(runner, 0, False), 1)

    def test_empty_selection_needs_explicit_permission(self):
        runner, _ = self.run_all()
        self.assertEqual(run_tests.result(runner, 0, False), 2)
        self.assertEqual(run_tests.result(runner, 0, True), 0)

    def test_pidfd_refused_still_collects_success_and_failure(self):
        with mock.patch.object(run_tests.os, "pidfd_open", side_effect=PermissionError, create=True):
            runner, _ = self.run_all("good", "bad")
        self.assertEqual(run_tests.result(runner, 0, False), 1)
        self.assertEqual(runner.passed, 1)
        self.assertEqual([key[2] for key in runner.failed], ["bad"])

    @unittest.skipUnless(hasattr(run_tests.select, "poll"), "requires poll")
    def test_event_wait_closes_fd_and_uses_remaining_timeout(self):
        child = mock.Mock(pid=123)
        poller = mock.Mock()
        with (
            mock.patch.object(run_tests.os, "pidfd_open", return_value=42, create=True),
            mock.patch.object(run_tests.os, "close") as close,
            mock.patch.object(run_tests.select, "poll", return_value=poller),
            mock.patch.object(run_tests.time, "monotonic", side_effect=[0, 1, 120]),
        ):
            run_tests.wait_for_test(child)
        poller.register.assert_called_once_with(42, run_tests.select.POLLIN)
        poller.poll.assert_called_once_with(119000)
        close.assert_called_once_with(42)
        child.wait.assert_called_once_with(timeout=0)

    def test_a_test_past_the_limit_is_stopped_and_fails(self):
        runner, said = self.run_all("slow", limit=0.3)
        self.assertEqual([key[2] for key in runner.failed], ["slow"])
        self.assertIn("stopped after 0.3 s", said)
        self.assertLess(runner.took[("p", "b", "slow")], 10)

    def test_a_daemon_left_behind_holds_no_run_up(self):
        runner, _ = self.run_all("leaves", "leaves_and_hangs", limit=5)
        self.assertEqual((runner.passed, [key[2] for key in runner.failed]), (1, ["leaves_and_hangs"]))
        self.assertLess(max(runner.took.values()), 15)

    def test_private_worker_deadline_uses_normal_queue_but_counters_stay_exclusive(self):
        runner = run_tests.Runner({}, 1, False, False)
        counter = ("daemon", "mounted", "drain::count_resources")
        short = ("p", "b", "fast")
        with (
            mock.patch.object(runner, "one") as one,
            mock.patch.object(run_tests.ci_tests, "recorded", return_value={run_tests.IDLE_EXIT: 20}),
        ):
            runner.run([counter, short, run_tests.IDLE_EXIT])
        self.assertEqual(one.call_args_list, [mock.call(run_tests.IDLE_EXIT), mock.call(short), mock.call(counter)])

    def test_tools_share_the_pool_and_finish_before_exclusive_checks(self):
        runner = run_tests.Runner({}, 2, False, False)
        meet = run_tests.threading.Barrier(2, timeout=5)
        done = run_tests.threading.Event()

        def tools():
            meet.wait()
            done.set()
            return 1, 0.25

        def one(key):
            if key[2] == "plain":
                meet.wait()
            else:
                self.assertTrue(done.is_set())

        keys = [("p", "b", "plain"), ("p", "b", "thread_limit")]
        with mock.patch.object(run_tests, "run_tools", tools), mock.patch.object(runner, "one", one):
            code, seconds = runner.run(keys, tools=True)
        self.assertEqual((code, seconds), (1, 0.25))
        self.assertEqual(run_tests.result(runner, code, True), 1)

    def test_tools_timeout_fails_the_run_and_stops_children(self):
        with (
            mock.patch.object(run_tests.subprocess, "Popen") as popen,
            mock.patch.object(run_tests.os, "killpg") as kill,
        ):
            child = popen.return_value.__enter__.return_value
            with mock.patch.object(run_tests, "wait_for_test", side_effect=subprocess.TimeoutExpired("tools", 120)):
                self.assertEqual(run_tests.run_tools()[0], 1)
            kill.assert_called_once_with(child.pid, run_tests.signal.SIGKILL)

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


class LoadDiscovery(unittest.TestCase):
    def test_one_ignored_listing_per_binary_and_no_unmarked_tests(self):
        target = ("daemon", "mixed")
        program = (Path("/work"), "/target/mixed")
        args = mock.Mock(tier="load", jobs=2, mount=False, mount_plan=None, show=False)
        with (
            mock.patch.object(run_tests.ci_tests, "metadata", return_value={}),
            mock.patch.object(run_tests.ci_tests, "mount_targets", return_value=[(*target, "mounted")]),
            mock.patch.object(
                run_tests.ci_tests, "load_tests", return_value=[(*target, "wide"), (*target, "mounted::wide")]
            ),
            mock.patch.object(run_tests.ci_tests, "slow_tests", return_value=[]),
            mock.patch.object(run_tests, "build", return_value={target: program}),
            mock.patch.object(run_tests, "listed", return_value=["wide", "manual", "mounted::wide"]) as listing,
        ):
            _, selected, _, elsewhere, *_ = run_tests.discover(args)
            listing.assert_called_once_with(program, "--ignored")
            self.assertEqual(selected, [(*target, "wide")])
            self.assertEqual(elsewhere, [(*target, "mounted::wide")])
            listing.return_value = ["manual", "wide"]
            with self.assertRaisesRegex(SystemExit, "mounted::wide"):
                run_tests.discover(args)


class MountPlan(unittest.TestCase):
    def test_combined_selection_matches_standalone_mount_in_mixed_binary(self):
        with tempfile.TemporaryDirectory() as tmp:
            plan = Path(tmp) / "plan"
            target = ("daemon", "mixed")
            programs = {target: (Path(tmp), "/target/mixed")}
            args = mock.Mock(tier="default", jobs=2, mount=False, mount_plan=plan, show=False)
            with (
                mock.patch.object(run_tests.ci_tests, "metadata", return_value={}),
                mock.patch.object(run_tests.ci_tests, "picked", return_value=(None, lambda key: True)),
                mock.patch.object(run_tests.ci_tests, "mount_targets", return_value=[(*target, "mounted")]),
                mock.patch.object(run_tests.ci_tests, "load_tests", return_value=[]),
                mock.patch.object(run_tests.ci_tests, "slow_tests", return_value=[]),
                mock.patch.object(run_tests, "build", return_value=programs) as build,
                mock.patch.object(
                    run_tests,
                    "listed",
                    side_effect=[["unit", "mounted::read", "mounted::ignored"], ["mounted::ignored"]] * 2,
                ),
            ):
                self.assertEqual(run_tests.discover(args)[1], [(*target, "unit")])
                saved = run_tests.read_mount_plan(plan, "default")
                build.assert_called_once()
                args.mount, args.mount_plan = True, None
                self.assertEqual(saved, run_tests.discover(args)[:2])
                self.assertEqual(saved[1], [(*target, "mounted::read")])

    def test_only_mount_programs_cross_the_phase_boundary(self):
        with tempfile.TemporaryDirectory() as tmp, mock.patch.object(run_tests.ci_tests, "turn", return_value=1):
            plan = Path(tmp) / "plan"
            program = (Path(tmp), "/target/example")
            keys = [("daemon", "mixed", "mounted::read")]
            programs = {("daemon", "mixed"): program, ("other", "ordinary"): program}
            run_tests.write_mount_plan(plan, "default", programs, keys)
            self.assertEqual(run_tests.read_mount_plan(plan, "default"), ({("daemon", "mixed"): program}, keys))
            with self.assertRaises(ValueError):
                run_tests.read_mount_plan(plan, "load")
            with self.assertRaises(FileExistsError):
                run_tests.write_mount_plan(plan, "default", programs, keys)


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
            found = run_tests.build([("a", "store")], meta)
        self.assertEqual(found, {("a", "store"): (Path("/w/a"), "/t/a")})
        self.assertIn("--test=store", cargo.call_args[0][0])
        self.assertIn("--workspace", cargo.call_args[0][0])


if __name__ == "__main__":
    unittest.main()
