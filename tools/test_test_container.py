"""tools/test_container.py without Docker: what it sends, the commands it gives, its answer."""

import io
import json
import os
import signal
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import test_container as container  # noqa: E402

OLD = 1_000_000_000


class Tree(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.here, self.there = Path(folder.name, "here"), Path(folder.name, "there")
        self.here.mkdir()
        self.there.mkdir()

    def write(self, name, text, mode=0o644):
        path = self.here / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)
        path.chmod(mode)

    def sent(self):
        held = io.BytesIO()
        with mock.patch("builtins.print"):
            container.send(self.here, held)
        held.seek(0)
        return container.take(held, self.there)

    def test_only_a_changed_file_gets_a_new_time(self):
        self.write("a.rs", "one")
        self.write("deep/b.rs", "two")
        self.assertEqual(self.sent(), 2)
        for name in ("a.rs", "deep/b.rs"):
            os.utime(self.there / name, (OLD, OLD))
        self.write("deep/b.rs", "new")
        os.utime(self.here / "deep/b.rs", (OLD - 9, OLD - 9))  # older than the build, as after a merge
        os.utime(self.here / "a.rs")
        self.assertEqual(self.sent(), 1)
        self.assertEqual((self.there / "a.rs").stat().st_mtime, OLD)
        self.assertGreater((self.there / "deep/b.rs").stat().st_mtime, OLD)
        self.assertEqual((self.there / "deep/b.rs").read_text(), "new")

    def test_sync_only_updates_permissions_when_the_mode_changes(self):
        self.write("script", "same")
        self.sent()
        with mock.patch.object(Path, "chmod") as chmod:
            self.sent()
            chmod.assert_not_called()
        (self.here / "script").chmod(0o755)
        self.assertEqual(self.sent(), 0)
        self.assertEqual((self.there / "script").stat().st_mode & 0o777, 0o755)

    def test_what_is_gone_goes_and_links_and_modes_arrive(self):
        self.write("gone/x", "x")
        self.write("run.sh", "#!/bin/sh\n", 0o755)
        os.link(self.here / "run.sh", self.here / "same.sh")
        (self.here / "link").symlink_to("run.sh")
        self.sent()
        (self.here / "gone/x").unlink()
        self.write("target/debug/big", "build output")
        self.sent()
        self.assertEqual(sorted(path.name for path in self.there.iterdir()), ["link", "run.sh", "same.sh"])
        self.assertEqual(os.readlink(self.there / "link"), "run.sh")
        self.assertEqual((self.there / "same.sh").read_text(), "#!/bin/sh\n")
        self.assertEqual((self.there / "run.sh").stat().st_mode & 0o777, 0o755)

    def test_a_folder_that_a_link_replaces_is_sent_once(self):
        self.write("d/x", "old")
        self.write("other/x", "new")
        git = ["git", "-C", str(self.here)]
        container.subprocess.run([*git, "init", "-q"], check=True)
        container.subprocess.run([*git, "add", "-A"], check=True)
        self.sent()
        (self.here / "d/x").unlink()
        (self.here / "d").rmdir()
        (self.here / "d").symlink_to("other")
        self.sent()
        self.assertEqual(os.readlink(self.there / "d"), "other")
        self.assertEqual((self.there / "other/x").read_text(), "new")

    def test_a_path_that_changes_its_kind_arrives_whole(self):
        def file():
            self.write("a", "file")

        def folder():
            self.write("a/deep/x", "in the folder")

        def link():
            self.write("other/y", "behind the link")
            (self.here / "a").symlink_to("other")

        for one in (file, folder, link):
            for two in (file, folder, link):
                for make in (one, two):
                    for path in sorted(self.here.rglob("*"), reverse=True):
                        path.rmdir() if path.is_dir() and not path.is_symlink() else path.unlink()
                    make()
                    self.sent()
                    look = [
                        {str(path.relative_to(root)): os.readlink(path) if path.is_symlink() else path.is_file() and path.read_text() for path in root.rglob("*")}
                        for root in (self.here, self.there)
                    ]
                    self.assertEqual(*look, f"{one.__name__} to {two.__name__}")


