import contextlib
import fcntl
import io
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import daily_test

PASS = "print('default --all-steps: PASS')"
FAIL = "print('  FAILED store it_reads\\ndefault --all-steps: FAIL'); sys.exit(1)"


class Daily(unittest.TestCase):
    def setUp(self):
        folder = Path(self.enterContext(tempfile.TemporaryDirectory())).resolve()
        self.upstream, self.folder = folder / "upstream", folder / "daily"
        (self.upstream / "tools").mkdir(parents=True)
        self.git("init", "-q", "-b", "main")
        self.enterContext(mock.patch.object(daily_test, "URL", str(self.upstream)))

    def git(self, *words):
        words = ["git", "-C", str(self.upstream), "-c", "user.name=t", "-c", "user.email=t@t", *words]
        return subprocess.run(words, check=True, capture_output=True, text=True).stdout.strip()

    def merge(self, message, code):
        """A new `main`, where `code` stands in for the tests."""
        fake = f"import sys\nprint('ran', *sys.argv[1:], flush=True)\n{code}\n"
        (self.upstream / "tools/test_container.py").write_text(fake)
        self.git("add", ".")
        self.git("commit", "-q", "--allow-empty", "-m", message)
        return self.git("rev-parse", "HEAD")

    def daily(self):
        with contextlib.redirect_stdout(io.StringIO()) as said:
            return daily_test.main(self.folder), said.getvalue()

    def results(self):
        return [json.loads(line) for line in (self.folder / "results.jsonl").read_text().splitlines()]

    def test_each_new_main_runs_once_and_a_failure_names_the_merges_since_the_last_pass(self):
        self.merge("good one", PASS)
        code, said = self.daily()
        self.assertEqual((code, "ran default --all-steps --name daily\n" in said), (0, True))
        self.assertNotIn("ran", self.daily()[1])
        self.merge("suspect one", FAIL)
        newest = self.merge("suspect two", FAIL)
        code, said = self.daily()
        self.assertEqual((code, "good one" in said), (1, False))
        self.assertRegex(said, r"(?s)since the last pass.*suspect two.*suspect one")
        self.assertEqual([*self.results()[-1].values()][1:], [newest, "FAIL", ["store it_reads"]])
        code, said = self.daily()
        self.assertEqual((code, "ran" in said, len(self.results())), (1, False, 2))

    def test_a_crash_or_a_failed_build_is_not_final_and_the_commit_runs_again(self):
        built = "print('default --all-steps: FAIL'); sys.exit(1)"  # a FAIL that names no test
        for code, ends in (("raise OSError", 2), ("sys.exit(2)", 2), (f"{PASS}; sys.exit(1)", 2), (built, 1)):
            self.merge("ends early", code)
            for _ in range(2):
                ended, said = self.daily()
                self.assertEqual((ended, "ran" in said), (ends, True))
        self.assertEqual([one["verdict"] for one in self.results()], ["INCOMPLETE"] * 6 + ["FAIL"] * 2)

    def test_a_first_clone_that_stopped_half_way_is_replaced(self):
        self.merge("first", PASS)
        with mock.patch.object(Path, "rename", side_effect=KeyboardInterrupt), self.assertRaises(KeyboardInterrupt):
            self.daily()
        (self.folder / "layerfs.half/.git/HEAD").unlink()
        self.assertEqual(self.daily()[0], 0)

    def test_a_line_cut_off_is_no_pass(self):
        commit = self.merge("first", FAIL)
        self.folder.mkdir()
        (self.folder / "results.jsonl").write_text(f'{{"commit": "{commit}", "verdict": "PASS"')
        self.assertIn("no run has passed before", self.daily()[1])
        self.assertIn('"FAIL"', (self.folder / "results.jsonl").read_text().splitlines()[1])

    def test_nothing_runs_beside_another_run_or_in_changed_files(self):
        self.merge("first", PASS)
        self.folder.mkdir()
        with (self.folder / "lock").open("a") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            code, said = self.daily()
        self.assertEqual((code, "a run is going on" in said), (2, True))
        self.git("clone", "-q", str(self.upstream), str(self.folder / "layerfs"))
        (self.folder / "layerfs/mine").touch()
        self.assertIn("somebody changed files", self.daily()[1])

    def test_a_stop_ends_the_tests_too_and_writes_no_result(self):
        ended = self.folder.with_name("ended")
        waits = f"import signal, time\nsignal.signal(15, lambda *_: sys.exit(open({str(ended)!r}, 'w').close()))\n"
        self.merge("waits", waits + "print('waiting', flush=True)\ntime.sleep(60)")
        code = "import sys, pathlib, daily_test as d; d.URL = sys.argv[1]; d.main(pathlib.Path(sys.argv[2]))"
        words = [sys.executable, "-B", "-c", code, str(self.upstream), str(self.folder)]
        with subprocess.Popen(words, cwd=Path(__file__).parent, stdout=subprocess.PIPE, text=True) as run:
            self.assertEqual([run.stdout.readline()[:3], run.stdout.readline()], ["ran", "waiting\n"])
            run.terminate()
            self.assertEqual(run.wait(30), 143)
        self.assertEqual((ended.exists(), (self.folder / "results.jsonl").exists()), (True, False))


if __name__ == "__main__":
    unittest.main()
