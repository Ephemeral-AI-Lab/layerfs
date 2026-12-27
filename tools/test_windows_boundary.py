"""Pin the proposed #1217 boundary independently of the product scanner."""

import unittest
from pathlib import Path

from check_product_boundary import UNSAFE_AUDITED_MODULE, unsafe_violations


class WindowsBoundaryTests(unittest.TestCase):
    def test_windows_unsafe_modules_are_exact_and_documented(self):
        probe = "fn probe() { unsafe { foreign(); } }"
        repo = Path(__file__).resolve().parents[1]
        guide = (repo / "engine/AGENTS.md").read_text(encoding="utf-8")
        review = (repo / "docs/architecture/engine/kernel-routes/winfsp-audit.md").read_text(encoding="utf-8")
        for crate, modules in {
            "layerfs-winfsp": ("native.rs",),
            "layerfs-win32": ("ntfs.rs", "private.rs", "writer.rs", "child.rs"),
        }.items():
            base = Path("engine/crates") / crate / "src"
            self.assertCountEqual(UNSAFE_AUDITED_MODULE[crate], [f"src/{name}" for name in modules])
            self.assertTrue(unsafe_violations(base / "lib.rs", "mod native;"))
            self.assertFalse(unsafe_violations(base / "lib.rs", "#![deny(unsafe_code)]"))
            for name in modules:
                self.assertFalse(unsafe_violations(base / name, probe))
                self.assertTrue(unsafe_violations(base / "other" / name, probe))
                self.assertIn(f"`{name}`", guide)
                self.assertIn(f"{crate}/src/{name}", review)
            self.assertTrue(unsafe_violations(base / "helper.rs", probe))
        for name in ("native.c", "security.h"):
            self.assertIn(f"layerfs-winfsp/src/{name}", review)

    def test_checkpoint_and_cli_do_not_expand_the_boundary(self):
        for name in (
            "control/crates/layerfs-windows/src/checkpoint.rs",
            "control/crates/layerfs-windows/src/postgres/login.rs",
            "engine/crates/layerfs-daemon/src/windows/checkpoint.rs",
            "engine/crates/layerfs-daemon/src/windows/session.rs",
            "engine/crates/layerfs-protocol/src/provision/windows.rs",
            "engine/crates/layerfs-overlay/src/backing/windows/checkpoint.rs",
            "api/crates/layerfs-cli/src/windows.rs",
        ):
            self.assertTrue(unsafe_violations(Path(name), "unsafe fn example() {}"))
