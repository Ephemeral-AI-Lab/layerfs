"""Run the POSIX installer against local GitHub releases, without network or sudo."""

import hashlib
import io
import json
import os
import shutil
import subprocess
import sys
import tarfile
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parents[1] / "install.sh"
REPO = "Ephemeral-AI-Lab/layerfs"
STABLE = "v2.0.1"
TAG = "nightly-20261226-2300"
NEXT = "nightly-20261227-2300"


class InstallTests(unittest.TestCase):
    def setUp(self):
        tree = tempfile.TemporaryDirectory()
        self.addCleanup(tree.cleanup)
        self.root = Path(tree.name)
        self.home = self.root / "my home"
        self.prefix = self.home / ".local/share/layerfs"
        self.cli = self.home / ".local/bin/layerfs"
        self.tools = self.root / "tools"
        self.tools.mkdir()
        self.home.mkdir()
        self.env = {
            "HOME": str(self.home),
            "PATH": f"{self.tools}:{os.defpath}",
            "SYSTEM": "Linux",
            "CPU": "x86_64",
            "MOCK": str(self.root),
            "REPO": REPO,
        }
        self.stub("uname", 'case $1 in -s) echo "$SYSTEM";; -m) echo "$CPU";; *) exit 1;; esac')
        self.stub(
            "curl",
            r"""
            case " $* " in *" -fsSL --proto =https "*) ;; *) exit 2 ;; esac
            while [ "$1" != -o ]; do shift; done
            echo "$3" >> "$MOCK/requests"
            case $3 in
                "https://api.github.com/repos/$REPO/releases?per_page=10&page="*) cp "$MOCK/page-${3##*=}" "$2" ;;
                "https://api.github.com/repos/$REPO/releases/latest") cp "$MOCK/latest" "$2" ;;
                "https://github.com/$REPO/releases/download/"*) cp "$MOCK/${3#*/download/}" "$2" ;;
                *) exit 22 ;;
            esac
            """,
        )
        self.stub("sudo", 'touch "$MOCK/sudo"; exit 1')
        releases = [
            {"tag_name": "v2.0.0", "prerelease": False, "body": '{"tag_name":"nightly-wrong","prerelease":true}'},
            {"tag_name": NEXT, "prerelease": True, "draft": True},
            {"tag_name": "nightly-20261225-2300", "prerelease": False},
            {"prerelease": True, "assets": [{"tag_name": NEXT}], "draft": False, "tag_name": TAG},
        ]
        (self.root / "page-1").write_text(json.dumps(releases))
        latest = {"author": {"tag_name": NEXT}, "tag_name": STABLE, "prerelease": False, "draft": False}
        latest |= {"assets": [{"tag_name": NEXT}], "body": '"tag_name": "v9", "prerelease": true}'}
        (self.root / "latest").write_text(json.dumps(latest, indent=2))
        self.release(TAG)

    def stub(self, name, program):
        path = self.tools / name
        path.write_text("#!/bin/sh\nset -eu\n" + program + "\n")
        path.chmod(0o755)

    def linux_version(self, version):
        # The runner's kernel can be WSL even in a Linux container.
        (self.root / "version").write_text(version + "\n")
        self.stub(
            "grep",
            'if [ "${3-}" = /proc/version ]; then set -- "$1" "$2" "$MOCK/version"; fi\nexec /usr/bin/grep "$@"',
        )

    def release(self, tag, system="linux", arch="x86_64", broken=False, missing=None):
        folder = self.root / tag
        folder.mkdir(exist_ok=True)
        cli = '#!/bin/sh\n[ "$1" = --version ] || exit 2\n' + ("exit 1\n" if broken else f"echo {tag}\n")
        host = {"bin/layerfs": cli, "bin/layerfs-daemon": tag}
        if system == "linux":
            host["bin/layerfs-sandbox-helper"] = tag
        assets = {f"{system}-{arch}": host}
        for cpu in ("aarch64", "x86_64"):
            assets[f"bundle-linux-{cpu}"] = {
                f"bundle/linux-{cpu}/bundle.json": json.dumps({"platform": f"linux-{cpu}"}),
                f"bundle/linux-{cpu}/layerfs-daemon": tag,
                f"bundle/linux-{cpu}/layerfs": tag,
                f"bundle/linux-{cpu}/layerfs-sandbox-helper": tag,
                f"bundle/linux-{cpu}/sandbox-image.tar": tag,
            }
        with (folder / "SHA256SUMS").open("w") as sums:
            for platform, files in assets.items():
                path = folder / f"layerfs-{tag}-{platform}.tar.gz"
                with tarfile.open(path, "w:gz") as archive:
                    for name, data in files.items():
                        if name == missing:
                            continue
                        info = tarfile.TarInfo(name)
                        info.size = len(data)
                        info.mode = 0o755
                        archive.addfile(info, io.BytesIO(data.encode()))
                print(hashlib.sha256(path.read_bytes()).hexdigest(), path.name, sep="  ", file=sums)

    def install(self, *args, error=None):
        """Install the newest nightly, unless `args` name another release or act on what is there."""
        if not {"--version", "--prune", "--uninstall", "--help"} & set(args):
            args = ("--nightly", *args)
        return self.run_script(*args, error=error)

    def run_script(self, *args, error=None):
        result = subprocess.run(
            ["/bin/sh", "-s", "--", *args],
            check=False,
            input=SCRIPT.read_text(),
            cwd=self.home,
            env=self.env,
            capture_output=True,
            text=True,
            timeout=10,
        )
        self.assertFalse((self.root / "sudo").exists())
        if error:
            self.assertNotEqual(result.returncode, 0)
            self.assertIn(error, result.stderr)
        else:
            self.assertEqual(result.returncode, 0, result.stderr)
        return result.stdout

    def test_latest_and_resolved_layout(self):
        output = self.install()
        current = self.prefix / "current"
        self.assertEqual(self.cli.readlink(), current / "bin/layerfs")
        self.assertEqual(current.resolve(), (self.prefix / "releases" / TAG).resolve())
        binary = self.cli.resolve(strict=True)
        self.assertEqual(binary.with_name("layerfs-daemon").read_text(), TAG)
        self.assertEqual((binary.parents[1] / "bundle/linux-x86_64/layerfs-daemon").read_text(), TAG)
        for expected in [
            TAG,
            'export PATH="$HOME/.local/bin:$PATH"',
            'export LAYERFS_CALLER="user_$USER"',
            "DOCKER-USER",
        ]:
            self.assertIn(expected, output)

    def test_the_latest_stable_release_is_the_default(self):
        self.run_script(error="does this release have prebuilt assets?")
        self.release(STABLE)
        self.assertIn(f"Installed {STABLE}", self.run_script())
        self.assertIn(f"Kept {STABLE}", self.run_script("--nightly"))
        self.assertEqual((self.prefix / "current").readlink(), Path("releases") / TAG)
        self.run_script()
        self.assertEqual((self.prefix / "current").readlink(), Path("releases") / STABLE)
        for page in ({}, {"tag_name": "evidence-1"}, {"tag_name": STABLE, "prerelease": True}):
            (self.root / "latest").write_text(json.dumps(page))
            self.run_script(error="no published release")

    def test_no_bundle_then_bundle_for_the_same_tag(self):
        current = self.prefix / "current"
        for option in [("--no-bundle",), ("--bundle", "none")]:
            self.install(*option)
            self.assertFalse((current / "bundle").exists())
            self.assertNotIn("bundle-linux", (self.root / "requests").read_text())
        self.install("--bundle", "x86_64")
        self.assertTrue((current / "bundle/linux-x86_64/bundle.json").is_file())
        self.assertEqual(len(list((self.prefix / "releases").glob(".layerfs.*"))), 1)

    def test_complete_release_is_never_replaced(self):
        # A running machine has this folder mounted.
        self.install()
        original = self.cli.resolve(strict=True)
        for option in [(), ("--version", TAG), ("--no-bundle",)]:
            (self.root / "requests").write_text("")
            self.assertIn("(Linux bundle: x86_64)", self.install(*option))
            self.assertNotIn("/download/", (self.root / "requests").read_text())
            self.assertEqual(self.cli.resolve(strict=True), original)
        original.write_text("#!/bin/sh\nexit 1\n")
        self.assertIn("Before --prune", self.install())
        self.assertNotEqual(self.cli.resolve(strict=True), original)
        self.assertTrue((self.prefix / "current/bundle/linux-x86_64/bundle.json").is_file())
        self.assertTrue(original.exists())
        self.install("--prune")
        self.assertFalse(original.exists())
        self.assertTrue(self.cli.resolve(strict=True).is_file())

    def test_upgrade_keeps_older_releases_until_prune(self):
        self.install("--prune")
        self.assertFalse(self.prefix.exists())
        self.install()
        self.release(NEXT)
        output = self.install("--version", NEXT)
        self.assertIn(f"Kept {TAG}", output)
        unrelated = self.prefix / "releases/keep"
        unrelated.write_text("keep")
        # Back to a kept release, and forward again, without a download.
        for tag in (TAG, NEXT):
            (self.root / "requests").write_text("")
            self.install("--version", tag)
            self.assertEqual((self.root / "requests").read_text(), "")
            self.assertEqual((self.prefix / "current").readlink(), Path("releases") / tag)
        self.assertIn(f"Removed {TAG}", self.install("--prune"))
        self.assertEqual(sorted(p.name for p in (self.prefix / "releases").glob("[!.]*")), ["keep", NEXT])
        self.assertEqual(len(list((self.prefix / "releases").glob(".layerfs.*"))), 1)
        self.assertTrue(self.cli.resolve(strict=True).is_file())

    def test_pagination_and_shasum_without_gnu_coreutils(self):
        self.linux_version("Linux version 6.6")
        (self.root / "page-1").rename(self.root / "page-2")
        (self.root / "page-1").write_text(json.dumps([{"tag_name": "v1", "prerelease": False}] * 10, indent=2))
        tools = ["awk", "cat", "cp", "gzip", "ln", "mkdir", "mktemp", "mv", "readlink", "rm", "shasum", "tar"]
        for program in tools:
            (self.tools / program).symlink_to(shutil.which(program))
        self.env["PATH"] = str(self.tools)
        self.assertIsNone(shutil.which("sha256sum", path=self.env["PATH"]))
        self.assertIsNone(shutil.which("realpath", path=self.env["PATH"]))
        self.assertIn(TAG, self.install())
        self.assertIn("page=2", (self.root / "requests").read_text())

    def test_missing_and_duplicate_checksums_are_refused(self):
        sums = self.root / TAG / "SHA256SUMS"
        entries = sums.read_text()
        for invalid in ("", entries + entries):
            sums.write_text(invalid)
            self.install(error="missing or ambiguous SHA256")
            self.assertFalse(self.cli.is_symlink())

    def test_macos_and_arm_linux(self):
        for system, cpu, arch in [
            ("Darwin", "arm64", "aarch64"),
            ("Darwin", "x86_64", "x86_64"),
            ("Linux", "aarch64", "aarch64"),
        ]:
            with self.subTest(system=system, cpu=cpu):
                self.env.update(
                    SYSTEM=system,
                    CPU=cpu,
                    LAYERFS_CALLER="user_test",
                    PATH=f"{self.cli.parent}:{self.tools}:{os.defpath}",
                )
                self.release(TAG, system.lower(), arch)
                output = self.install("--bundle", "auto")
                self.assertNotIn("export ", output)
                self.assertEqual("DOCKER-USER" in output, system == "Linux")
                self.assertTrue((self.prefix / f"current/bundle/linux-{arch}/bundle.json").exists())

    def test_stable_tag_fork_prefix_and_uninstall(self):
        self.env["REPO"] = "example/fork"
        prefix = self.home / "custom prefix"
        self.release("v2.0.0")
        self.install("--version", "v2.0.0", "--repo", self.env["REPO"], "--prefix", str(prefix))
        self.assertNotIn("api.github.com", (self.root / "requests").read_text())
        self.assertEqual(self.cli.readlink(), prefix / "current/bin/layerfs")
        data = self.home / ".layerfs"
        data.write_text("data")
        unrelated = prefix / "releases/keep"
        unrelated.write_text("keep")
        self.install("--prefix", str(prefix), "--uninstall")
        self.assertFalse(self.cli.is_symlink())
        self.assertFalse((prefix / "current").is_symlink())
        self.assertEqual(list((prefix / "releases").iterdir()), [unrelated])
        self.assertEqual(data.read_text(), "data")

    def test_bad_upgrade_keeps_previous_until_good_version(self):
        self.install()
        original = self.cli.resolve(strict=True)
        for platform in ["linux", "bundle-linux"]:
            self.release(NEXT)
            (self.root / NEXT / f"layerfs-{NEXT}-{platform}-x86_64.tar.gz").write_bytes(b"tamper")
            self.install("--version", NEXT, error="SHA256 mismatch")
            self.assertEqual(self.cli.resolve(strict=True), original)
        self.release(NEXT, broken=True)
        self.install("--version", NEXT, error="failed its version check")
        self.assertEqual(self.cli.resolve(strict=True), original)
        self.assertFalse((self.prefix / "releases" / NEXT).exists())
        self.release(NEXT)
        self.install("--version", NEXT)
        self.assertEqual(subprocess.check_output([self.cli, "--version"], text=True, timeout=5).strip(), NEXT)
        self.assertTrue(original.is_file())
        self.assertEqual((self.prefix / "current").readlink(), Path("releases") / NEXT)

    def test_unmanaged_binary_is_never_replaced(self):
        self.cli.parent.mkdir(parents=True)
        self.cli.write_text("other")
        self.install(error="refusing to replace")
        self.install("--uninstall")
        self.assertEqual(self.cli.read_text(), "other")

    def test_interrupted_switch_keeps_current_command(self):
        self.install()
        original = self.cli.resolve(strict=True)
        self.release(NEXT)
        self.stub("mv", 'case $3 in */current) echo "cannot switch" >&2; exit 1;; esac\nexec /bin/mv "$2" "$3"')
        self.install("--version", NEXT, error="cannot switch")
        self.assertEqual(self.cli.resolve(strict=True), original)
        self.assertEqual(subprocess.check_output([self.cli, "--version"], text=True, timeout=5).strip(), TAG)

    def test_wsl_rejects_mounted_drive_before_download(self):
        self.linux_version("Linux version 6.6 Microsoft-standard-WSL2")
        if sys.platform == "darwin":
            self.stub("realpath", 'echo "$3"')
        self.install("--prefix", "/mnt/c/example", error="WSL2")
        self.env["LAYERFS_ROOT"] = "/mnt/c/data"
        self.install(error="WSL2")
        self.assertFalse((self.root / "requests").exists())

    def test_what_the_installer_did_not_make_is_refused(self):
        releases = self.prefix / "releases"
        for name in ("folder", "marker", "current"):
            with self.subTest(name):
                other = releases / ".layerfs.abcdefgh"
                other.mkdir(parents=True)
                (other / "mine").write_text("mine")
                if name == "folder":
                    (releases / TAG).mkdir()
                    (releases / TAG / "mine").write_text("mine")
                else:
                    (releases / TAG).symlink_to(other.name)
                if name == "current":
                    (self.prefix / "current").symlink_to(f"releases/{TAG}")
                    self.install(error="unmanaged")
                    self.install("--uninstall", error="unmanaged")
                else:
                    self.install(error="refusing to replace")
                self.assertEqual((other / "mine").read_text(), "mine")
                self.assertTrue((releases / TAG).exists())
                shutil.rmtree(self.prefix)

    def test_lock_and_leftovers_of_a_killed_install(self):
        self.install()
        lock = self.prefix / ".layerfs-install.lock"
        lock.mkdir()
        for option in ((), ("--prune",), ("--uninstall",)):
            self.install(*option, error=f"delete {lock}")
        self.assertTrue(lock.exists())
        self.assertTrue(self.cli.resolve(strict=True).is_file())
        lock.rmdir()
        leftover = self.prefix / "releases/.layerfs.abcdefgh"
        leftover.mkdir()
        self.install("--prune")
        self.assertFalse(leftover.exists())
        self.assertTrue(self.cli.resolve(strict=True).is_file())
        self.install("--uninstall")
        self.assertFalse(self.prefix.exists())
        self.assertFalse(self.cli.is_symlink())

    def test_incomplete_archives_leave_nothing(self):
        for platform, missing in [
            ("linux", "bin/layerfs-daemon"),
            ("linux", "bin/layerfs-sandbox-helper"),
            ("bundle-linux", "bundle/linux-x86_64/bundle.json"),
            ("bundle-linux", "bundle/linux-x86_64/sandbox-image.tar"),
        ]:
            with self.subTest(missing):
                self.release(TAG, missing=missing)
                self.install(error="lacks" if platform == "linux" else "incomplete")
                self.assertFalse(self.cli.is_symlink())
                self.assertEqual(list((self.prefix / "releases").iterdir()), [])

    def test_prefix_spelling_and_folders_deleted_by_hand(self):
        prefix = self.home / "custom"
        self.install("--prefix", f"{prefix}/")
        self.install("--prefix", str(prefix))
        self.assertEqual(self.cli.readlink(), prefix / "current/bin/layerfs")
        shutil.rmtree(prefix / "releases")
        self.install("--prune", "--prefix", str(prefix), error="no current release")
        self.install("--prefix", str(prefix))
        self.assertTrue(self.cli.resolve(strict=True).is_file())
        shutil.rmtree(prefix)
        self.install("--uninstall", "--prefix", str(prefix))
        self.assertFalse(self.cli.is_symlink())
        self.assertFalse(prefix.exists())

    def test_rosetta_shell_gets_the_arm_build(self):
        self.stub("sysctl", '[ "$2" = sysctl.proc_translated ] && echo 1')
        self.env["SYSTEM"] = "Darwin"
        self.release(TAG, "darwin", "aarch64")
        self.install()
        self.assertTrue((self.prefix / "current/bundle/linux-aarch64/bundle.json").is_file())

    def test_argument_validation(self):
        self.assertIn("--bundle", self.install("--help"))
        self.install("--bundle", "invalid", error="--bundle must be")
        self.install("--bundle", "aarch64", error="needs the x86_64 bundle")
        self.install("--version", "../other", error="invalid release tag")
        self.run_script("--nightly", "--version", TAG, error="not both")
        self.install("--prefix", error="needs a value")
        self.install("--prefix", "--no-bundle", error="needs a value")
        self.install("--repo", "bad/repo/url", error="owner/repo")
        self.assertFalse((self.root / "requests").exists())


if __name__ == "__main__":
    unittest.main()
