"""Live Aeneas extraction + bound-proof tests for the pack layout values.

Runs `flowlean aeneas-check` against the real `layerfs-storage` crate:
charon extracts the eight declared roots, Aeneas translates them, and
`#flowlean_audit_bound` verifies that every theorem in
`CoreValueProofs.lean` is stated over the extracted functions.

Also proves the gate is fail-closed: a detached proof about a
hand-written offset function is rejected.
"""
from __future__ import annotations

import os
import re
import subprocess
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]  # repository root
CONFIG = ROOT / "tools" / "verification" / "core-values.toml"
PROOF_DIR = Path(__file__).resolve().parent


def _env() -> dict[str, str]:
    env = os.environ.copy()
    env.setdefault("LEAN_NUM_THREADS", "1")
    return env


def _aeneas_check(config: Path, cwd: Path, **extra: str) -> subprocess.CompletedProcess[str]:
    cmd = ["python3", "-m", "flowlean", "aeneas-check", "-c", str(config)]
    for key, value in extra.items():
        cmd += [f"--{key.replace('_', '-')}", value]
    return subprocess.run(cmd, cwd=cwd, env=_env(), capture_output=True, text=True, timeout=115)


class CoreValuesLiveTest(unittest.TestCase):
    def test_live_extraction_and_bound_audit(self) -> None:
        proc = _aeneas_check(CONFIG, ROOT)
        output = proc.stdout + proc.stderr
        self.assertEqual(proc.returncode, 0, output)
        self.assertIn("FlowLean Aeneas OK", output)
        self.assertIn("FlowLean bound audit passed", output)
        self.assertIn("0 forbidden axioms", output)
        self.assertNotIn("warning:", output.lower())
        # The generated work directory must be cleaned up on success.
        work = ROOT / "tools" / "verification" / ".flowlean" / "aeneas"
        self.assertFalse(work.exists(), output)
        # No machine-local paths in the committed inputs.
        for path in [CONFIG, PROOF_DIR / "CoreValueProofs.lean"]:
            text = path.read_text(encoding="utf-8")
            self.assertNotIn("agent" + "-state", text)
            self.assertNotIn("wt-" + "layerfs", text)

    def test_detached_shadow_proof_is_rejected(self) -> None:
        import tempfile

        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            (root / "DetachedProof.lean").write_text(
                "import ValuesExtracted\n"
                "namespace DetachedProof\n"
                "def fakeOffset (g : Nat) := 24 + 16 * g\n"
                "theorem fake_ok (g : Nat) : fakeOffset g % 8 = 0 := by\n"
                "  unfold fakeOffset; omega\n"
                "end DetachedProof\n",
                encoding="utf-8",
            )
            cfg = root / "detached.toml"
            cfg.write_text(
                f'[flowlean]\nproject_root = "{ROOT}"\n\n'
                '[aeneas]\n'
                'cargo_args = ["--locked", "-p", "layerfs-storage", "--lib"]\n'
                'roots = ["layerfs_storage::pack::layout::directory_entry_len"]\n'
                'proofs = ["DetachedProof.lean"]\n'
                'module_name = "ValuesExtracted"\n',
                encoding="utf-8",
            )
            proc = _aeneas_check(cfg, root)
            output = proc.stdout + proc.stderr
            self.assertNotEqual(proc.returncode, 0, output)
            self.assertIn("detached", output.lower())


if __name__ == "__main__":
    unittest.main()