class Commands(unittest.TestCase):
    label = "one"

    def given(self, call, code=0):
        """The docker commands that `call` gives, each as one line."""
        lines, self.apart = [], []

        def run(words, **more):
            lines.append(" ".join(words))
            self.apart.append(more.get("start_new_session", False))
            answers = {"/proc/meminfo": "MemAvailable: 9 kB\n", "volume": self.label, "ps": "c1 c2", "ls": "n1"}
            said = next((answers[word] for word in words if word in answers), "172.0.0.9\n")
            return mock.Mock(returncode=code if "tools/run_tests.py" in words else 0, stdout=said)

        with mock.patch.object(container.subprocess, "run", run), mock.patch.dict(os.environ, LAYERFS_TEST_TURN="3"):
            answer = call()
        return lines, answer

    def test_the_test_container_reaps_and_keeps_its_build_on_a_volume(self):
        lines, url = self.given(lambda: container.start("one"))
        started = next(line for line in lines if " --privileged " in line)
        self.assertIn(" --init ", started)
        self.assertIn(" -v one-work:/work ", started)
        self.assertTrue(any("-uid 0 -exec chown" in line for line in lines), "what a stopped run left as root")
        self.assertEqual(url, "host=172.0.0.9 port=5432 user=postgres dbname=DBNAME sslmode=disable")
        for line in lines:
            if line.startswith(("docker run", "docker network create")):
                self.assertIn(" --label layerfs.test-container=one ", line)

    def test_benchmark_shares_the_cpu_pair_and_splits_memory(self):
        lines, _ = self.given(lambda: container.start("one", "2,4"))
        starts = [line for line in lines if line.startswith("docker run ")]
        self.assertEqual(len(starts), 2)
        for line in starts:
            memory = "3g" if "--init" in line else "1g"
            self.assertIn(f"--cpuset-cpus 2,4 --memory {memory} --memory-swap {memory}", line)

    def test_it_removes_only_what_carries_its_label(self):
        lines, _ = self.given(lambda: container.remove("one"))
        mine = "--filter label=layerfs.test-container=one"
        self.assertEqual(
            lines, [f"docker ps -aq {mine}", "docker rm -f -v c1 c2", f"docker network ls -q {mine}", "docker network rm n1"]
        )
        self.assertTrue(all(self.apart), "a second Ctrl-C stops the removal")

    def test_a_volume_of_another_is_refused(self):
        self.label = ""
        with self.assertRaisesRegex(SystemExit, "not one that this command made"):
            self.given(lambda: container.start("one"))

    def test_benchmark_defaults_to_one_compiler_under_the_memory_limit(self):
        with mock.patch.dict(os.environ, CARGO_BUILD_JOBS=""), mock.patch.object(container, "build_jobs") as estimate:
            lines, _ = self.given(lambda: container.half("one", "dbname=DBNAME", "default", 2, False, None, benchmark=True))
            estimate.assert_not_called()
            self.assertIn("CARGO_BUILD_JOBS=1 ", lines[-1])

    def test_the_build_takes_the_jobs_that_the_memory_holds(self):
        with mock.patch.object(container.os, "cpu_count", return_value=14):
            for free, jobs in ((900_000, 1), (6_100_000, 3), (64_000_000, 14)):
                self.assertEqual(container.build_jobs(f"MemTotal: 1 kB\nMemAvailable:   {free} kB\n"), jobs)

    def test_a_half_has_its_user_new_databases_and_its_answer(self):
        for mount, user, code in ((False, "1000:1000", 0), (True, "0:0", 1)):
            args = ("one", "host=x dbname=DBNAME", "quick", 2, mount, "a.rs")
            lines, answer = self.given(lambda args=args: container.half(*args), code)
            ran = next(line for line in lines if "tools/run_tests.py" in line)
            self.assertIn(f"-u {user} ", ran)
            self.assertIn("LAYERFS_TEST_TURN=3 ", ran)
            self.assertTrue(ran.endswith("quick --jobs 2" + (" --mount" if mount else "") + " --changed -"), ran)
            self.assertIn(" psql ", lines[0])
            self.assertIn("dbname=mount_DBNAME" if mount else "dbname=DBNAME", ran)
            self.assertEqual(answer, code)

    def test_shared_phases_export_separate_reports_and_use_one_plan(self):
        for mount, report in ((False, "ordinary.tsv"), (True, "mount.tsv")):
            args = ("one", "dbname=DBNAME", "default", 2, mount, None, True, Path("/reports"))
            lines, code = self.given(lambda args=args: container.half(*args))
            self.assertEqual(code, 0)
            self.assertIn("--mount-plan /tmp/layerfs-mount.json", lines[-2])
            self.assertIn(f"--record /tmp/{report}", lines[-2])
            self.assertEqual(lines[-1], f"docker cp one:/tmp/{report} /reports/{report}")

    def test_worker_count_sets_both_database_count_and_parallelism(self):
        for cpus, requested, jobs in ((1, None, 1), (2, None, 2), (32, None, 8), (4, 3, 3)):
            with (
                mock.patch.object(container, "sql") as sql,
                mock.patch.object(container, "said", return_value=str(cpus)),
                mock.patch.dict(os.environ, CARGO_BUILD_JOBS="1"),
            ):
                for mount, prefix in ((False, ""), (True, "mount_")):
                    args = ("one", "dbname=DBNAME", "default", requested, mount, None)
                    lines, code = self.given(lambda args=args: container.half(*args))
                    self.assertEqual(code, 0)
                    self.assertIn(f"--jobs {jobs}", lines[-1])
                    self.assertIn(f"dbname={prefix}DBNAME", lines[-1])
                    expected = [f"create database {prefix}lfs_test_{n};" for n in range(jobs)]
                    sql.assert_called_with("one", "postgres", expected)

    def test_postgres_failures_are_incomplete_before_any_runner_starts(self):
        with mock.patch.object(container, "database", side_effect=TimeoutError()), mock.patch("sys.stderr"):
            with self.assertRaises(SystemExit) as error:
                self.given(lambda: container.start("one"))
            self.assertEqual(error.exception.code, 2)
        failure = container.subprocess.CalledProcessError(1, ["psql"])
        with mock.patch.object(container, "sql", side_effect=failure), mock.patch("sys.stderr"):
            lines, code = self.given(lambda: container.half("one", "dbname=DBNAME", "default", 2, False, None))
        self.assertEqual((lines, code), ([], 2))


