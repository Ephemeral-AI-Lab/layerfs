"""Unit tests for skills/develop-in-layerfs/examples/sync_main.py."""

from __future__ import annotations

import contextlib
import importlib.util
import io
import json
import os
from pathlib import Path
import shutil
import stat
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parent.parent
SYNC_MAIN_PATH = ROOT / "skills" / "develop-in-layerfs" / "examples" / "sync_main.py"

SPEC = importlib.util.spec_from_file_location("sync_main", SYNC_MAIN_PATH)
assert SPEC and SPEC.loader
sync_main = importlib.util.module_from_spec(SPEC)
sys.modules["sync_main"] = sync_main
SPEC.loader.exec_module(sync_main)


def git(repo: Path, *args: str) -> str:
    env = {
        **os.environ,
        "GIT_AUTHOR_NAME": "Test User",
        "GIT_AUTHOR_EMAIL": "test@example.com",
        "GIT_COMMITTER_NAME": "Test User",
        "GIT_COMMITTER_EMAIL": "test@example.com",
    }
    proc = subprocess.run(
        ["git", "-C", str(repo), *args],
        capture_output=True,
        text=True,
        env=env,
        check=False,
    )
    if proc.returncode != 0:
        raise AssertionError(f"git {' '.join(args)} failed: {proc.stderr or proc.stdout}")
    return proc.stdout.strip()


def init_repo(path: Path) -> None:
    path.mkdir(parents=True, exist_ok=True)
    git(path, "init", "-b", "main")
    git(path, "config", "core.filemode", "true")


def commit_all(repo: Path, message: str) -> str:
    git(repo, "add", "-A")
    git(repo, "commit", "-m", message)
    return git(repo, "rev-parse", "HEAD")


