import contextlib
import io
import json
import os
import re
import signal
import stat
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import run_tests


def alone(key):
    return run_tests.test_selection.among(key, run_tests.ALONE)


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
  sweeps)
    if [ "$LAYERFS_TEST_ALL_STEPS" = 1 ]; then echo "test sweeps ... STEPS kill: all 41"
    else echo "test sweeps ... STEPS kill: 9 of 41, 32 left out; --all-steps"; echo "STEPS drop: 3 of 11, 8 left out; --all-steps"; fi
    echo "test result: ok. 1 passed; 0 failed" ;;
esac
"""


class OneProcessForEachTest(unittest.TestCase):
    def run_all(self, *names, jobs=2, limit=120, all_steps=False):
        with tempfile.TemporaryDirectory() as folder:
            program = Path(folder) / "program"
            program.write_text(PROGRAM)
            program.chmod(0o755)
            runner = run_tests.Runner({("p", "b"): (Path(folder), str(program))}, jobs, all_steps=all_steps)
            said = io.StringIO()
            python = mock.patch.dict("os.environ", PYTHON=sys.executable)
            with contextlib.redirect_stdout(said), python, mock.patch.object(run_tests, "LIMIT", limit):
                runner.run([("p", "b", name) for name in names])
        return runner, said.getvalue()

    def test_only_a_test_that_ran_and_passed_counts_as_passed(self):
        runner, said = self.run_all("good", "bad", "absent", "skips")
        self.assertEqual(runner.passed, 1)
        self.assertEqual({key[2] for key in runner.failed}, {"bad", "absent"})
        self.assertEqual(runner.missing, [(("p", "b", "skips"), "NOT_RUN: no server")])
        self.assertIn("left 1 right 2", said)

    def verdict(self, *names, may_be_empty=False, **more):
        runner, _ = self.run_all(*names, **more)
        code = run_tests.verdict(runner, 0, may_be_empty)
        return run_tests.VERDICT[code], [(key[2], why) for key, why in runner.missing]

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
        self.assertIn("--fault", run_tests.elsewhere(why))
        for required in ("NOT_RUN: not root", "NOT_RUN: LAYERFS_TEST_POSTGRES_URL is unset"):
            self.assertIsNone(run_tests.elsewhere(required))
        self.assertIsNone(run_tests.elsewhere(why, True))

    def test_a_run_without_a_test_does_not_pass(self):
        self.assertEqual(self.verdict()[0], "INCOMPLETE")
        self.assertEqual(self.verdict("away")[0], "INCOMPLETE")
        self.assertEqual(self.verdict(may_be_empty=True)[0], "PASS")

    def test_a_program_that_does_not_start_leaves_the_run_incomplete(self):
        runner = run_tests.Runner({("p", "b"): (Path("/"), "/no/such/program")}, 1)
        runner.run([("p", "b", "x"), ("p", "b", "y")])
        self.assertEqual((run_tests.verdict(runner, 0), len(runner.missing)), (run_tests.INCOMPLETE, 2))
        self.assertIn("could not start", runner.missing[0][1])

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

    def test_one_switch_reaches_every_test_and_the_steps_left_out_are_counted(self):
        runner, _ = self.run_all("sweeps", "good")
        self.assertEqual((runner.passed, list(runner.not_run.values())), (2, [40]))
        runner, _ = self.run_all("sweeps", "good", all_steps=True)
        self.assertEqual((runner.passed, runner.not_run), (2, {}))

    def test_the_variable_of_one_program_is_refused_not_ignored(self):
        argv = mock.patch.object(sys, "argv", ["run_tests.py", "default"])
        with (
            argv,
            mock.patch.dict("os.environ", {run_tests.test_selection.ALL_STEPS: "1"}),
            self.assertRaisesRegex(SystemExit, "here it is `--all-steps`"),
        ):
            run_tests.options()

    def test_each_worker_has_its_own_database(self):
        with mock.patch.dict("os.environ", LAYERFS_TEST_POSTGRES_URL="host=x dbname=DBNAME"):
            _, said = self.run_all("place", jobs=1)
        self.assertIn("url=host=x dbname=lfs_test_0", said)


class WorkersFromTheMachine(unittest.TestCase):
    def machine(self, cpus=16, free=64, group="", **files):
        """A `/` with `free` GiB available, whose cgroup `group` has `files`."""
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        root = Path(folder.name)
        own = root / "sys/fs/cgroup" / group
        own.mkdir(parents=True)
        (root / "proc/self").mkdir(parents=True)
        (root / "proc/meminfo").write_text(
            f"MemTotal: 99999999 kB\nMemFree: 5 kB\nMemAvailable:   {int(free * 2**20)} kB\n"
        )
        (root / "proc/self/cgroup").write_text(f"0::/{group}\n")
        for name, text in files.items():
            (own / name.replace("_", ".", 1)).write_text(text)
        allowed = mock.patch.object(run_tests.os, "sched_getaffinity", return_value=set(range(cpus)), create=True)
        with allowed:
            return run_tests.workers(root), run_tests.free_memory(root)

    def test_the_cpus_and_the_limit_decide_and_the_line_says_so(self):
        self.assertEqual(self.machine()[0], (12, "up to 12 tests at once: 16 CPUs, limit 12"))
        self.assertEqual(self.machine(cpus=3)[0], (3, "up to 3 tests at once: 3 CPUs, limit 12"))
        self.assertEqual(self.machine(cpu_max="50000 100000\n")[0][0], 1)

    def test_a_container_s_limits_count_and_pages_it_can_give_back_do_not(self):
        gib = 2**30
        files = {
            "memory_max": f"{4 * gib}\n",
            "memory_current": f"{3 * gib}\n",
            "memory_stat": f"anon 5\ninactive_file {gib}\nactive_file {gib}\n",
        }
        (jobs, _), free = self.machine(**files, cpu_max="250000 100000\n")
        self.assertEqual((jobs, free), (2, 3.0))
        self.assertEqual(self.machine(free=1, **files)[1], 1.0, "the machine has less than the limit leaves")
        none = {"memory_max": "max\n", "memory_current": "9\n", "cpu_max": "max 100000\n"}
        self.assertEqual(self.machine(**none), ((12, "up to 12 tests at once: 16 CPUs, limit 12"), 64.0))

    def test_a_limit_of_a_group_around_this_one_counts(self):
        self.assertEqual(self.machine(group="outer", cpu_max="200000 100000\n")[0][0], 2)
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        root = Path(folder.name)
        (root / "sys/fs/cgroup/outer/inner").mkdir(parents=True)
        (root / "sys/fs/cgroup/outer/cpu.max").write_text("100000 100000\n")
        (root / "proc/self").mkdir(parents=True)
        (root / "proc/self/cgroup").write_text("0::/outer/inner\n")
        self.assertEqual(run_tests.cpus(root), 1)

    def test_without_a_linux_kernel_memory_is_not_known_and_holds_nothing_back(self):
        with tempfile.TemporaryDirectory() as root:
            self.assertIsNone(run_tests.free_memory(Path(root)))
            self.assertEqual(run_tests.workers(Path(root))[0], min(12, int(run_tests.cpus(Path(root)))))

    def test_a_new_test_waits_for_memory_but_never_the_only_one(self):
        runner = run_tests.Runner({}, 2)
        room = [0.5]
        taken = []

        def start(seconds):
            thread = threading.Thread(target=lambda: taken.append(runner.place(("p", "b", "fast"))), daemon=True)
            thread.start()
            thread.join(seconds)
            return thread

        with mock.patch.object(run_tests, "free_memory", side_effect=lambda: room[0]):
            start(10)
            self.assertEqual(len(taken), 1, "nothing runs: it starts, however little is free")
            waits = start(0.5)
            self.assertEqual(len(taken), 1)
            room[0] = 1.5
            waits.join(10)
            self.assertEqual(sorted(taken), [0, 1])

    def test_slow_tests_that_can_still_grow_count_as_grown(self):
        runner = run_tests.Runner({}, 12)
        runner.known = {("p", "b", "slow"): 9.0}
        with mock.patch.object(run_tests, "free_memory", return_value=3.2), mock.patch.object(run_tests, "GROWN", 0.5):
            began = time.monotonic()
            for _ in range(4):  # 3.2, less 0.7 for each of three, is 1.1
                runner.place(("p", "b", "slow"))
            self.assertLess(time.monotonic() - began, 0.4)
            runner.place(("p", "b", "slow"))
            self.assertGreaterEqual(time.monotonic() - began, 0.5, "the fifth waits until the first have grown")


class WhoRunsAlone(unittest.TestCase):
    def test_a_test_that_makes_the_kernel_drop_its_cache_runs_alone(self):
        helper = run_tests.ROOT / "engine/crates/layerfs-daemon/tests/support/kernel/reclaim.rs"
        drops = re.compile(r"memory\.reclaim|vm/drop_caches|\bReclaim::own\(")
        found, helpers, tests = set(), set(), set()
        for package, name, root in run_tests.test_selection.test_targets(run_tests.test_selection.metadata()):
            for file, (path, _) in run_tests.test_selection.sources(root).items():
                code = re.sub(r"^\s*//.*", "", file.read_text(), flags=re.MULTILINE)
                tests |= {(package, name, path + test) for test in re.findall(r"\bfn (\w+)\(\)", code)}
                if drops.search(code) and "#[test]" in code:
                    found.add((package, name, path.split("::")[0]) if path else (package, name))
                elif drops.search(code):
                    helpers.add(file)
        self.assertEqual(helpers, {helper}, "look here for the tests that use a new helper too")
        self.assertTrue(found)
        for key in found:
            self.assertTrue(alone((*key, "x")[:3]), f"name {key} in ALONE")
        for key in run_tests.ALONE:
            self.assertTrue(
                key in tests or any(run_tests.test_selection.among(test, {key}) for test in tests), f"no test is {key}"
            )

    def test_the_others_run_beside_each_other_and_an_alone_one_after_them(self):
        order = []
        runner = run_tests.Runner({}, 2)
        keys = [("layerfs-daemon", "kernel", "custody::x"), ("layerfs-project", "acquisition", "custody::x")]
        both = threading.Barrier(2, timeout=10)

        def one(key):
            if key != keys[0]:
                both.wait()
            order.append(key)

        with mock.patch.object(runner, "one", one):
            runner.run([*keys, ("layerfs-api", "store", "threads::thread_limit_x")])
        self.assertEqual(order[-1], keys[0])


class APlace(unittest.TestCase):
    def test_a_test_that_could_not_be_written_down_gives_its_place_back(self):
        runner = run_tests.Runner({("p", "b"): (Path("/"), "/usr/bin/true")}, 2)
        with (
            mock.patch.object(run_tests.tempfile, "TemporaryFile", side_effect=OSError(28, "no space")),
            self.assertRaises(OSError),
        ):
            runner.one(("p", "b", "one"))
        self.assertEqual(sorted(runner.free), [0, 1])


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
        cls.targets = list(run_tests.test_selection.test_targets(run_tests.test_selection.metadata()))

    def main(self, *words, tools=("OK", 0), changed="", also=(), left=None, tests=("good", "install::good")):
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
                mock.patch.object(run_tests.test_selection, "test_targets", lambda meta: targets),
                mock.patch.object(
                    run_tests.test_selection, "not_compiled", lambda meta, names, fault: dict(left or {})
                ),
                mock.patch.object(run_tests, "listed", lambda program, *more: [] if more else list(tests)),
                mock.patch.object(run_tests.test_selection, "BASIC", set()),
                mock.patch.object(run_tests.subprocess, "run", run),
                mock.patch.object(run_tests.os, "geteuid", lambda: 0),
                mock.patch.object(
                    run_tests.Runner, "command", lambda self, key: [str(program), "--exact", key[2].split("::")[-1]]
                ),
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
        self.assertIn("not run: 2 that were not compiled here and need a Mac", said)
        self.assertIn("not run: 1 that were not compiled here and need a fault switch", said)
        code, _, said = self.main("default", left={None: [lost]})
        self.assertEqual(code, "INCOMPLETE")
        self.assertIn("REQUIRED, not run layerfs-api project_init lost (in the source", said)
        self.assertEqual(self.main("default", "--fault", left={None: [switched]})[0], "INCOMPLETE")

    def test_a_mount_test_runs_only_with_mount_and_one_of_both_halves_in_each(self):
        tests = ("good", "install::good", "mounts::bad")
        with mock.patch.object(run_tests.test_selection, "ROOT_TARGETS", [("layerfs-api", "project_init", "mounts")]):
            code, _, said = self.main("default", tests=tests)
            self.assertEqual((code, ": 2 tests of" in said), ("PASS", True))
            self.assertIn("not run: 1 that mount FUSE (--mount)", said)
            code, _, said = self.main("default", "--mount", tests=tests)
        self.assertEqual((code, ": 2 tests of" in said), ("FAIL", True))
        self.assertIn("\n  FAILED layerfs-api project_init mounts::bad", said)
        self.assertIn("not run: 1 that need no mount", said)

    def test_a_required_test_that_did_not_run_is_named(self):
        code, _, said = self.main("default", tests=("good", "skips", "away"))
        self.assertEqual(code, "INCOMPLETE")
        self.assertIn("REQUIRED, not run layerfs-api project_init skips (NOT_RUN: no server)", said)
        self.assertIn("not run: 1 that need a bucket", said)

    def test_all_steps_reaches_the_tests_and_the_verdict(self):
        self.assertIn("not run: 40 steps of long tests", self.main("default", tests=("sweeps",))[2])
        said = self.main("default", "--all-steps", tests=("sweeps",))[2]
        self.assertNotIn("steps of long tests; ", said)
        self.assertIn("\ndefault --all-steps: PASS", said)

    def test_the_faults_run_unless_the_change_is_known_not_to_reach_them(self):
        for changed, builds in (
            ("", 1),
            ("engine/crates/layerfs-store-service/src/lib.rs", 1),
            ("engine/crates/layerfs-vfs/src/lib.rs", 0),
        ):
            self.assertEqual(
                len(self.main("default", "--fault", "--changed", "-", changed=changed)[1]), builds, changed
            )

    def test_main_uses_ensure_disk_tmpdir_only_when_running_tests(self):
        with (
            mock.patch.dict(os.environ, {"TMPDIR": "/custom/tmp"}),
            mock.patch.object(run_tests, "ensure_disk_tmpdir", wraps=run_tests.ensure_disk_tmpdir) as spy,
        ):
            self.assertEqual(self.main("default", "--show")[0], "PASS")
            spy.assert_not_called()
            self.assertEqual(self.main("default")[0], "PASS")
            spy.assert_called_once_with(share_with_other_users=False)


class FaultTier(unittest.TestCase):
    def test_fault_uses_common_runner_and_counts_partial_sweeps(self):
        key = ("pkg", "program", "sweeps")
        with tempfile.TemporaryDirectory() as folder:
            program = Path(folder) / "program"
            program.write_text(PROGRAM.replace("0 failed", "0 failed; 0 ignored;"))
            program.chmod(0o755)
            with (
                mock.patch.object(run_tests.test_selection, "fault_plan", return_value=({key}, {})),
                mock.patch.object(run_tests.test_selection, "FAULT_JS", ()),
                mock.patch.object(run_tests, "build", return_value={key[:2]: (folder, str(program))}) as build,
                mock.patch("sys.argv", ["run_tests.py", "fault", "--jobs=1"]) as words,
                contextlib.redirect_stdout(io.StringIO()) as said,
            ):
                words.append("--show")
                self.assertEqual(run_tests.main(), 0)
                build.assert_not_called()
                words.pop()
                self.assertEqual(run_tests.main(), 2)
                self.assertIn("40 sweep steps left out", said.getvalue())
                words.append("--all-steps")
                self.assertEqual(run_tests.main(), 0)
                build.side_effect = FileNotFoundError("cargo")
                self.assertEqual(run_tests.main(), 2)
                build.side_effect = subprocess.CalledProcessError(1, ["cargo"])
                self.assertEqual(run_tests.main(), 1)

    def test_noisy_status_and_self_skips(self):
        runner = run_tests.Runner({}, 1, strict=True)
        key = ("p", "b", "x")
        runner.programs[key[:2]] = (Path("/"), "")
        ok = "test x ... %s\nok\ntest result: ok. 1 passed; 0 failed; 0 ignored;"

        def run(output):
            with mock.patch.object(runner, "command", return_value=["printf", "%b", output]):
                runner.one(key)

        for text in ("STEPS x: all 3", "metric=NOT_RUN", "skipped: 0", '{"status":"NOT_RUN"}', "NOT_RUN=1"):
            run(ok % text)
        self.assertEqual(runner.passed, 5)
        for marker in ("NOT_RUN: missing", "SKIPPED no server", "NOT RUN: absent", "skipped: no", "foo: SKIPPED x"):
            run(ok % marker)
        self.assertEqual(len(runner.missing), 5)
        self.assertEqual(run_tests.verdict(runner, 0), 2)
        with contextlib.redirect_stdout(io.StringIO()):
            for field in ("1 passed", "0 ignored", "test x ..."):
                run((ok % "").replace(field, "wrong"))
        self.assertEqual(len(runner.failed), 3)
        self.assertEqual(run_tests.verdict(runner, 0), 1)

    def test_tap_directives_and_failure_precedence(self):
        runner = run_tests.Runner({}, 1, strict=True)
        key = ("node", "example", "suite")
        runner.tap(
            key,
            0,
            "    ok 1 - nested # skip no\nok 2 - title # hash # SKIP missing\n"
            "not ok 3 - later # TODO pending\nok 4 - tag # SKIP_FOO\nok 5 - parent\n",
        )
        self.assertEqual((runner.passed, len(runner.missing), len(runner.failed)), (2, 3, 0))
        self.assertEqual(run_tests.verdict(runner, 0), 2)
        with contextlib.redirect_stdout(io.StringIO()):
            runner.tap(key, 1, "not ok 1 - failed")
            runner.tap(key, 0, "")
            runner.tap(key, 1, "ok 1 - ok")
        self.assertEqual(len(runner.failed), 3)

    def test_mount_and_missing_node(self):
        with (
            mock.patch("sys.argv", ["run_tests.py", "fault", "--mount"]),
            mock.patch.dict(os.environ, {}, clear=True),
            mock.patch.object(run_tests, "build") as build,
            contextlib.redirect_stdout(io.StringIO()) as said,
        ):
            self.assertEqual(run_tests.main(), 2)
            self.assertIn("isolated", said.getvalue())
            build.assert_not_called()
        with (
            mock.patch("sys.argv", ["run_tests.py", "fault"]),
            mock.patch.object(run_tests.test_selection, "fault_plan", return_value=(set(), {})),
            mock.patch.object(run_tests.shutil, "which", return_value=None),
            contextlib.redirect_stdout(io.StringIO()) as said,
        ):
            self.assertEqual(run_tests.main(), 2)
            self.assertIn("4 required tests not run", said.getvalue())
        key = next(iter(run_tests.test_selection.FAULT_HOST_MOUNT))
        runner = run_tests.Runner({key[:2]: ("/", "/exe")}, 1, mount=True)
        self.assertIn(run_tests.OWN_MOUNTS, runner.command(key))
        self.assertNotIn("--test-threads=1", runner.command(key))
        self.assertIn(run_tests.OWN_MOUNTS, runner.command(("node", run_tests.test_selection.MCP, "suite")))


class NamedInTheRunner(unittest.TestCase):
    def test_what_changes_the_firewall_runs_alone_and_one_test_mounts_its_own_control_files(self):
        found = set()
        for package, name, root in run_tests.test_selection.test_targets(run_tests.test_selection.metadata()):
            for file, (path, _) in run_tests.test_selection.sources(root).items():
                text = run_tests.test_selection.text_of(file)
                tests = [path + test for _, test in run_tests.test_selection.tests_of(text)]
                found |= {
                    (package, name, test)
                    for test in tests
                    if alone((package, name, test)) or test == run_tests.MOUNTS_IT_ITSELF
                }
                if "LAYERFS_TEST_NETWORK_ALONE" in text:
                    self.assertTrue(any(alone((package, name, test)) for test in tests), file)
        (own,) = [key for key in found if key[2] == run_tests.MOUNTS_IT_ITSELF]
        self.assertTrue(any(key[2].endswith("refuses_the_start") for key in found))
        runner = run_tests.Runner({own[:2]: ("/", "/program")}, 1, mount=True)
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
        with (
            mock.patch.object(run_tests.subprocess, "run", return_value=built) as cargo,
            mock.patch.object(run_tests.test_selection, "metadata", return_value=meta),
        ):
            found = run_tests.build([("a", "store")])
        self.assertEqual(found, {("a", "store"): (Path("/w/a"), "/t/a")})
        self.assertIn("--test=store", cargo.call_args[0][0])
        self.assertIn("--workspace", cargo.call_args[0][0])
        self.assertNotIn("--features", cargo.call_args[0][0])

    def test_the_fault_switches_are_built_apart(self):
        built = subprocess.CompletedProcess([], 0, stdout="")
        with (
            mock.patch.object(run_tests.subprocess, "run", return_value=built) as cargo,
            mock.patch.object(run_tests.test_selection, "metadata", return_value={"packages": []}),
            mock.patch.dict("os.environ", CARGO_TARGET_DIR="/t"),
        ):
            run_tests.build([("a", "store")], {"b/y", "a/x"})
        self.assertIn("a/x,b/y", cargo.call_args[0][0])
        self.assertEqual(cargo.call_args[1]["env"]["CARGO_TARGET_DIR"], "/t/fault")


class EnsureDiskTmpdir(unittest.TestCase):
    def setUp(self):
        # The runner may already have a long TMPDIR. Keep the short-path fixture independent of it.
        self.home = Path(self.enterContext(tempfile.TemporaryDirectory(dir="/tmp"))).resolve()
        self.home.chmod(0o711)
        self.enterContext(mock.patch.dict(os.environ, HOME=str(self.home)))
        os.environ.pop("TMPDIR", None)
        self.enterContext(mock.patch.object(sys, "platform", "linux"))
        self.enterContext(mock.patch.object(tempfile, "tempdir", None))
        self.said = self.enterContext(contextlib.redirect_stdout(io.StringIO()))
        self.fs = {"/tmp": "tmpfs", str(self.home): "ext2/ext3"}
        self.run = self.enterContext(mock.patch.object(subprocess, "run", side_effect=self.stat))

    def stat(self, command, **kwargs):
        self.assertEqual(command[:4], ["stat", "-f", "-c", "%T"])
        value = self.fs[command[4]]
        if isinstance(value, Exception):
            raise value
        return subprocess.CompletedProcess(command, int(value is None), stdout=f"{value or ''}\n")

    def unchanged(self, shared=False):
        before = os.environ.get("TMPDIR")
        with run_tests.ensure_disk_tmpdir(shared) as created:
            self.assertIsNone(created)
            self.assertEqual(os.environ.get("TMPDIR"), before)
            self.assertIsNone(tempfile.tempdir)
        self.assertEqual(self.said.getvalue(), "")

    def test_explicit_tmpdir_is_preserved_untouched(self):
        os.environ["TMPDIR"] = "/custom/tmp"
        self.unchanged()
        self.run.assert_not_called()

    def test_non_linux_is_noop(self):
        for platform in ("darwin", "win32"):
            with mock.patch.object(sys, "platform", platform):
                self.unchanged()
        self.run.assert_not_called()

    def test_disk_backed_tmp_is_untouched_and_tempdir_cache_is_not_pinned(self):
        for fs in ("ext2/ext3", "xfs", "btrfs"):
            self.fs["/tmp"] = fs
            self.run.reset_mock()
            self.unchanged()
            self.assertEqual(self.run.call_count, 1)

    def test_tmpfs_or_overlay_with_disk_home_creates_short_tmpdir_and_cleans_readonly(self):
        outside = self.home / "outside"
        outside.write_text("keep")
        outside.chmod(0o444)
        mode = self.home.stat().st_mode
        for tmp, disk in (("tmpfs", "ext2/ext3"), ("overlay", "xfs"), ("overlayfs", "btrfs")):
            self.fs = {"/tmp": tmp, str(self.home): disk}
            with self.subTest(tmp=tmp, disk=disk), contextlib.redirect_stdout(io.StringIO()) as said:
                with run_tests.ensure_disk_tmpdir() as created:
                    path = Path(created)
                    self.assertEqual(path.parent, self.home)
                    self.assertEqual(stat.S_IMODE(path.stat().st_mode), 0o711)
                    self.assertTrue(path.name.startswith(".lt-"))
                    self.assertLess(len(os.fsencode(path)), 108)
                    self.assertEqual(os.environ["TMPDIR"], created)
                    self.assertEqual(tempfile.tempdir, created)
                    for permissions in (0o555, 0o444, 0):
                        sub = path / str(permissions) / "sub"
                        sub.mkdir(parents=True)
                        (sub / "leaf").write_text("x")
                        (sub / "leaf").chmod(0o444)
                        (sub / "link").symlink_to(outside)
                        sub.chmod(permissions)
                        sub.parent.chmod(permissions)
                    path.chmod(0o555)
                self.assertFalse(path.exists())
                self.assertNotIn("TMPDIR", os.environ)
                self.assertIsNone(tempfile.tempdir)
                self.assertEqual(self.home.stat().st_mode, mode)
                self.assertEqual(stat.S_IMODE(outside.stat().st_mode), 0o444)
                self.assertEqual(outside.read_text(), "keep")
                (line,) = said.getvalue().splitlines()
                self.assertIn(created, line)
                self.assertIn("ext4" if disk == "ext2/ext3" else disk, line)
                self.assertIn(tmp, line)

    def test_long_home_uses_short_symlink_wrapper_and_cleans_both(self):
        home = self.home / ("h" * 55)
        home.mkdir()
        home.chmod(0o711)
        os.environ["HOME"] = str(home)
        self.fs[str(home)] = "ext2/ext3"
        with run_tests.ensure_disk_tmpdir() as created:
            link = Path(created)
            self.assertTrue(link.is_symlink())
            self.assertEqual(stat.S_IMODE(link.parent.stat().st_mode), 0o711)
            target = link.readlink()
            self.assertEqual(target.parent, home)
            self.assertLess(len(os.fsencode(link)), len(os.fsencode(target)))
            self.assertLessEqual(len(os.fsencode(link)), 48)
        self.assertFalse(link.is_symlink())
        self.assertFalse(link.parent.exists())
        self.assertFalse(target.exists())

    def test_failed_wrapper_leaves_socket_headroom_and_cleans_both_directories(self):
        home = self.home / ("h" * 48)
        home.mkdir()
        home.chmod(0o711)
        os.environ["HOME"] = str(home)
        self.fs[str(home)] = "ext4"
        with mock.patch.object(os, "symlink", side_effect=PermissionError()) as link:
            self.unchanged()
        target, alias = link.call_args.args
        self.assertTrue(48 < len(os.fsencode(target)) < 108)
        self.assertFalse(Path(target).exists())
        self.assertFalse(Path(alias).parent.exists())

    def test_share_with_other_users_skips_private_home_and_shares_traversable_home(self):
        self.home.chmod(0o700)
        self.unchanged()
        self.unchanged(shared=True)
        self.assertEqual(stat.S_IMODE(self.home.stat().st_mode), 0o700)
        self.home.chmod(0o711)
        with run_tests.ensure_disk_tmpdir(True) as created:
            self.assertEqual(stat.S_IMODE(Path(created).stat().st_mode), 0o1777)

    def test_empty_tmpdir_relative_home_and_signals_are_restored_even_on_exception(self):
        os.environ.update(TMPDIR="", HOME=os.path.relpath(self.home))
        previous = signal.getsignal(signal.SIGTERM)
        with self.assertRaisesRegex(RuntimeError, "boom"), run_tests.ensure_disk_tmpdir() as path:
            self.assertTrue(Path(path).is_dir())
            self.assertEqual(os.environ["TMPDIR"], path)
            self.assertNotEqual(signal.getsignal(signal.SIGTERM), previous)
            raise RuntimeError("boom")
        self.assertFalse(Path(path).exists())
        self.assertEqual(os.environ["TMPDIR"], "")
        self.assertEqual(signal.getsignal(signal.SIGTERM), previous)

    def test_python_temp_overrides_do_not_change_rust_default(self):
        for key in ("TMP", "TEMP"):
            with (
                mock.patch.dict(os.environ, {key: str(self.home)}),
                mock.patch.object(tempfile, "tempdir", str(self.home)),
            ):
                with run_tests.ensure_disk_tmpdir() as created:
                    self.assertEqual(Path(created).parent, self.home)
                    self.assertEqual(os.environ["TMPDIR"], created)
                self.assertEqual(tempfile.tempdir, str(self.home))
                self.assertFalse(Path(created).exists())

    def test_unavailable_or_unsupported_filesystems_are_noop(self):
        for error in (FileNotFoundError(), subprocess.TimeoutExpired(["stat"], 5), "", None):
            self.fs["/tmp"] = error
            self.unchanged()
        self.fs["/tmp"] = "tmpfs"
        for fs in (None, "tmpfs", "overlayfs", "zfs", "apfs"):
            self.fs[str(self.home)] = fs
            self.unchanged()
        self.fs[str(self.home)] = "ext4"
        with mock.patch.object(tempfile, "mkdtemp", side_effect=PermissionError()):
            self.unchanged()
        regular = self.home / "file"
        regular.touch()
        cycle = self.home / "cycle"
        cycle.symlink_to(cycle)
        for home in ("", str(self.home / "missing"), str(regular), str(cycle)):
            os.environ["HOME"] = home
            self.unchanged()
        del os.environ["HOME"]
        self.unchanged()

    def test_rmtree_fd_cleans_unwritable_nested_directories(self):
        root = Path(tempfile.mkdtemp(dir=self.home))
        for permissions in (0o500, 0o444, 0):
            sub = root / f"d{permissions:o}" / "nested"
            sub.mkdir(parents=True)
            (sub / "file").write_text("x")
            (sub / "file").chmod(0o444)
            sub.chmod(permissions)
            sub.parent.chmod(permissions)
        for i in range(60):
            (root / f"sub{i}").mkdir()
        root.chmod(0o500)
        before = len(os.listdir("/proc/self/fd"))
        run_tests._rmtree_fd(str(root))
        after = len(os.listdir("/proc/self/fd"))
        self.assertFalse(root.exists())
        self.assertEqual(before, after)

    def test_rmtree_fd_raises_if_proc_fd_missing(self):
        import errno

        for fail_op in ("chmod", "open"):
            with self.subTest(fail_op=fail_op):
                top = Path(tempfile.mkdtemp(dir=self.home))
                (top / "leaf").write_text("x")
                real_open = os.open
                before_fds = len(os.listdir("/proc/self/fd"))

                def fake_open(path, flags, *args, **kwargs):
                    if path == top.name and (flags & getattr(os, "O_PATH", 0)) == 0:
                        raise PermissionError(errno.EACCES, "denied")
                    if fail_op == "open" and isinstance(path, str) and path.startswith("/proc/self/fd/"):
                        raise FileNotFoundError(errno.ENOENT, "No such file or directory")
                    return real_open(path, flags, *args, **kwargs)

                try:
                    if fail_op == "chmod":
                        with (
                            mock.patch.object(os, "open", side_effect=fake_open),
                            mock.patch.object(
                                os,
                                "chmod",
                                side_effect=FileNotFoundError(errno.ENOENT, "No such file or directory"),
                            ),
                            self.assertRaises(FileNotFoundError),
                        ):
                            run_tests._rmtree_fd(str(top))
                    else:
                        with (
                            mock.patch.object(os, "open", side_effect=fake_open),
                            self.assertRaises(FileNotFoundError),
                        ):
                            run_tests._rmtree_fd(str(top))
                    self.assertTrue(top.exists())
                    self.assertEqual(len(os.listdir("/proc/self/fd")), before_fds)
                finally:
                    run_tests._rmtree_fd(str(top))
                self.assertFalse(top.exists())

    def test_long_home_skips_non_traversable_tmp_realpath(self):
        home = self.home / ("h" * 55)
        home.mkdir()
        home.chmod(0o711)
        os.environ["HOME"] = str(home)
        self.fs[str(home)] = "ext4"
        private_tmp = self.home / "private_tmp"
        private_tmp.mkdir()
        private_tmp.chmod(0o700)
        long_tmp = self.home / ("l" * (run_tests.MAX_TMPDIR_BYTES + 1))
        long_tmp.mkdir()
        long_tmp.chmod(0o711)
        real = os.path.realpath

        for mode, target in (("private", str(private_tmp)), ("long", str(long_tmp)), ("missing", None)):
            with self.subTest(mode=mode):
                def fake_realpath(path, strict=False, _target=target):
                    if str(path) == "/tmp":
                        if _target is None:
                            raise FileNotFoundError("missing /tmp")
                        return _target
                    return real(path, strict=strict)

                with mock.patch.object(os.path, "realpath", side_effect=fake_realpath):
                    self.unchanged()
                self.assertEqual(list(home.iterdir()), [])


if __name__ == "__main__":
    unittest.main()
