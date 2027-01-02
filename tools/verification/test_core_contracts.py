"""Positive and negative regression tests for the core FlowLean contracts.

Positive: the runner verifies both crate configs against freshly extracted
Charon ULLBC. Negative: a freshly extracted Graph IR is mutated in a temporary
directory so a critical guard event is bypassed while the target remains
reachable, and ``flowlean check --ir`` must reject it with a counterexample.
"""
from __future__ import annotations

import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import tomllib
import unittest

HERE = Path(__file__).resolve().parent
REPO = HERE.parent.parent
FLOWLEAN_PKG = os.environ.get("FLOWLEAN_PKG")
SCOPES = {"history": "core-history.toml", "storage": "core-storage.toml"}


def _env() -> dict[str, str]:
    env = {
        **os.environ,
        "LAKE_JOBS": os.environ.get("LAKE_JOBS", "1"),
        "LEAN_NUM_THREADS": os.environ.get("LEAN_NUM_THREADS", "1"),
        "CARGO_BUILD_JOBS": os.environ.get("CARGO_BUILD_JOBS", "2"),
    }
    if FLOWLEAN_PKG:
        existing = env.get("PYTHONPATH", "")
        env["PYTHONPATH"] = FLOWLEAN_PKG + (os.pathsep + existing if existing else "")
    return env


def rule_count(name: str) -> int:
    data = tomllib.loads((HERE / SCOPES[name]).read_text(encoding="utf-8"))
    return len(data.get("rule", []))


def find_function(ir: dict, symbol: str) -> dict:
    for fn in ir["functions"]:
        if fn["symbol"] == symbol:
            return fn
    raise AssertionError(f"function {symbol} not in extracted IR")


class CoreContractsTest(unittest.TestCase):
    def test_scope_core_verifies(self) -> None:
        cmd = [sys.executable, str(HERE / "run_flowlean.py"), "--scope", "core"]
        if FLOWLEAN_PKG:
            cmd += ["--flowlean-pkg", FLOWLEAN_PKG]
        proc = subprocess.run(
            cmd, cwd=REPO, env=_env(), text=True, capture_output=True, timeout=240,
        )
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        expected = sum(rule_count(n) for n in SCOPES)
        self.assertIn(f"verified {expected} rule(s)", proc.stdout)

    def _extract_ir(self, tmp: str, config: str) -> Path:
        """Freshly extract the crate Graph IR via charon into ``tmp``."""
        cfg = tomllib.loads((HERE / config).read_text(encoding="utf-8"))
        out = Path(tmp) / "graph.json"
        cmd = [
            sys.executable, "-m", "flowlean", "extract", "--format", "json",
            "-o", str(out),
        ]
        for arg in cfg["flowlean"]["cargo_args"]:
            cmd += [f"--cargo-arg={arg}"]
        proc = subprocess.run(
            cmd, cwd=REPO, env=_env(), text=True, capture_output=True, timeout=115,
        )
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        return out

    def _check_ir(self, config: str, ir_path: Path) -> subprocess.CompletedProcess[str]:
        cmd = [
            sys.executable, "-m", "flowlean", "check", "-c", str(HERE / config),
            "--ir", str(ir_path),
        ]
        if FLOWLEAN_PKG:
            cmd += ["--flowlean-pkg", FLOWLEAN_PKG]
        return subprocess.run(
            cmd, cwd=REPO, env=_env(), text=True, capture_output=True, timeout=120,
        )

    def test_negative_memo_insert_guard_removed(self) -> None:
        """Bypassing byte_len before memo::admit must fail and name byte_len."""
        with tempfile.TemporaryDirectory() as tmp:
            ir_path = self._extract_ir(tmp, "core-storage.toml")
            ir = json.loads(ir_path.read_text(encoding="utf-8"))
            fn = find_function(ir, "layerfs_storage::encoding::pool::memo::insert")
            fn["blocks"] = [
                {**b, "event": "Switch" if b["event"].endswith("::byte_len") else b["event"]}
                for b in fn["blocks"]
            ]
            mutated = Path(tmp) / "mutated.json"
            mutated.write_text(json.dumps(ir), encoding="utf-8")
            proc = self._check_ir("core-storage.toml", mutated)
            self.assertNotEqual(proc.returncode, 0, proc.stdout + proc.stderr)
            self.assertIn("byte_len", proc.stdout + proc.stderr)

    def test_negative_seal_before_register_bypassed(self) -> None:
        """Bypassing seal_pending while register_ready stays reachable must fail."""
        with tempfile.TemporaryDirectory() as tmp:
            ir_path = self._extract_ir(tmp, "core-storage.toml")
            ir = json.loads(ir_path.read_text(encoding="utf-8"))
            fn = find_function(
                ir, "layerfs_storage::save::publish::unsettled::store_first"
            )
            fn["blocks"] = [
                {**b, "event": "Switch" if b["event"].endswith("::seal_pending") else b["event"]}
                for b in fn["blocks"]
            ]
            mutated = Path(tmp) / "mutated.json"
            mutated.write_text(json.dumps(ir), encoding="utf-8")
            proc = self._check_ir("core-storage.toml", mutated)
            self.assertNotEqual(proc.returncode, 0, proc.stdout + proc.stderr)
            self.assertIn("seal_pending", proc.stdout + proc.stderr)


if __name__ == "__main__":
    unittest.main()
