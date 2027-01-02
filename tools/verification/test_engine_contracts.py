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


def _run(cmd: list[str], timeout: int = 240) -> subprocess.CompletedProcess[str]:
    # Default bound covers the overlay's full-crate Charon extraction
    # (warm ~3m on this toolchain); a hit is a hang, not a pass.
    return subprocess.run(
        cmd, cwd=str(REPO_ROOT), env=_env(), text=True,
        capture_output=True, timeout=timeout,
    )


def _strip_bind(config: str, extra: tuple[str, ...]) -> Path:
    """Copy of ``config`` without the ``[bind]`` table, for --ir runs.

    The mutated IR is only a subset of the live extraction, so the
    default-on bind gate would reject it before the rules run.
    """
    src = REPO_ROOT / "tools" / "verification" / config
    text = src.read_text(encoding="utf-8")
    kept: list[str] = []
    in_bind = False
    for line in text.splitlines(keepends=True):
        stripped = line.strip()
        if stripped.startswith("["):
            in_bind = stripped == "[bind]"
        if not in_bind:
            kept.append(line)
    dst = Path(extra[extra.index("--ir") + 1]).parent / f"{config}.nobind"
    dst.write_text("".join(kept), encoding="utf-8")
    return dst


def _check(config: str, *extra: str) -> subprocess.CompletedProcess[str]:
    cmd = [
        sys.executable, "-m", "flowlean", "check", "-c",
        f"tools/verification/{config}",
    ]
    if FLOWLEAN_PKG:
        cmd += ["--flowlean-pkg", FLOWLEAN_PKG]
    # A supplied --ir is a (possibly mutated) subset of the live
    # extraction, so bind-check over it would fail before the rules
    # are even evaluated. Negative regressions check the rules only:
    # run a copy of the config with the [bind] table stripped.
    if "--ir" in extra:
        cmd[cmd.index(f"tools/verification/{config}")] = str(_strip_bind(config, extra))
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
        charon_args: list[str],
        target_symbol: str,
        guard_event: str,
    ) -> Path:
        """Extract real ULLBC with the config's charon_args, drop the
        guard event from the target graph, and return a mutated Graph IR
        path."""
        if FLOWLEAN_PKG and FLOWLEAN_PKG not in sys.path:
            sys.path.insert(0, FLOWLEAN_PKG)
        from flowlean.ir import write_graph_ir
        from flowlean.ullbc import parse_ullbc

        ullbc = Path(td) / "real.ullbc"
        args = [_find_charon(), "cargo", "--ullbc", "--sysroot", "default", *charon_args]
        args += ["--dest-file", str(ullbc), "--", "--locked", "-p", crate, "--lib"]
        r = _run(args, timeout=240)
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
                    "--opaque", "layerfs_persistence::backend::postgresql::session",
                    "--opaque", "tokio_postgres",
                    "--start-from", "layerfs_persistence::gc::admission::removal",
                    "--start-from", "layerfs_persistence::gc::admission::intents",
                    "--start-from", "layerfs_persistence::gc::admission::authority",
                    "--start-from", "layerfs_persistence::gc::admission::place",
                    "--start-from", "layerfs_persistence::gc::admission::mount",
                    "--start-from", "layerfs_persistence::gc::admission::sweep",
                    "--start-from", "layerfs_persistence::gc::admission::advisory",
                    "--start-from", "layerfs_persistence::gc::fence",
                    "--start-from", "layerfs_persistence::gc::compact",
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
                [],
                "layerfs_overlay::generation::install::install_ready",
                "layerfs_overlay::generation::capture::checked_capture",
            )
            self._assert_rejected("engine-overlay.toml", ir)


if __name__ == "__main__":
    unittest.main()
