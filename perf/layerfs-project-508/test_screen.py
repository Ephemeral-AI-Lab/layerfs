"""Deterministic checks, without timing a product build."""

from contextlib import redirect_stdout
import hashlib
from io import StringIO
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

import screen


class TailTests(unittest.TestCase):
    def test_worker_major_first_waves_and_nearest_rank(self):
        times = [t for i in range(16) for t in [100 + i] + [5] * 639]
        self.assertEqual(screen.tail_metrics(times), [5, 5, 5, 110, 5, 6, 6, 107, 115, 5])
        with self.assertRaises(ValueError):
            screen.tail_metrics(times[:-1])

    def test_ties_and_late_outliers(self):
        times = ([5] * 632 + [100] * 8) * 16
        self.assertEqual(screen.tail_metrics(times), [5, 5, 100, 5, 5, 16, 512, 5, 5, 100])

    def test_digest_streams_exact_bytes(self):
        with tempfile.TemporaryDirectory() as tmp:
            probe = Path(tmp) / "probe"
            for data in (b"", bytes(range(256)) * 2048 + b"suffix"):
                probe.write_bytes(data)
                with patch.object(Path, "read_bytes", side_effect=AssertionError):
                    self.assertEqual(screen.digest(probe), hashlib.sha256(data).hexdigest())

    def test_pairs_always_divide_b_by_a(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp)
            probe = Path(__file__)
            def result(x):
                return f"root {500*x} {40*x} 30 6 269 1099028 " + f"{5*x} " * 10240

            rows = [result(v) for v in [1, 2, 3, 1, 2, 1] * 2]
            with patch("screen.os.sched_setaffinity"), patch(
                "screen.os.sched_getaffinity", return_value=set(range(16))
            ), patch("screen.subprocess.check_output", side_effect=rows), redirect_stdout(StringIO()) as out:
                screen.screen(probe, probe, path / "data", tail=True, pairs=True)
            self.assertEqual(out.getvalue().splitlines()[-4:], [
                "AB 100000 16 1 AB 2.0000 2.0000 2.0000",
                "AB 100000 16 2 BA 3.0000 3.0000 3.0000",
                "AB 100000 16 3 AB 0.5000 0.5000 0.5000",
                "AB 100000 16 2.0000 2.0000 2.0000",
            ])

    def test_original_and_focused_protocols(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp)
            probe = Path(__file__)
            for tail, samples, calls in [(False, "5 6 7", 108), (True, "5 " * 10240, 12)]:
                output = path / str(tail)
                raw = "root 500 40 30 6 269 1099028 " + samples
                with patch("screen.os.sched_setaffinity"), patch(
                    "screen.os.sched_getaffinity", return_value=set(range(16))
                ), patch("screen.subprocess.check_output", return_value=raw) as run, redirect_stdout(StringIO()):
                    screen.screen(probe, probe, output, tail)
                self.assertEqual(run.call_count, calls)
                self.assertEqual(len(output.read_text().splitlines()), calls + 3)
                if tail:
                    self.assertEqual(run.call_args.args[0][1:], ["100000", "16", "640"])
                    self.assertEqual((path / "True.AB.3.B").read_text(), raw)
                else:
                    self.assertEqual(run.call_args.args[0][1:], ["100000", "16"])
