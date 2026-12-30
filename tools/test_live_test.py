"""tools/live_test.py without a machine: `Fake` answers for `layerfs`, `docker`, `ps` and `mount`, and
keeps in memory what they would make. The scripts of the round trip run for real, in plain folders."""

import contextlib
import io
import json
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import live_test  # noqa: E402

NOT_OURS = {"layerfs-0123456789abcdef-docker", "layerfs-0123456789abcdef-docker-data", "postgres"}


class Fake:
    def __init__(self, bad=""):
        self.bad, self.held, self.calls = bad, set(NOT_OURS), []

    def __call__(self, words, env=None, seconds=60):
        words = [str(word) for word in words]
        self.calls.append(words)
        if words[0] == "sh" and "cd " not in words[2]:
            return "".join(self(line.split(), env) for line in words[2].split("; "))
        if words[0] == "sh":
            return subprocess.run(words, check=True, capture_output=True, text=True).stdout
        if words[0] == "docker" and "rm" in words:
            if self.bad != "stays":
                self.held.discard(words[-1])
            return ""
        if words[0] == "docker":
            return "unix:///no.sock\n" if "context" in words else "\n".join([*sorted(self.held), ""])
        return json.dumps(self.layerfs(words, env)) if words[0].endswith("layerfs") else ""

    def layerfs(self, words, env):
        root = Path(env["LAYERFS_ROOT"]) if env else None
        if self.bad and self.bad == " ".join(words[1:3]):
            raise KeyboardInterrupt if self.bad == "workspace commit" else live_test.Failed("it broke")
        match words[1:3]:
            case ["--version", _]:
                return {"commit": "c0"}
            case ["home", "init"]:
                (root / "home").mkdir(exist_ok=True)
                (root / "home/layerfs.json").write_text(json.dumps({"id": "ab" * 16}))
                return {"home": f"{root}/home"}
            case ["machine", "start"]:
                self.held |= {f"layerfs-{'ab' * 8}-docker", f"layerfs-{'ab' * 8}-docker-data"}
            case ["project", "init"]:
                shutil.copytree(words[4], root / "saved")
            case ["workspace", "mount"]:
                shutil.copytree(root / "saved", root / "space", symlinks=True)
                return {"workspace": "b:w"}
            case ["workspace", "exec"]:
                return {"stdout": self(["sh", "-c", f'cd "$0"\n{words[4]}', root / "space"])}
            case ["workspace", "commit"]:
                if self.bad != "lost":
                    shutil.rmtree(root / "saved")
                    shutil.copytree(root / "space", root / "saved", symlinks=True)
                return {"commit": "c1"}
            case ["workspace", "unmount"]:
                shutil.rmtree(root / "space")
        return {}


