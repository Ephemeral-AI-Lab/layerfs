"""Build and audit the zero-Mathlib core proofs with Lean 4."""
from __future__ import annotations

import os
import pathlib
import re
import subprocess
import unittest

ROOT = pathlib.Path(__file__).resolve().parent


class CoreProofsBuildTest(unittest.TestCase):
    def test_lake_build_audits_every_core_theorem(self) -> None:
        env = os.environ.copy()
        env.setdefault("LEAN_NUM_THREADS", "1")
        proc = subprocess.run(
            ["lake", "build"],
            cwd=ROOT,
            env=env,
            capture_output=True,
            text=True,
            timeout=120,
        )
        output = proc.stdout + proc.stderr
        self.assertEqual(proc.returncode, 0, output)
        self.assertNotIn("warning:", output.lower())
        passed = re.findall(
            r"FlowLean audit passed: (\d+) declarations, (\d+) theorems, 0 forbidden axioms\.",
            output,
        )
        self.assertEqual(len(passed), 2, output)
        self.assertTrue(all(int(t) > 0 for _, t in passed), output)


if __name__ == "__main__":
    unittest.main()
