"""tools/test_container.py without Docker: what it sends, the commands it gives, its answer."""

import io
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
            answers = {"/proc/meminfo": "MemAvailable: 9 kB\n", "volume": self.label, "ps": "c1 c2"}
            said = next((answers[word] for word in words if word in answers), "172.0.0.9\n")
            return mock.Mock(returncode=code if "tools/run_tests.py" in words else 0, stdout=said)

        with mock.patch.object(container.subprocess, "run", run):
            answer = call()
        return lines, answer

    def test_the_test_container_reaps_and_keeps_its_build_on_a_volume(self):
        lines, url = self.given(lambda: container.start("one"))
        started = next(line for line in lines if " --privileged " in line)
        self.assertIn(" --init ", started)
        self.assertIn(" --cgroupns private ", started)
        self.assertIn(" -v one-work:/work ", started)
        self.assertTrue(any("-uid 0 -exec chown" in line for line in lines), "what a stopped run left as root")
        self.assertEqual(url, "host=172.0.0.9 port=5432 user=postgres dbname=DBNAME sslmode=disable")
        for line in lines:
            if line.startswith("docker run"):
                self.assertNotIn("--network", line)
                self.assertIn(" --label layerfs.test-container=one ", line)

    def test_it_removes_only_what_carries_its_label(self):
        lines, _ = self.given(lambda: container.remove("one"))
        mine = "--filter label=layerfs.test-container=one"
        self.assertEqual(lines, [f"docker ps -aq {mine}", "docker rm -f -v c1 c2"])
        self.assertTrue(all(self.apart), "a second Ctrl-C stops the removal")

    def test_a_volume_of_another_is_refused(self):
        self.label = ""
        with self.assertRaisesRegex(SystemExit, "not one that this command made"):
            self.given(lambda: container.start("one"))

    def test_the_build_takes_the_jobs_that_the_memory_holds(self):
        with mock.patch.object(container.os, "cpu_count", return_value=14):
            for free, jobs in ((900_000, 1), (6_100_000, 3), (64_000_000, 14)):
                self.assertEqual(container.build_jobs(f"MemTotal: 1 kB\nMemAvailable:   {free} kB\n"), jobs)

    def test_a_half_has_its_user_new_databases_and_its_answer(self):
        for mount, user, code in ((False, "1000:1000", 0), (True, "0:0", 1)):
            lines, answer = self.given(lambda mount=mount: container.half("one", "host=x", "quick", 2, mount, "a.rs"), code)
            ran = next(line for line in lines if "tools/run_tests.py" in line)
            self.assertIn(f"-u {user} ", ran)
            self.assertEqual("LAYERFS_TEST_NETWORK_ALONE=1" in ran, mount)
            self.assertTrue(ran.endswith("quick --jobs 2" + (" --mount" if mount else "") + " --changed -"), ran)
            self.assertIn(" psql ", lines[0])
            self.assertEqual(answer, code)
        lines, _ = self.given(lambda: container.half("one", "host=x", "default", None, False, "a.rs", True))
        self.assertTrue(lines[-1].endswith("default --fault --changed -"), lines[-1])
        lines, _ = self.given(lambda: container.half("one", "host=x", "default", None, False, None, all_steps=True))
        self.assertTrue(lines[-1].endswith("default --all-steps"), lines[-1])
        lines, _ = self.given(lambda: container.half("one", "host=x", "default", None, True, "a.rs", True, True))
        self.assertTrue(lines[-1].endswith("default --mount --fault --all-steps --changed -"), lines[-1])


