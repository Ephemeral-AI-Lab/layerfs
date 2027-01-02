"""Live protocol verification for the fused-commit fence, Store GC
admission, and overlay custody.

Runs `flowlean protocol-check` on `tools/verification/protocols.toml`: each
spec is generated as a single-source Lean LTS, its invariants are
auto-proved, and the live Rust integration tests in
`engine/crates/layerfs-persistence/tests/gc/protocol_trace.rs` and
`engine/crates/layerfs-overlay/tests/custody/protocol_trace.rs` emit the
JSONL traces that are checked against the specs. A config without a live
`trace_cmd` is rejected fail-closed.
"""
from __future__ import annotations

import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
CONFIG = ROOT / "tools" / "verification" / "protocols.toml"


def _env() -> dict[str, str]:
    env = os.environ.copy()
    env.setdefault("LEAN_NUM_THREADS", "1")
    flowlean_pkg = env.get("FLOWLEAN_PKG")
    if flowlean_pkg:
        prev = env.get("PYTHONPATH", "")
        env["PYTHONPATH"] = f"{flowlean_pkg}{os.pathsep}{prev}" if prev else flowlean_pkg
    return env


def _protocol_check(config: Path) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [sys.executable, "-m", "flowlean", "protocol-check", "-c", str(config)],
        capture_output=True, text=True, env=_env(), cwd=ROOT, timeout=115,
    )


class ProtocolTraces(unittest.TestCase):
    def test_protocol_check_live_traces(self) -> None:
        result = _protocol_check(CONFIG)
        out = result.stdout + result.stderr
        self.assertEqual(result.returncode, 0, out)
        self.assertIn("FlowLean Protocol OK", out, out)
        self.assertIn("0 forbidden axioms", out, out)
        self.assertNotIn("warning:", out.lower(), out)

    def test_missing_trace_cmd_is_rejected(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            config = Path(tmp) / "protocols.toml"
            config.write_text(
                '[flowlean]\nproject_root = "../.."\n\n'
                '[[protocol]]\n'
                'name = "fused-commit-fence"\n'
                'spec = "' + str(ROOT / "tools" / "verification" / "protocols" / "commit_fence.toml") + '"\n',
                encoding="utf-8",
            )
            result = _protocol_check(config)
            out = result.stdout + result.stderr
            self.assertNotEqual(result.returncode, 0, out)
            self.assertIn("trace_cmd", out, out)
            self.assertIn("fused-commit-fence", out, out)


if __name__ == "__main__":
    unittest.main()