class LiveTest(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(self.enterContext(tempfile.TemporaryDirectory())).resolve()
        for name in ("build/bin/layerfs", "build/bundle/linux-x/bundle.json", "version", "runs/x"):
            (self.tmp / name).parent.mkdir(parents=True, exist_ok=True)
            (self.tmp / name).write_text("Linux version 6.6 Microsoft-standard-WSL2")
        self.enterContext(mock.patch.multiple(live_test, TMP=self.tmp / "runs", VERSION=self.tmp / "version"))
        self.enterContext(mock.patch.object(live_test.signal, "signal"))

    def run_with(self, bad="", place="docker"):
        fake, out = Fake(bad), io.StringIO()
        clock = mock.patch.object(live_test.time, "monotonic", side_effect=range(0, 9999, 5))
        calls, sleep = mock.patch.object(live_test, "call", fake), mock.patch.object(live_test.time, "sleep")
        with calls, sleep, contextlib.redirect_stdout(out), clock:
            code = live_test.main([place, "--build", str(self.tmp / "build")])
        return code, out.getvalue(), fake

    def test_a_run_passes_and_removes_only_what_it_made(self):
        code, out, fake = self.run_with()
        self.assertEqual((code, fake.held, len([*(self.tmp / "runs").iterdir()])), (0, NOT_OURS, 1), out)
        self.assertIn("docker: PASS, the same bytes came back", out)

    def test_a_failure_and_a_stop_say_where_and_clean_up(self):
        for bad, code, words in (
            ("sandbox create", 1, "docker: FAIL, at `the machine and a Sandbox`: it broke"),
            ("lost", 1, "docker: FAIL, at `mount and read`: the mount holds"),
            ("workspace commit", 2, "docker: NOT RUN, stopped at `mount and write`"),
        ):
            with self.subTest(bad):
                got, out, fake = self.run_with(bad)
                self.assertEqual((got, fake.held, len([*(self.tmp / "runs").iterdir()])), (code, NOT_OURS, 1), out)
                self.assertIn(words, out)

    def test_what_stays_is_a_failure_and_the_next_run_only_names_it(self):
        code, out, _ = self.run_with("stays")
        self.assertEqual(code, 1)
        self.assertIn(f"LEFT: layerfs-{'ab' * 8}-docker\n", out)
        undo = next((self.tmp / "runs").glob("lfs-live-*/undo.sh"))
        self.assertIn(f"docker rm -f -v layerfs-{'ab' * 8}-docker; docker volume rm", undo.read_text())
        with mock.patch.object(Path, "replace", side_effect=KeyboardInterrupt):  # as a kill while it is written
            before, run = undo.read_text(), mock.Mock(folder=undo.parent, undo=[], env={})
            self.assertRaises(KeyboardInterrupt, live_test.Run.later, run, "a new line")
            self.assertEqual(undo.read_text(), before)
        runs, other = self.tmp / "runs", self.tmp / "other"
        shutil.copytree(undo.parent, other)
        (runs / "lfs-live-link").symlink_to(other)
        for name in ("empty", "no-file", "linked-file"):
            (runs / f"lfs-live-{name}").mkdir()
        (runs / "lfs-live-empty/undo.sh").touch()
        (runs / "lfs-live-linked-file/undo.sh").symlink_to(undo)
        code, out, _ = self.run_with()
        self.assertEqual((code, out.count("another run left"), undo.exists()), (0, 2, True), out)
        self.assertIn(f"remove it all: sh {undo}", out)
        self.assertIn("lfs-live-empty (); if", out)
        with mock.patch.object(live_test.os, "getuid", lambda: -1):
            self.assertNotIn("another run left", self.run_with()[1])

    def test_wsl2_is_told_from_other_systems(self):
        there = mock.patch.multiple(live_test.os, geteuid=lambda: 501), mock.patch.object(live_test.os.path, "exists")
        with there[0], there[1], mock.patch.object(live_test.shutil, "which", lambda name: name):
            program, _ = live_test.available("wsl2", self.tmp / "build")
            self.assertEqual(program, self.tmp / "build/bin/layerfs")
            (self.tmp / "version").write_text("Linux version 6.12 (debian)")
            code, out, fake = self.run_with(place="wsl2")
        self.assertEqual((code, fake.calls), (2, []))
        self.assertIn("wsl2: NOT RUN, this is not WSL2", out)

    def test_a_home_on_a_windows_drive_must_be_refused_with_the_promised_reason(self):
        refusal = live_test.Failed("the Store's directory is on a 9p filesystem")
        for answers, wrong in (([{}, refusal], None), ([{}, {}], "promise a refusal"), ([OSError("else")], "else")):
            run = mock.Mock(folders=[], layerfs=mock.Mock(side_effect=answers))
            with self.subTest(wrong), mock.patch.object(live_test, "WINDOWS", self.tmp):
                with self.assertRaisesRegex(Exception, wrong) if wrong else contextlib.nullcontext():
                    live_test.windows_drive(run)
                run.later.assert_called_once_with(f"rm -rf {run.folders[0]}")
        with mock.patch.object(live_test, "WINDOWS", self.tmp / "none"), self.assertRaises(live_test.NotRun):
            live_test.windows_drive(mock.Mock())

    def test_the_places_of_a_change(self):
        lima = "control/crates/layerfs-machine/src/platform/lima/status.rs"
        self.assertEqual(live_test.places_for([lima, "README.md"]), [("lima", [lima])])
        crates = "control/crates/layerfs-"
        for path, places in (
            ("machine/src/platform/host/status.rs", ["mac-nfs"]),
            ("machine/src/platform/dispatch.rs", ["docker"]),
            ("sandbox/src/deploy.rs", ["mac-nfs", "docker"]),
            ("sandbox/src/runtime/stop.rs", ["mac-nfs"]),
        ):
            self.assertEqual([place for place, _ in live_test.places_for([crates + path])], places, path)
        with contextlib.redirect_stdout(io.StringIO()) as out:
            live_test.main(["--for", "README.md"])
        self.assertEqual(out.getvalue(), "no place is listed for these files\n")
        root = Path(live_test.__file__).parents[1]
        gone = [path for paths in live_test.NEEDS.values() for path in paths if not (root / path).exists()]
        self.assertEqual(gone, [])


if __name__ == "__main__":
    unittest.main()