class Main(unittest.TestCase):
    def ran(self, *given, codes=(0, 0, 0, 0), fails=None, changed=(["a.rs"], "git")):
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
        with mock.patch.multiple(container, **{name: call(name, answer) for name, answer in fakes.items()}):
            git = mock.patch("run_tests.changed_files", side_effect=[changed])
            with mock.patch("builtins.print") as said, git:
                try:
                    answer = container.main([*given])
                except SystemExit as stopped:
                    answer = stopped.code
        self.said = "\n".join(str(line.args[0]) for line in said.call_args_list if line.args)
        return calls, answer

    def test_both_halves_run_and_everything_is_removed(self):
        halves = [
            ("half", "layerfs-test", "url", "default", 2, mount, "a.rs" if fault else None, fault, False)
            for fault in (False, True)
            for mount in (False, True)
        ]
        calls, answer = self.ran("default", "--jobs", "2")
        name = "layerfs-test"
        self.assertEqual(calls, [("locked", name), ("start", name), ("fill", name), *halves, ("remove", name)])
        self.assertEqual(answer, 0)

    def test_every_step_is_asked_of_each_part_and_said_with_the_verdict(self):
        calls, _ = self.ran("default", "--all-steps")
        self.assertEqual([call[-1] for call in calls if call[0] == "half"], [True] * 4)
        self.assertTrue(self.said.endswith("\ndefault --all-steps: PASS"), self.said)

    def test_a_turn_is_refused_before_anything_starts(self):
        with mock.patch.dict(os.environ, LAYERFS_TEST_TURN="all"):
            calls, answer = self.ran("default")
        self.assertEqual(calls, [])
        self.assertIn("LAYERFS_TEST_TURN is gone", answer)

    def test_what_changed_is_unknown_so_the_fault_switches_run(self):
        calls, _ = self.ran("default", changed=SystemExit("no git"))
        self.assertEqual([call[6:8] for call in calls if call[0] == "half"], [(None, False)] * 2 + [(None, True)] * 2)

    def test_the_worst_part_is_the_verdict(self):
        for codes, worst, says in (((1, 0, 2, 0), 1, "FAIL"), ((0, 2, 0, 0), 2, "INCOMPLETE"), ((0, 137, 0, 0), 1, "FAIL")):
            calls, answer = self.ran("default", codes=codes)
            self.assertEqual(answer, worst)
            self.assertIn(f"\ndefault: {says}", self.said)
            self.assertEqual(calls[-1], ("remove", "layerfs-test"))

    def test_a_run_that_ends_early_removes_too_and_passes_nothing(self):
        for step in ("start", "fill", "half"):
            calls, answer = self.ran("default", fails=step)
            self.assertEqual((calls[-1][0], answer), ("remove", step))
            self.assertNotIn("PASS", self.said)

    def test_a_name_is_always_one_of_its_own(self):
        calls, _ = self.ran("default", "--mount", "--name", "lab")
        self.assertEqual({call[1] for call in calls}, {"layerfs-test_lab"})
        self.assertEqual([call[5:8] for call in calls if call[0] == "half"], [(True, None, False), (True, "a.rs", True)])
        self.assertIn("\ndefault --mount: PASS", self.said)
        for wrong in (["--name", "a_b"], ["--name", "a b"], ["--show"], ["--record", "x"], ["--jobs", "65"]):
            with mock.patch("sys.stderr"):
                self.assertEqual(self.ran("default", *wrong), ([], 2))

    def test_only_the_container_of_the_tests_needs_no_password(self):
        fakes = {"docker": mock.Mock(), "sql": mock.Mock(), "address": lambda name: f"<{name}>"}
        done = mock.patch.object(container.subprocess, "run", return_value=mock.Mock(returncode=0))
        with done, mock.patch.multiple(container, **fakes):
            self.assertEqual(container.database("t"), "<t-pg>")
        logins = next(call[1]["input"] for call in fakes["docker"].call_args_list if "input" in call[1])
        open_to = {line.split()[3] for line in logins.splitlines() if line.startswith("host") and line.endswith("trust")}
        self.assertEqual(open_to, {"<t>/32"})

    def test_a_name_runs_once_at_a_time(self):
        name = f"layerfs-test_unit-{os.getpid()}"
        self.addCleanup(Path(f"/tmp/{name}.lock").unlink)
        held = container.locked(name)
        self.addCleanup(os.close, held)
        with self.assertRaisesRegex(SystemExit, "going on"):
            container.locked(name)


if __name__ == "__main__":
    unittest.main()