def make_fake_layerfs(script_path: Path, state_dir: Path, *, mode: str = "exact") -> None:
    """Create a strict fake `layerfs` CLI enforcing control/engine contracts."""
    code = f"""#!/usr/bin/env python3
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys

STATE = Path({str(state_dir)!r})
MODE = {mode!r}
REPO = Path(os.environ["FAKE_LAYERFS_GIT"])
TARGET_SHA = os.environ["FAKE_LAYERFS_NEW_SHA"]
HEAD = os.environ.get("FAKE_LAYERFS_HEAD", "a" * 64)
LOG = STATE / "calls.jsonl"
BRANCH_DIR = STATE / "tree"
OCTAL4 = re.compile(r"^[0-7]{{4}}$")


def strip_flags(argv):
    out = []
    skip = False
    for tok in argv:
        if skip:
            skip = False
            continue
        if tok == "--caller":
            skip = True
            continue
        if tok == "--json":
            continue
        out.append(tok)
    return out


def log_call(argv):
    LOG.parent.mkdir(parents=True, exist_ok=True)
    with LOG.open("a", encoding="utf-8") as fh:
        fh.write(json.dumps(argv) + "\\n")


def extract_commit(dest, sha):
    if dest.exists():
        shutil.rmtree(dest)
    dest.mkdir(parents=True, exist_ok=True)
    arc = subprocess.Popen(
        ["git", "-C", str(REPO), "archive", "--format=tar", sha],
        stdout=subprocess.PIPE,
    )
    tar = subprocess.Popen(["tar", "-xp", "-C", str(dest)], stdin=arc.stdout)
    arc.stdout.close()
    assert tar.wait() == 0
    assert arc.wait() == 0


def parse_opt(args, flag):
    if flag in args:
        return args[args.index(flag) + 1]
    return None


def main():
    raw = sys.argv[1:]
    log_call(raw)
    args = strip_flags(raw)
    if args[:2] == ["branch", "get"]:
        if MODE == "null_head":
            print(json.dumps({{"commit": None}}))
            return 0
        print(json.dumps({{"commit": HEAD}}))
        return 0
    if args[:2] == ["branch", "fork"]:
        at = parse_opt(args, "--at")
        assert at == HEAD, f"fork --at mismatch: {{at}} != {{HEAD}}"
        extract_commit(BRANCH_DIR, os.environ["FAKE_LAYERFS_OLD_SHA"])
        print(f"commit  {{HEAD[:14]}}")
        return 0
    if args[:2] == ["file", "apply"]:
        if MODE == "exit3_apply":
            print("interrupted", file=sys.stderr)
            return 3
        patch_file = parse_opt(args, "--patch")
        from_file = parse_opt(args, "--from")
        if patch_file:
            data = Path(patch_file).read_bytes()
            if len(data) > 1024 * 1024:
                print("layerfs: patch exceeds 1 MiB", file=sys.stderr)
                return 2
            proc = subprocess.run(
                [
                    "git", "-C", str(BRANCH_DIR),
                    "apply", "--whitespace=nowarn", "-p1", str(patch_file),
                ],
                capture_output=True,
                check=False,
            )
            if proc.returncode != 0:
                print(proc.stderr.decode("utf-8", errors="replace"), file=sys.stderr)
                return 125
            print("commit  " + "b" * 14)
            return 0
        if from_file:
            ops = json.loads(Path(from_file).read_text(encoding="utf-8"))
            for op in ops:
                assert op["op"] == "chmod", f"unexpected op: {{op}}"
                m = op["mode"]
                if not isinstance(m, str) or not OCTAL4.match(m):
                    print(
                        f"`mode` is octal text of four digits, 0000 to 7777; not {{m!r}}",
                        file=sys.stderr,
                    )
                    return 125
                target = BRANCH_DIR / op["path"].lstrip("/")
                os.chmod(target, int(m, 8))
            print("commit  " + "c" * 14)
            return 0
        print("missing --patch or --from", file=sys.stderr)
        return 2
    if args[:2] == ["file", "write"]:
        rel = args[4].lstrip("/")
        from_file = parse_opt(args, "--from")
        mode_str = parse_opt(args, "--mode")
        assert mode_str is not None and OCTAL4.match(mode_str), f"bad --mode: {{mode_str!r}}"
        dest = BRANCH_DIR / rel
        if dest.exists() and dest.is_dir():
            print(f"IsDirectory: {{rel}}", file=sys.stderr)
            return 125
        for parent in dest.parents:
            if parent == BRANCH_DIR:
                break
            if parent.exists() and not parent.is_dir():
                print(f"NotDirectory: {{parent}}", file=sys.stderr)
                return 125
        dest.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(from_file, dest)
        os.chmod(dest, int(mode_str, 8))
        print("commit  " + "d" * 14)
        return 0
    if args[:2] == ["file", "rm"]:
        rel = args[4].lstrip("/")
        recursive = "--recursive" in args
        target = BRANCH_DIR / rel
        if not (target.exists() or target.is_symlink()):
            print(f"NotFound: {{rel}}", file=sys.stderr)
            return 125
        if target.is_dir() and not target.is_symlink():
            if not recursive:
                print(f"IsDirectory: {{rel}}", file=sys.stderr)
                return 125
            shutil.rmtree(target)
        else:
            target.unlink()
        print("commit  " + "e" * 14)
        return 0
    if args[:2] == ["project", "export"]:
        dest = Path(args[3])
        if MODE == "corrupt_content":
            extract_commit(dest, TARGET_SHA)
            (dest / "corrupt.txt").write_text("mismatch\\n", encoding="utf-8")
        elif MODE == "corrupt_mode":
            extract_commit(dest, TARGET_SHA)
            os.chmod(dest / "script.sh", 0o644)
        elif MODE == "export_0755":
            shutil.copytree(BRANCH_DIR, dest, symlinks=True)
            os.chmod(dest / "run.sh", 0o755)
        else:
            shutil.copytree(BRANCH_DIR, dest, symlinks=True)
        print("exported")
        return 0
    if args[:2] == ["branch", "publish"]:
        exp = parse_opt(args, "--expected")
        assert exp == HEAD, f"publish --expected mismatch: {{exp}} != {{HEAD}}"
        print("commit  " + "f" * 14)
        return 0
    print(f"unexpected fake layerfs args: {{raw}}", file=sys.stderr)
    return 2


if __name__ == "__main__":
    sys.exit(main())
"""
    script_path.write_text(code, encoding="utf-8")
    os.chmod(script_path, 0o755)


def read_calls(state_dir: Path) -> list[list[str]]:
    log = state_dir / "calls.jsonl"
    if not log.exists():
        return []
    return [json.loads(line) for line in log.read_text(encoding="utf-8").splitlines() if line]


class SyncMainUnitTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory(prefix="test-sync-main-")
        self.root = Path(self.tmp.name)

    def tearDown(self) -> None:
        self.tmp.cleanup()

    def _run_main(
        self, argv: list[str], env_extra: dict[str, str] | None = None
    ) -> tuple[int, str, str]:
        old_env = os.environ.copy()
        if env_extra:
            os.environ.update(env_extra)
        out = io.StringIO()
        err = io.StringIO()
        try:
            with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
                code = sync_main.main(argv)
        finally:
            os.environ.clear()
            os.environ.update(old_env)
        return code, out.getvalue(), err.getvalue()

    def test_multi_file_chunking_under_750_kib(self) -> None:
        repo = self.root / "repo"
        init_repo(repo)
        for i in range(6):
            (repo / f"file_{i}.txt").write_text(f"base {i}\n", encoding="utf-8")
        old_sha = commit_all(repo, "base")

        payload = ("x" * 179 + "\n") * 1024
        for i in range(6):
            (repo / f"file_{i}.txt").write_text(payload, encoding="utf-8")
        new_sha = commit_all(repo, "grow")

        plan = sync_main.build_plan(repo, old_sha, new_sha, sync_main.DEFAULT_MAX_CHUNK_BYTES)
        self.assertGreater(sum(len(c) for c in plan.text_chunks), 1024 * 1024)
        self.assertGreaterEqual(len(plan.text_chunks), 2)
        for chunk in plan.text_chunks:
            self.assertLessEqual(len(chunk), sync_main.DEFAULT_MAX_CHUNK_BYTES)
            self.assertTrue(chunk.startswith(b"diff --git "))

        state = self.root / "state"
        fake = self.root / "fake-layerfs"
        make_fake_layerfs(fake, state)
        code, out, err = self._run_main(
            [
                "--git", str(repo),
                "--project", "src/demo",
                "--caller", "test_caller",
                "--old", old_sha,
                "--new", new_sha,
                "--branch", "sync-chunks",
                "--publish",
                "--layerfs", str(fake),
            ],
            {
                "FAKE_LAYERFS_GIT": str(repo),
                "FAKE_LAYERFS_OLD_SHA": old_sha,
                "FAKE_LAYERFS_NEW_SHA": new_sha,
                "FAKE_LAYERFS_HEAD": "1" * 64,
            },
        )
        self.assertEqual(code, 0, msg=err)
        self.assertIn("verified and published", out)
        calls = read_calls(state)
        self.assertEqual(
            len([c for c in calls if c[:2] == ["file", "apply"]]),
            len(plan.text_chunks),
        )
        self.assertEqual(len([c for c in calls if c[:2] == ["branch", "publish"]]), 1)

    def test_oversized_diff_and_oversized_blobs_fallback(self) -> None:
        repo = self.root / "repo"
        init_repo(repo)
        big_text = ("b" * 99 + "\n") * 11000  # ~1.05 MiB
        (repo / "keep_mod.txt").write_text("old\n", encoding="utf-8")
        (repo / "tiny_edit_big.txt").write_text(big_text, encoding="utf-8")
        (repo / "grow_past_1m.txt").write_text(("g" * 99 + "\n") * 9600, encoding="utf-8")
        (repo / "drop_big.txt").write_text(("d" * 99 + "\n") * 8000, encoding="utf-8")
        (repo / "small.txt").write_text("a\n", encoding="utf-8")
        old_sha = commit_all(repo, "base")

        (repo / "add_big.txt").write_text(("n" * 99 + "\n") * 8200, encoding="utf-8")
        os.chmod(repo / "add_big.txt", 0o755)
        (repo / "keep_mod.txt").write_text(("m" * 99 + "\n") * 8200, encoding="utf-8")
        (repo / "tiny_edit_big.txt").write_text(big_text + "one line\n", encoding="utf-8")
        (repo / "grow_past_1m.txt").write_text(("g" * 99 + "\n") * 11000, encoding="utf-8")
        (repo / "drop_big.txt").unlink()
        (repo / "small.txt").write_text("a\nb\n", encoding="utf-8")
        new_sha = commit_all(repo, "big changes")

        plan = sync_main.build_plan(repo, old_sha, new_sha, sync_main.DEFAULT_MAX_CHUNK_BYTES)
        self.assertEqual(len(plan.text_chunks), 1)
        self.assertIn(b"small.txt", plan.text_chunks[0])
        self.assertEqual(
            sorted(plan.fallback_writes),
            [
                ("add_big.txt", 0o755),
                ("grow_past_1m.txt", 0o644),
                ("keep_mod.txt", 0o644),
                ("tiny_edit_big.txt", 0o644),
            ],
        )
        self.assertEqual(plan.fallback_deletes, ["drop_big.txt"])

        state = self.root / "state"
        fake = self.root / "fake-layerfs"
        make_fake_layerfs(fake, state)
        code, _out, err = self._run_main(
            [
                "--git", str(repo),
                "--project", "src/demo",
                "--caller", "test_caller",
                "--old", old_sha,
                "--new", new_sha,
                "--branch", "sync-big",
                "--layerfs", str(fake),
            ],
            {
                "FAKE_LAYERFS_GIT": str(repo),
                "FAKE_LAYERFS_OLD_SHA": old_sha,
                "FAKE_LAYERFS_NEW_SHA": new_sha,
            },
        )
        self.assertEqual(code, 0, msg=err)
        calls = read_calls(state)
        self.assertFalse(any(c[:2] == ["branch", "publish"] for c in calls))
        self.assertEqual(
            sorted(c[4] for c in calls if c[:2] == ["file", "write"]),
            ["/add_big.txt", "/grow_past_1m.txt", "/keep_mod.txt", "/tiny_edit_big.txt"],
        )
        self.assertEqual(
            [c[4] for c in calls if c[:2] == ["file", "rm"]],
            ["/drop_big.txt"],
        )

    def test_context_external_non_utf8_old_blob_falls_back(self) -> None:
        repo = self.root / "repo"
        init_repo(repo)
        # Non-UTF-8 byte far away from the edited tail line (outside 3-line context).
        (repo / "latin.txt").write_bytes(b"caf\xe9\n" + b"line\n" * 20 + b"tail\n")
        old_sha = commit_all(repo, "base")
        (repo / "latin.txt").write_bytes(b"caf\xe9\n" + b"line\n" * 20 + b"tail2\n")
        new_sha = commit_all(repo, "edit tail")

        plan = sync_main.build_plan(repo, old_sha, new_sha, sync_main.DEFAULT_MAX_CHUNK_BYTES)
        self.assertEqual(plan.text_chunks, [])
        self.assertEqual(plan.fallback_writes, [("latin.txt", 0o644)])

    def test_binary_add_modify_delete(self) -> None:
        repo = self.root / "repo"
        init_repo(repo)
        (repo / "mod.bin").write_bytes(b"\x00\x01\x02\x03")
        (repo / "gone.bin").write_bytes(b"\xff\x00\xfe")
        old_sha = commit_all(repo, "base")

        (repo / "new.bin").write_bytes(b"\x89PNG\r\n\x1a\n\x00\x00")
        os.chmod(repo / "new.bin", 0o755)
        (repo / "mod.bin").write_bytes(b"\x00\x01\x02\x03\x04\x05")
        (repo / "gone.bin").unlink()
        new_sha = commit_all(repo, "binary ops")

        plan = sync_main.build_plan(repo, old_sha, new_sha, sync_main.DEFAULT_MAX_CHUNK_BYTES)
        self.assertEqual(plan.text_chunks, [])
        self.assertEqual(sorted(plan.binary_writes), [("mod.bin", 0o644), ("new.bin", 0o755)])
        self.assertEqual(plan.binary_deletes, ["gone.bin"])

        state = self.root / "state"
        fake = self.root / "fake-layerfs"
        make_fake_layerfs(fake, state)
        code, _out, err = self._run_main(
            [
                "--git", str(repo),
                "--project", "src/demo",
                "--caller", "test_caller",
                "--old", old_sha,
                "--new", new_sha,
                "--branch", "sync-bin",
                "--publish",
                "--layerfs", str(fake),
            ],
            {
                "FAKE_LAYERFS_GIT": str(repo),
                "FAKE_LAYERFS_OLD_SHA": old_sha,
                "FAKE_LAYERFS_NEW_SHA": new_sha,
            },
        )
        self.assertEqual(code, 0, msg=err)
        self.assertEqual((state / "tree" / "new.bin").read_bytes(), b"\x89PNG\r\n\x1a\n\x00\x00")
        self.assertEqual(stat.S_IMODE((state / "tree" / "new.bin").stat().st_mode), 0o755)
        self.assertFalse((state / "tree" / "gone.bin").exists())

    def test_chmod_octal_text_and_batching_and_special_paths(self) -> None:
        repo = self.root / "repo"
        init_repo(repo)
        (repo / "only_exec.sh").write_text("#!/bin/sh\necho hi\n", encoding="utf-8")
        (repo / "only_plain.sh").write_text("#!/bin/sh\necho bye\n", encoding="utf-8")
        os.chmod(repo / "only_plain.sh", 0o755)
        (repo / "both.sh").write_text("#!/bin/sh\necho old\n", encoding="utf-8")
        special = repo / "dir a b" / 'c => "d"\\t.txt'
        special.parent.mkdir(parents=True)
        special.write_text("hi\n", encoding="utf-8")
        quoted = repo / 'q"u\tote.txt'
        quoted.write_text("old\n", encoding="utf-8")
        newline_path = repo / "nl\nname\a.txt"
        newline_path.write_text("old nl\n", encoding="utf-8")
        for i in range(501):
            (repo / f"m_{i:03d}.sh").write_text("#!/bin/sh\n", encoding="utf-8")
        old_sha = commit_all(repo, "base")

        os.chmod(repo / "only_exec.sh", 0o755)
        os.chmod(repo / "only_plain.sh", 0o644)
        (repo / "both.sh").write_text("#!/bin/sh\necho new\n", encoding="utf-8")
        os.chmod(repo / "both.sh", 0o755)
        os.chmod(special, 0o755)
        quoted.write_text("new\n", encoding="utf-8")
        newline_path.write_text("new nl\n", encoding="utf-8")
        (repo / "empty.txt").write_bytes(b"")
        for i in range(501):
            os.chmod(repo / f"m_{i:03d}.sh", 0o755)
        new_sha = commit_all(repo, "modes and quoted")

        plan = sync_main.build_plan(repo, old_sha, new_sha, sync_main.DEFAULT_MAX_CHUNK_BYTES)
        self.assertEqual(plan.text_chunks, [])
        self.assertEqual(len(plan.chmod_ops), 504)
        self.assertIn(('dir a b/c => "d"\\t.txt', 0o755), plan.chmod_ops)
        self.assertIn(("only_exec.sh", 0o755), plan.chmod_ops)
        self.assertIn(("only_plain.sh", 0o644), plan.chmod_ops)
        self.assertEqual(
            sorted(plan.fallback_writes),
            [
                ("both.sh", 0o755),
                ("empty.txt", 0o644),
                ("nl\nname\a.txt", 0o644),
                ('q"u\tote.txt', 0o644),
            ],
        )

        state = self.root / "state"
        fake = self.root / "fake-layerfs"
        make_fake_layerfs(fake, state)
        code, _out, err = self._run_main(
            [
                "--git", str(repo),
                "--project", "src/demo",
                "--caller", "test_caller",
                "--old", old_sha,
                "--new", new_sha,
                "--branch", "sync-modes",
                "--publish",
                "--layerfs", str(fake),
            ],
            {
                "FAKE_LAYERFS_GIT": str(repo),
                "FAKE_LAYERFS_OLD_SHA": old_sha,
                "FAKE_LAYERFS_NEW_SHA": new_sha,
            },
        )
        self.assertEqual(code, 0, msg=err)
        calls = read_calls(state)
        chmod_calls = [c for c in calls if c[:2] == ["file", "apply"] and "--from" in c]
        self.assertEqual(len(chmod_calls), 2)
        self.assertEqual(stat.S_IMODE((state / "tree" / "only_exec.sh").stat().st_mode), 0o755)
        self.assertEqual(stat.S_IMODE((state / "tree" / "only_plain.sh").stat().st_mode), 0o644)
        self.assertEqual((state / "tree" / 'q"u\tote.txt').read_text(encoding="utf-8"), "new\n")

    def test_file_dir_replacement_ordering(self) -> None:
        repo = self.root / "repo"
        init_repo(repo)
        (repo / "d2f" / "inner.txt").parent.mkdir(parents=True)
        (repo / "d2f" / "inner.txt").write_text("old inner\n", encoding="utf-8")
        (repo / "f2d").write_text("old file\n", encoding="utf-8")
        old_sha = commit_all(repo, "base")

        shutil.rmtree(repo / "d2f")
        (repo / "d2f").write_text("now file\n", encoding="utf-8")
        (repo / "f2d").unlink()
        (repo / "f2d" / "child.txt").parent.mkdir(parents=True)
        (repo / "f2d" / "child.txt").write_text("now dir\n", encoding="utf-8")
        new_sha = commit_all(repo, "replace")

        state = self.root / "state"
        fake = self.root / "fake-layerfs"
        make_fake_layerfs(fake, state)
        code, _out, err = self._run_main(
            [
                "--git", str(repo),
                "--project", "src/demo",
                "--caller", "test_caller",
                "--old", old_sha,
                "--new", new_sha,
                "--branch", "sync-replace",
                "--publish",
                "--layerfs", str(fake),
            ],
            {
                "FAKE_LAYERFS_GIT": str(repo),
                "FAKE_LAYERFS_OLD_SHA": old_sha,
                "FAKE_LAYERFS_NEW_SHA": new_sha,
            },
        )
        self.assertEqual(code, 0, msg=err)
        self.assertTrue((state / "tree" / "d2f").is_file())
        self.assertTrue((state / "tree" / "f2d" / "child.txt").is_file())
        rm_calls = [c for c in read_calls(state) if c[:2] == ["file", "rm"]]
        self.assertTrue(any(c[4] == "/d2f" and "--recursive" in c for c in rm_calls))
        self.assertTrue(any(c[4] == "/f2d" for c in rm_calls))

    def test_rename_end_to_end_and_bare_cr_in_hunk(self) -> None:
        repo = self.root / "repo"
        init_repo(repo)
        (repo / "old_name.txt").write_text("moved\n", encoding="utf-8")
        (repo / "cr.txt").write_bytes(b"top\n\nbottom\n")
        old_sha = commit_all(repo, "base")
        git(repo, "mv", "old_name.txt", "new_name.txt")
        (repo / "cr.txt").write_bytes(b"top\rdiff --git a/fake b/fake\n\nbottom\n")
        new_sha = commit_all(repo, "rename and cr")

        # Hardened git config overrides must also survive color.ui=always / suppressBlankEmpty.
        git(repo, "config", "color.ui", "always")
        git(repo, "config", "diff.suppressBlankEmpty", "true")

        plan = sync_main.build_plan(repo, old_sha, new_sha, sync_main.DEFAULT_MAX_CHUNK_BYTES)
        self.assertEqual(len(plan.text_chunks), 1)
        self.assertIn(b"--- /dev/null", plan.text_chunks[0])
        self.assertIn(b"+++ /dev/null", plan.text_chunks[0])

        state = self.root / "state"
        fake = self.root / "fake-layerfs"
        make_fake_layerfs(fake, state)
        code, _out, err = self._run_main(
            [
                "--git", str(repo),
                "--project", "src/demo",
                "--caller", "test_caller",
                "--old", old_sha,
                "--new", new_sha,
                "--branch", "sync-rename",
                "--publish",
                "--layerfs", str(fake),
            ],
            {
                "FAKE_LAYERFS_GIT": str(repo),
                "FAKE_LAYERFS_OLD_SHA": old_sha,
                "FAKE_LAYERFS_NEW_SHA": new_sha,
            },
        )
        self.assertEqual(code, 0, msg=err)
        self.assertFalse((state / "tree" / "old_name.txt").exists())
        self.assertTrue((state / "tree" / "new_name.txt").exists())

    def test_symlink_add_modify_delete_and_typechange(self) -> None:
        # Symlink add -> refused.
        r1 = self.root / "r1"
        init_repo(r1)
        (r1 / "target.txt").write_text("hi\n", encoding="utf-8")
        old1 = commit_all(r1, "base")
        os.symlink("target.txt", r1 / "link.txt")
        new1 = commit_all(r1, "add symlink")
        with self.assertRaises(sync_main.SyncError) as ctx:
            sync_main.build_plan(r1, old1, new1, sync_main.DEFAULT_MAX_CHUNK_BYTES)
        self.assertIn("120000", str(ctx.exception))

        # Symlink modify -> refused.
        (r1 / "link.txt").unlink()
        os.symlink("other.txt", r1 / "link.txt")
        new1b = commit_all(r1, "modify symlink")
        with self.assertRaises(sync_main.SyncError) as ctx:
            sync_main.build_plan(r1, new1, new1b, sync_main.DEFAULT_MAX_CHUNK_BYTES)
        self.assertIn("symlink modification", str(ctx.exception))

        # Symlink delete -> fallback delete (single file rm).
        (r1 / "link.txt").unlink()
        new1c = commit_all(r1, "delete symlink")
        plan_del = sync_main.build_plan(r1, new1b, new1c, sync_main.DEFAULT_MAX_CHUNK_BYTES)
        self.assertEqual(plan_del.fallback_deletes, ["link.txt"])
        self.assertEqual(plan_del.fallback_writes, [])

        # Symlink -> regular file typechange -> delete first, then write regular file.
        (r1 / "tc").symlink_to("target.txt")
        tc_old = commit_all(r1, "add tc symlink")
        (r1 / "tc").unlink()
        (r1 / "tc").write_text("regular now\n", encoding="utf-8")
        tc_new = commit_all(r1, "typechange tc")
        plan_tc = sync_main.build_plan(r1, tc_old, tc_new, sync_main.DEFAULT_MAX_CHUNK_BYTES)
        self.assertEqual(plan_tc.fallback_deletes, ["tc"])
        self.assertEqual(plan_tc.fallback_writes, [("tc", 0o644)])

    def test_verify_under_restrictive_umask_0077(self) -> None:
        repo = self.root / "repo"
        init_repo(repo)
        (repo / "run.sh").write_text("#!/bin/sh\necho ok\n", encoding="utf-8")
        os.chmod(repo / "run.sh", 0o755)
        old_sha = commit_all(repo, "base")
        (repo / "run.sh").write_text("#!/bin/sh\necho ok2\n", encoding="utf-8")
        new_sha = commit_all(repo, "update")

        state = self.root / "state"
        fake = self.root / "fake-layerfs"
        make_fake_layerfs(fake, state, mode="export_0755")
        prev_umask = os.umask(0o077)
        try:
            code, _out, err = self._run_main(
                [
                    "--git", str(repo),
                    "--project", "src/demo",
                    "--caller", "test_caller",
                    "--old", old_sha,
                    "--new", new_sha,
                    "--branch", "sync-umask",
                    "--publish",
                    "--layerfs", str(fake),
                ],
                {
                    "FAKE_LAYERFS_GIT": str(repo),
                    "FAKE_LAYERFS_OLD_SHA": old_sha,
                    "FAKE_LAYERFS_NEW_SHA": new_sha,
                },
            )
        finally:
            os.umask(prev_umask)
        self.assertEqual(code, 0, msg=err)

    def test_abort_on_content_and_mode_mismatch_before_publish(self) -> None:
        repo = self.root / "repo"
        init_repo(repo)
        (repo / "script.sh").write_text("#!/bin/sh\necho hi\n", encoding="utf-8")
        old_sha = commit_all(repo, "base")
        os.chmod(repo / "script.sh", 0o755)
        new_sha = commit_all(repo, "chmod")

        for mode, needle in (
            ("corrupt_content", "corrupt.txt"),
            ("corrupt_mode", "Mode differs for script.sh"),
        ):
            state = self.root / f"state-{mode}"
            fake = self.root / f"fake-{mode}"
            make_fake_layerfs(fake, state, mode=mode)
            code, _out, err = self._run_main(
                [
                    "--git", str(repo),
                    "--project", "src/demo",
                    "--caller", "test_caller",
                    "--old", old_sha,
                    "--new", new_sha,
                    "--branch", f"sync-{mode}",
                    "--publish",
                    "--layerfs", str(fake),
                ],
                {
                    "FAKE_LAYERFS_GIT": str(repo),
                    "FAKE_LAYERFS_OLD_SHA": old_sha,
                    "FAKE_LAYERFS_NEW_SHA": new_sha,
                },
            )
            self.assertEqual(code, 1)
            self.assertIn("NOT publishing", err)
            self.assertIn(needle, err)
            self.assertFalse(any(c[:2] == ["branch", "publish"] for c in read_calls(state)))

    def test_guards_exit3_base_and_non_ff(self) -> None:
        repo = self.root / "repo"
        init_repo(repo)
        (repo / "a.txt").write_text("one\n", encoding="utf-8")
        old_sha = commit_all(repo, "base")
        (repo / "a.txt").write_text("two\n", encoding="utf-8")
        new_sha = commit_all(repo, "edit")

        # --publish with --base != main -> exit 2.
        code, _out, _err = self._run_main(
            [
                "--git", str(repo),
                "--project", "src/demo",
                "--caller", "test_caller",
                "--old", old_sha,
                "--new", new_sha,
                "--base", "dev",
                "--publish",
            ]
        )
        self.assertEqual(code, 2)

        # --base != main without --publish -> does not suggest --publish.
        state_base = self.root / "state-base"
        fake_base = self.root / "fake-base"
        make_fake_layerfs(fake_base, state_base)
        code, out, err = self._run_main(
            [
                "--git", str(repo),
                "--project", "src/demo",
                "--caller", "test_caller",
                "--old", old_sha,
                "--new", new_sha,
                "--base", "dev",
                "--branch", "sync-dev",
                "--layerfs", str(fake_base),
            ],
            {
                "FAKE_LAYERFS_GIT": str(repo),
                "FAKE_LAYERFS_OLD_SHA": old_sha,
                "FAKE_LAYERFS_NEW_SHA": new_sha,
            },
        )
        self.assertEqual(code, 0, msg=err)
        self.assertIn("--base is dev", out)
        self.assertNotIn("branch publish", out)

        # Non-fast-forward with --publish -> exit 1 before touching LayerFS.
        code, _out, err = self._run_main(
            [
                "--git", str(repo),
                "--project", "src/demo",
                "--caller", "test_caller",
                "--old", new_sha,
                "--new", old_sha,
                "--publish",
            ]
        )
        self.assertEqual(code, 1)
        self.assertIn("not a fast-forward descendant", err)

        # Null head commit from branch get -> exit 1.
        state_null = self.root / "state-null"
        fake_null = self.root / "fake-null"
        make_fake_layerfs(fake_null, state_null, mode="null_head")
        code, _out, err = self._run_main(
            [
                "--git", str(repo),
                "--project", "src/demo",
                "--caller", "test_caller",
                "--old", old_sha,
                "--new", new_sha,
                "--layerfs", str(fake_null),
            ],
            {
                "FAKE_LAYERFS_GIT": str(repo),
                "FAKE_LAYERFS_OLD_SHA": old_sha,
                "FAKE_LAYERFS_NEW_SHA": new_sha,
            },
        )
        self.assertEqual(code, 1)
        self.assertIn("no commit id", err)

        # Exit 3 during apply -> unknown-outcome message and created branch name.
        state_e3 = self.root / "state-e3"
        fake_e3 = self.root / "fake-e3"
        make_fake_layerfs(fake_e3, state_e3, mode="exit3_apply")
        code, _out, err = self._run_main(
            [
                "--git", str(repo),
                "--project", "src/demo",
                "--caller", "test_caller",
                "--old", old_sha,
                "--new", new_sha,
                "--branch", "sync-e3",
                "--layerfs", str(fake_e3),
            ],
            {
                "FAKE_LAYERFS_GIT": str(repo),
                "FAKE_LAYERFS_OLD_SHA": old_sha,
                "FAKE_LAYERFS_NEW_SHA": new_sha,
            },
        )
        self.assertEqual(code, 1)
        self.assertIn("outcome is unknown", err)
        self.assertIn("sync-e3", err)

        # --dry-run, up-to-date, and --max-chunk-bytes > 1 MiB.
        code, out, _err = self._run_main(
            [
                "--git", str(repo),
                "--project", "src/demo",
                "--old", old_sha,
                "--new", new_sha,
                "--dry-run",
            ]
        )
        self.assertEqual(code, 0)
        self.assertEqual(len(json.loads(out)["text_chunks"]), 1)

        code, out, _err = self._run_main(
            [
                "--git", str(repo),
                "--project", "src/demo",
                "--caller", "test_caller",
                "--old", new_sha,
                "--new", new_sha,
            ]
        )
        self.assertEqual(code, 0)
        self.assertIn("already up to date", out)

        code, _out, err = self._run_main(
            [
                "--git", str(repo),
                "--project", "src/demo",
                "--caller", "test_caller",
                "--old", old_sha,
                "--new", new_sha,
                "--max-chunk-bytes", str(1024 * 1024 + 1),
            ]
        )
        self.assertEqual(code, 2)
        self.assertIn("max-chunk-bytes", err)


if __name__ == "__main__":
    unittest.main()
