"""Lean LTS proof build and FlowLean trace-check tests for the protocol proofs.

Builds tools/verification/protocol-proofs with LEAN_NUM_THREADS=1 lake build,
checks the FlowLean audit, and checks each declarative spec against positive
multi-step traces (crash + reconcile/restart recovery) and injected faults.
All JSONL traces are written into temporary directories and never committed.
"""
from __future__ import annotations

import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
PROOF_DIR = ROOT / "tools" / "verification" / "protocol-proofs"
SPEC_DIR = ROOT / "tools" / "verification" / "protocols"


def _env() -> dict[str, str]:
    env = os.environ.copy()
    env.setdefault("LEAN_NUM_THREADS", "1")
    flowlean_pkg = env.get("FLOWLEAN_PKG")
    if flowlean_pkg:
        prev = env.get("PYTHONPATH", "")
        env["PYTHONPATH"] = f"{flowlean_pkg}{os.pathsep}{prev}" if prev else flowlean_pkg
    return env


def _write_trace(directory: Path, name: str, events: list[dict]) -> Path:
    path = directory / name
    path.write_text("\n".join(json.dumps(e) for e in events) + "\n", encoding="utf-8")
    return path


def _trace_check(spec: Path, trace: Path) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [sys.executable, "-m", "flowlean", "trace-check",
         "--spec", str(spec), "--trace", str(trace)],
        capture_output=True, text=True, env=_env(), cwd=ROOT,
    )


class LeanProofs(unittest.TestCase):
    def test_lake_build_and_audit(self) -> None:
        lake = shutil.which("lake")
        self.assertIsNotNone(lake, "lake binary missing from PATH")
        result = subprocess.run(
            [lake, "build"], cwd=PROOF_DIR, capture_output=True, text=True,
            env=_env(), timeout=180,
        )
        out = result.stdout + result.stderr
        self.assertEqual(result.returncode, 0, out)
        self.assertNotIn("warning:", out.lower(), out)
        self.assertNotIn("sorry", out.lower(), out)
        mod_audits = re.findall(
            r"FlowLean audit passed: (\d+) declarations, (\d+) theorems, 0 forbidden axioms\.",
            out,
        )
        self.assertEqual(len(mod_audits), 3, out)
        self.assertTrue(all(int(t) > 0 for _, t in mod_audits), out)
        self.assertIn("FlowLean audit passed: 23 theorems verified with 0 forbidden axioms.", out)


class TraceChecks(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.dir = Path(self.tmp.name)

    def _ok(self, spec: str, events: list[dict]) -> None:
        trace = _write_trace(self.dir, "positive.jsonl", events)
        r = _trace_check(SPEC_DIR / spec, trace)
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        self.assertIn("Trace OK", r.stdout)

    def _fault(self, spec: str, events: list[dict], invariant: str) -> None:
        trace = _write_trace(self.dir, "fault.jsonl", events)
        r = _trace_check(SPEC_DIR / spec, trace)
        self.assertNotEqual(r.returncode, 0, r.stdout + r.stderr)
        self.assertIn(f"failing invariant: {invariant}", r.stdout)

    def _guard_fail(self, spec: str, events: list[dict]) -> None:
        trace = _write_trace(self.dir, "guard_fault.jsonl", events)
        r = _trace_check(SPEC_DIR / spec, trace)
        self.assertNotEqual(r.returncode, 0, r.stdout + r.stderr)

    def test_gc_positive(self) -> None:
        self._ok("gc.toml", [
            {"event": "live_p0"},
            {"event": "intent_p1"},
            {"event": "mount_enter_p2"},
            {"event": "crash_p2"},
            {"event": "reconcile_p1"},
            {"event": "epoch_bump"},
            {"event": "mark"},
            {"event": "remove_p1"},
            {"event": "epoch_bump"},
            {"event": "mark"},
            {"event": "remove_p2"},
        ])

    def test_gc_fault_removes_live_pack(self) -> None:
        self._fault("gc.toml", [
            {"event": "live_p1"},
            {"event": "mark"},
            {"event": "remove_p1"},
        ], "no_live_pack_deleted")

    def test_gc_fault_removes_intent_pack(self) -> None:
        self._fault("gc.toml", [
            {"event": "intent_p1"},
            {"event": "mark"},
            {"event": "remove_p1"},
        ], "intent_pack_held")

    def test_gc_fault_removes_mounted_pack(self) -> None:
        self._fault("gc.toml", [
            {"event": "mount_enter_p1"},
            {"event": "mark"},
            {"event": "remove_p1"},
        ], "mount_pack_held")

    def test_gc_fault_stale_epoch_remove(self) -> None:
        self._guard_fail("gc.toml", [
            {"event": "mark"},
            {"event": "epoch_bump"},
            {"event": "remove_p1"},
        ])

    def test_commit_positive(self) -> None:
        self._ok("commit_fence.toml", [
            {"event": "open", "args": {"gen": 0}},
            {"event": "stage", "args": {"root": 7}},
            {"event": "commit"},
            {"event": "bump"},
            {"event": "open", "args": {"gen": 1}},
            {"event": "stage", "args": {"root": 8}},
            {"event": "bump"},
            {"event": "stale_commit"},
            {"event": "rollback"},
            {"event": "open", "args": {"gen": 2}},
            {"event": "stage", "args": {"root": 9}},
            {"event": "bump"},
            {"event": "stale_commit"},
            {"event": "open", "args": {"gen": 3}},
            {"event": "stage", "args": {"root": 10}},
            {"event": "commit"},
            {"event": "crash"},
            {"event": "recover"},
        ])

    def test_commit_rejects_future_generation_at_open(self) -> None:
        self._guard_fail("commit_fence.toml", [
            {"event": "open", "args": {"gen": 1}},
        ])

    def test_commit_rejects_stale_generation_at_open(self) -> None:
        self._guard_fail("commit_fence.toml", [
            {"event": "bump"},
            {"event": "open", "args": {"gen": 0}},
        ])

    def test_commit_fault_stale_generation(self) -> None:
        self._fault("commit_fence.toml", [
            {"event": "open", "args": {"gen": 0}},
            {"event": "stage", "args": {"root": 7}},
            {"event": "bump"},
            {"event": "stale_commit_advance"},
        ], "stale_generation_write_rejected")

    def test_commit_fault_partial_visible(self) -> None:
        self._fault("commit_fence.toml", [
            {"event": "open", "args": {"gen": 0}},
            {"event": "stage", "args": {"root": 7}},
            {"event": "publish_partial"},
        ], "no_partial_commit_visible")

    def test_overlay_positive(self) -> None:
        self._ok("overlay_custody.toml", [
            {"event": "acquire_s0"},
            {"event": "detach_s0"},
            {"event": "pin_s1"},
            {"event": "detach_s1"},
            {"event": "crash"},
            {"event": "restart_reclaim_s1"},
            {"event": "restart_reclaim_s0"},
            {"event": "recover"},
        ])

    def test_overlay_fault_reclaims_open(self) -> None:
        self._fault("overlay_custody.toml", [
            {"event": "acquire_s0"},
            {"event": "detach_s0"},
            {"event": "reclaim_s0"},
        ], "no_open_backing_reclaimed")

    def test_overlay_fault_reclaims_pinned(self) -> None:
        self._fault("overlay_custody.toml", [
            {"event": "pin_s1"},
            {"event": "detach_s1"},
            {"event": "reclaim_s1"},
        ], "pinned_backing_not_reclaimed")


if __name__ == "__main__":
    unittest.main()