class Main(unittest.TestCase):
    def ran(self, *given, codes=(0, 0), fails=None):
        """What `main` calls, in order, and its answer."""
        calls, left = [], list(codes)

        def call(what, answer=None):
            def called(*words):
                calls.append((what, *words))
                if what == fails:
                    raise SystemExit(what)
                return left.pop(0) if what == "half" else answer

            return called

        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        for stop in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP):
            self.addCleanup(signal.signal, stop, signal.getsignal(stop))
        fakes = {"start": "url", "fill": None, "half": None, "remove": None, "locked": os.open(folder.name, os.O_RDONLY)}
        with mock.patch.object(container, "worker_sessions", return_value={"lfs_test_0": 12}), mock.patch.multiple(container, **{name: call(name, answer) for name, answer in fakes.items()}):
            with mock.patch("builtins.print") as said, mock.patch.dict(os.environ, LAYERFS_TEST_TURN="3"):
                try:
                    answer = container.main([*given])
                except SystemExit as stopped:
                    answer = stopped.code
        self.said = "\n".join(str(line.args[0]) for line in said.call_args_list if line.args)
        return calls, answer

    def test_benchmark_records_the_cpu_pair_and_fixes_the_worker_count(self):
        with tempfile.TemporaryDirectory() as tmp:
            folder = Path(tmp) / "run"
            calls, code = self.ran("default", "--benchmark-cpus", "0,1", "--record-dir", str(folder))
            self.assertEqual(code, 0)
            self.assertIn(("start", "layerfs-test", "0,1"), calls)
            summary = json.loads((folder / "run.json").read_text())
            self.assertEqual(summary["benchmark_cpus"], "0,1")
            self.assertEqual(summary["jobs_requested"], 2)
        for args in (["0,0"], ["0,01,2"], ["1,01"], ["0,1", "--jobs", "3"]):
            with self.subTest(args=args), mock.patch("sys.stderr"):
                self.assertEqual(self.ran("default", "--benchmark-cpus", *args), ([], 2))

    def test_worker_sessions_use_a_separate_database(self):
        with mock.patch.object(container, "said", return_value="lfs_test_0|24\nmount_lfs_test_1|7") as said:
            self.assertEqual(container.worker_sessions("one"), {"lfs_test_0": 24, "mount_lfs_test_1": 7})
            self.assertEqual(said.call_args.args[1], "one-pg")
            self.assertIn(("-d", "postgres"), list(zip(said.call_args.args, said.call_args.args[1:])))

    def test_records_distinguish_incomplete_and_successful_phases(self):
        with tempfile.TemporaryDirectory() as tmp:
            folder = Path(tmp) / "new"
            _, code = self.ran("default", "--record-dir", str(folder), codes=(0, 2))
            self.assertEqual(code, 2)
            summary = json.loads((folder / "run.json").read_text())
            self.assertEqual(summary["postgres_sessions"], {"lfs_test_0": 12})
            self.assertEqual(summary["turn"], "3")
            self.assertEqual(summary["exit_codes"], {"ordinary": 0, "mount": 2})

    def test_both_halves_run_and_everything_is_removed(self):
        halves = [("half", "layerfs-test", "url", "default", 2, mount, None, True, None, False) for mount in (False, True)]
        calls, answer = self.ran("default", "--jobs", "2")
        name = "layerfs-test"
        self.assertEqual(calls, [("locked", name), ("start", name, None), ("fill", name), *halves, ("remove", name)])
        self.assertEqual(answer, 0)
        self.assertIn("LAYERFS_TEST_TURN=3", self.said)

    def test_incomplete_coverage_survives_both_halves_and_failures_take_precedence(self):
        for codes, result in (((0, 2), 2), ((2, 0), 2), ((2, 2), 2), ((1, 2), 1), ((2, 1), 1)):
            calls, answer = self.ran("default", codes=codes)
            self.assertEqual(answer, result)
            self.assertIn("INCOMPLETE", self.said)
            self.assertEqual(calls[-1], ("remove", "layerfs-test"))

    def test_one_failed_half_fails_the_run(self):
        for codes in ((1, 0), (0, 1)):
            calls, answer = self.ran("default", codes=codes)
            self.assertEqual(answer, 1)
            self.assertIn("FAILED", self.said)
            self.assertEqual(calls[-1], ("remove", "layerfs-test"))

    def test_a_run_that_ends_early_removes_too_and_passes_nothing(self):
        for step in ("start", "fill", "half"):
            calls, answer = self.ran("default", fails=step)
            self.assertEqual((calls[-1][0], answer), ("remove", step))
            self.assertNotIn("passed", self.said)

    def test_a_name_is_always_one_of_its_own(self):
        calls, _ = self.ran("default", "--mount", "--name", "lab")
        self.assertEqual({call[1] for call in calls}, {"layerfs-test_lab"})
        self.assertEqual(sum(call[0] == "half" for call in calls), 1)
        for wrong in (["--name", "a_b"], ["--name", "a b"], ["--show"], ["--record", "x"], ["--jobs", "65"]):
            with mock.patch("sys.stderr"):
                self.assertEqual(self.ran("default", *wrong), ([], 2))

    def test_a_name_runs_once_at_a_time(self):
        name = f"layerfs-test_unit-{os.getpid()}"
        self.addCleanup(Path(f"/tmp/{name}.lock").unlink)
        held = container.locked(name)
        self.addCleanup(os.close, held)
        with self.assertRaisesRegex(SystemExit, "going on"):
            container.locked(name)


if __name__ == "__main__":
    unittest.main()
