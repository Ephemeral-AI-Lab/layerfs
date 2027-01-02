"""Regression tests for the Linux benchmark process collector."""

import json
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

import verify_pg


class Collector(unittest.TestCase):
    def collect(self, code, expect_ok=True):
        with tempfile.TemporaryDirectory() as root:
            return verify_pg.run_cli(sys.executable, root, root, ["-c", code], None,
                                     "postgres", "unused", expect_ok=expect_ok)

    def test_fast_child_retains_usage_and_verdict(self):
        sample = self.collect("""print('{"status":"ok"}')""")
        self.assertEqual(sample["parsed"], {"status": "ok"})
        self.assertGreater(sample["peak_rss_mib"], 0)
        self.assertGreater(sample["cpu_ms"], 0)

    def test_matching_errors_cannot_pass_an_intact_run(self):
        for status in ("error", "not_checked"):
            code = f"print({json.dumps({'status': status})!r})"
            with self.assertRaisesRegex(RuntimeError, "unsuccessful"):
                self.collect(code)
            self.assertEqual(self.collect(code, expect_ok=False)["parsed"]["status"], status)

    def test_invalid_output_is_never_parity(self):
        for code in ("pass", "print('{}')", "raise SystemExit(1)"):
            with self.assertRaisesRegex(RuntimeError, "verdict"):
                self.collect(code, expect_ok=False)

    def test_empty_unreadable_or_resident_is_not_cold(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            self.assertFalse(verify_pg.evict_and_verify_cold(root)["verified"])
            (root / "data").write_bytes(b"z" * 4096)
            with patch("os.open", side_effect=PermissionError), self.assertRaises(PermissionError):
                verify_pg.evict_and_verify_cold(root)
            with patch("os.posix_fadvise"):
                self.assertFalse(verify_pg.evict_and_verify_cold(root)["verified"])

    @patch("subprocess.run")
    def test_restart_on_eviction_failure(self, run):
        run.return_value.returncode = 0
        with tempfile.TemporaryDirectory() as tmp:
            for failure in (OSError(), {"verified": False}):
                run.reset_mock()
                with patch.object(verify_pg, "evict_and_verify_cold", side_effect=[failure]):
                    with self.assertRaises((RuntimeError, OSError)):
                        verify_pg.restart_cold("scratch", Path(tmp), "postgres")
                commands = [call.args[0] for call in run.call_args_list]
                self.assertEqual([cmd[1] for cmd in commands], ["exec", "stop", "start", "exec"])
                self.assertIn("pg_isready", commands[-1])

    @patch.object(verify_pg, "WATCHDOG_S", 0.1)
    def test_timeout_cannot_count_as_damage(self):
        with self.assertRaisesRegex(RuntimeError, "timed_out=True"):
            self.collect("import time; time.sleep(5)", expect_ok=False)


if __name__ == "__main__":
    unittest.main()
