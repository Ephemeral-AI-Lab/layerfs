"""Engine FlowLean contracts: positive checks on real Charon extraction
plus negative regressions that mutate real extracted Graph IR."""
from __future__ import annotations

import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

REPO_ROOT = Path(__file__).resolve().parents[2]
FLOWLEAN_PKG = os.environ.get("FLOWLEAN_PKG")


def _env() -> dict[str, str]:
    env = dict(os.environ)
    env.setdefault("LAKE_JOBS", "1")
    env.setdefault("LEAN_NUM_THREADS", "1")
    env.setdefault("CARGO_BUILD_JOBS", "2")
    if FLOWLEAN_PKG:
        existing = env.get("PYTHONPATH", "")
        env["PYTHONPATH"] = FLOWLEAN_PKG + (os.pathsep + existing if existing else "")
    return env


def _find_charon() -> str:
    explicit = os.environ.get("CHARON_BIN")
    if explicit:
        return explicit
    found = shutil.which("charon")
    if found:
        return found
    xdg = Path(os.environ.get("XDG_CACHE_HOME", str(Path.home() / ".cache")))
    candidates = sorted(xdg.glob("hax/tools/charon/*/charon"))
    if candidates:
        return str(candidates[-1])
    raise FileNotFoundError(
        "charon binary not found in CHARON_BIN, PATH, or $XDG_CACHE_HOME/hax/tools/charon"
    )


def _run(cmd: list[str], timeout: int = 115) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        cmd, cwd=str(REPO_ROOT), env=_env(), text=True,
        capture_output=True, timeout=timeout,
    )


def _check(config: str, *extra: str) -> subprocess.CompletedProcess[str]:
    cmd = [
        sys.executable, "-m", "flowlean", "check", "-c",
        f"tools/verification/{config}",
    ]
    if FLOWLEAN_PKG:
        cmd += ["--flowlean-pkg", FLOWLEAN_PKG]
    cmd.extend(extra)
    return _run(cmd)


class PositiveContracts(unittest.TestCase):
    def test_persistence_contracts(self) -> None:
        r = _check("engine-persistence.toml")
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        self.assertIn("0 sorry", r.stdout + r.stderr)

    def test_overlay_contracts(self) -> None:
        r = _check("engine-overlay.toml")
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        self.assertIn("0 sorry", r.stdout + r.stderr)


class NegativeRegressions(unittest.TestCase):
    def _mutated_ir(
        self,
        td: str,
        crate: str,
        start_froms: list[str],
        target_symbol: str,
        guard_event: str,
    ) -> Path:
        """Extract real ULLBC, drop the guard event from the target graph,
        and return a mutated Graph IR path."""
        if FLOWLEAN_PKG and FLOWLEAN_PKG not in sys.path:
            sys.path.insert(0, FLOWLEAN_PKG)
        from flowlean.ir import write_graph_ir
        from flowlean.ullbc import parse_ullbc

        ullbc = Path(td) / "real.ullbc"
        args = [
            _find_charon(), "cargo", "--ullbc", "--monomorphize",
            "--sysroot", "default",
        ]
        for start_from in start_froms:
            args += ["--start-from", start_from]
        args += ["--dest-file", str(ullbc), "--", "--locked", "-p", crate, "--lib"]
        r = _run(args, timeout=115)
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        graphs = parse_ullbc(ullbc)
        hit = False
        mutated = []
        for g in graphs:
            if g.symbol == target_symbol:
                hit = True
                blocks = [
                    type(b)(
                        event="Goto" if b.event == guard_event else b.event,
                        next=list(b.next),
                        facts=list(b.facts),
                        operations=b.operations,
                    )
                    for b in g.blocks
                ]
                g = type(g)(
                    symbol=g.symbol,
                    lean_ident=g.lean_ident,
                    source=g.source,
                    line=g.line,
                    blocks=blocks,
                    exported=g.exported,
                    is_c_abi=g.is_c_abi,
                )
            mutated.append(g)
        self.assertTrue(hit, f"{target_symbol} not in real extraction")
        ir = Path(td) / "mutated.json"
        write_graph_ir(mutated, ir, frontend="charon-ullbc")
        return ir

    def _assert_rejected(self, config: str, ir: Path) -> None:
        r = _check(config, "--ir", str(ir))
        out = r.stdout + r.stderr
        self.assertNotEqual(r.returncode, 0, out)
        self.assertIn("Counterexample", out)

    def test_gc_epoch_hold_bypass_rejected(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            ir = self._mutated_ir(
                td,
                "layerfs-persistence",
                [
                    "layerfs_persistence::gc::admission::removal::admit",
                    "layerfs_persistence::gc::admission::intents::register_in",
                    "layerfs_persistence::gc::admission::authority::liveness",
                    "layerfs_persistence::gc::fence::open",
                    "layerfs_persistence::gc::admission::intents::advisory_key",
                    "layerfs_persistence::gc::compact::receipt",
                ],
                "layerfs_persistence::gc::admission::removal::admit",
                "layerfs_persistence::gc::admission::intents::epoch_hold",
            )
            self._assert_rejected("engine-persistence.toml", ir)

    def test_overlay_capture_check_bypass_rejected(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            ir = self._mutated_ir(
                td,
                "layerfs-overlay",
                [
                    "layerfs_overlay::generation::install",
                    "layerfs_overlay::reclaim::ready",
                    "layerfs_overlay::custody::file",
                    "layerfs_overlay::generation::tickets",
                ],
                "layerfs_overlay::generation::install::install_ready",
                "layerfs_overlay::generation::capture::checked_capture",
            )
            self._assert_rejected("engine-overlay.toml", ir)


if __name__ == "__main__":
    unittest.main()
