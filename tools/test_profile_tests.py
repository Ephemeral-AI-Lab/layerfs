import contextlib
import io
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from testing import profile_tests  # noqa: E402


class TimingInventory(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.before = Path(folder.name) / "before.tsv"
        self.after = Path(folder.name) / "after.tsv"
        self.before.write_text("# seconds\np\tb\tone\t1.0\np\tb\ttwo\t1.5\nq\tb\tone\t2.0\n")

    def report(self, *args):
        with contextlib.redirect_stdout(io.StringIO()) as output:
            code = profile_tests.main([str(self.before), *args])
        return code, output.getvalue()

    def test_groups_by_package_and_program_before_limiting(self):
        code, text = self.report("--top", "1")
        self.assertEqual(code, 0)
        self.assertIn("3 cases, 4.500s", text)
        self.assertIn("2.500s  p/b", text)
        self.assertIn("2.000s  q/b/one", text)
        self.assertNotIn("p/b/two", text)

    def test_changed_ids_fail_and_do_not_distort_delta(self):
        self.after.write_text("p\tb\tone\t0.2\np\tb\ttwo\t1.8\nq\tb\tnew\t99\n")
        code, text = self.report(str(self.after), "--top", "1")
        self.assertEqual(code, 1)
        self.assertIn("missing  q/b/one", text)
        self.assertIn("added  q/b/new", text)
        self.assertIn("2 matched, 2 changed, -0.500s", text)
        self.assertIn("-0.800s  p/b/one", text)
        self.assertNotIn("p/b/two", text)

    def test_duration_change_alone_does_not_fail(self):
        self.after.write_text(self.before.read_text().replace("1.5", "2.0"))
        code, text = self.report(str(self.after))
        self.assertEqual(code, 0)
        self.assertIn("+0.500s  p/b/two", text)

    def test_rejects_duplicates_and_invalid_records(self):
        row = "p\tb\tone\t1\n"
        for data in ("", row * 2, "malformed", "p\tb\tone\tNaN", "p\tb\tone\t-1"):
            self.before.write_text(data)
            with self.subTest(data=data), self.assertRaises(ValueError):
                profile_tests.read(self.before)
