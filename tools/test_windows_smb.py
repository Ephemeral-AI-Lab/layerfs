"""Exercise the Windows SMB bridge's single Linux mount attempt without a live daemon."""

import contextlib
import io
import json
import os
import runpy
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

BRIDGE = Path(__file__).resolve().parents[1] / "control/crates/layerfs-windows/src/smb/bridge.py"
MISSING = b'{"error":"NotFound","message":"absent","detail":{"code":"NoSuchBranch"}}'


@unittest.skipUnless(sys.platform == "linux" and os.getuid() != 0, "the bridge requires an ordinary Linux user")
class SmbMountReplyTests(unittest.TestCase):
    def attempt(self, result, *, refused=False, occupied=False):
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp)
            key = "a" * 32
            instance = "lfs-" + "b" * 32
            root = home / (".layerfs-smb-" + key)
            root.mkdir(mode=0o700)
            (root / "home").mkdir(mode=0o700)
            (home / "layerfs").touch()
            point = root / instance / "work"
            argv = [str(BRIDGE), tmp, key, "test", "nt", "mount", instance, "local/app", "work"]
            output = io.StringIO()

            def reply(command, **options):
                self.assertEqual(command[1:5], ["workspace", "mount", "local/app", "work"])
                if occupied:
                    (point / "unexpected").write_bytes(b"keep")
                return subprocess.CompletedProcess(command, *result)

            with (
                patch.object(Path, "home", return_value=home),
                patch.object(sys, "argv", argv),
                patch.dict(os.environ),
                patch("os.umask"),
                patch("subprocess.run", side_effect=reply) as invoked,
                contextlib.redirect_stdout(output),
                self.assertRaises(SystemExit) as error,
            ):
                runpy.run_path(str(BRIDGE))
            invoked.assert_called_once()
            if refused:
                self.assertEqual(error.exception.code, 0)
                prefix = f"refused host:{instance} "
                self.assertTrue(output.getvalue().startswith(prefix))
                self.assertEqual(json.loads(output.getvalue()[len(prefix) :]), json.loads(result[2]))
                self.assertFalse(point.parent.exists())
            else:
                self.assertNotEqual(error.exception.code, 0)
                self.assertEqual(output.getvalue(), "")
                self.assertTrue(point.is_dir())
                if occupied:
                    self.assertEqual((point / "unexpected").read_bytes(), b"keep")

    def test_only_exact_lookup_refusals_allow_cleanup(self):
        for code in (b"NoSuchBranch", b"NoSuchProject"):
            with self.subTest(code=code):
                self.attempt((125, b"", MISSING.replace(b"NoSuchBranch", code)), refused=True)

    def test_unknown_outcomes_leave_the_private_directory(self):
        for result in [
            (125, b"", b""),
            (125, b"", MISSING[:-1]),
            (125, b"", b"NoSuchBranch"),
            (125, b"partial reply", MISSING),
            (1, b"", MISSING),
            (3, b"", MISSING),
            (130, b"", MISSING),
            (-9, b"", MISSING),
            (125, b"", MISSING.replace(b"NoSuchBranch", b"Unexpected")),
            (125, b"", MISSING.replace(b"NotFound", b"Unknown")),
        ]:
            with self.subTest(reply=result):
                self.attempt(result)

    def test_refusal_does_not_erase_an_unexpected_file(self):
        self.attempt((125, b"", MISSING), occupied=True)
