#!/usr/bin/env python3
"""Keep the skill mirrors identical to the skills under skills/.

Each skill is authored once, under skills/<name> (develop-in-layerfs,
contribute-to-layerfs and maintain-layerfs, which link to it, and
ephemeral-ai-lab-optimization-skill),
and shipped to the harnesses that read a folder of skills: .claude/skills/ and
.agents/skills/. Run this after any change under one of them.

    python3 tools/sync_skill_formats.py          # copy the skills to both mirrors
    python3 tools/sync_skill_formats.py --check  # exit 1 if a mirror differs

Python 3 standard library only.
"""

import argparse
import filecmp
import shutil
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SKILLS = ("develop-in-layerfs", "contribute-to-layerfs", "maintain-layerfs", "ephemeral-ai-lab-optimization-skill")
MIRROR_ROOTS = (ROOT / ".claude" / "skills", ROOT / ".agents" / "skills")
SKIP_DIRS = {"__pycache__"}
SKIP_NAMES = {".DS_Store"}
SKIP_SUFFIXES = {".pyc"}


def files_of(root):
    """Every file under root, as {relative POSIX path: path}."""
    found = {}
    if not root.is_dir():
        return found
    for path in sorted(root.rglob("*")):
        parts = path.relative_to(root).parts
        if any(part in SKIP_DIRS for part in parts):
            continue
        if path.name in SKIP_NAMES or path.suffix in SKIP_SUFFIXES:
            continue
        if path.is_file():
            found[path.relative_to(root).as_posix()] = path
    return found


def mode_of(path):
    return path.stat().st_mode & 0o777


def differences(source, mirror):
    """What keeps mirror from being an exact copy of the source skill."""
    source_files = files_of(source)
    mirror_files = files_of(mirror)
    problems = []
    for rel in sorted(source_files):
        if rel not in mirror_files:
            problems.append("missing " + rel)
            continue
        source, target = source_files[rel], mirror_files[rel]
        if not filecmp.cmp(source, target, shallow=False):
            problems.append("differs " + rel)
        elif mode_of(source) != mode_of(target):
            problems.append("mode " + rel)
    for rel in sorted(mirror_files):
        if rel not in source_files:
            problems.append("extra " + rel)
    return problems


def prune_empty_dirs(root):
    """Remove the folders a deletion left empty, deepest first."""
    dirs = [path for path in root.rglob("*") if path.is_dir()]
    for path in sorted(dirs, key=lambda item: len(item.parts), reverse=True):
        try:
            path.rmdir()
        except OSError:
            pass


def sync(source, mirror):
    """Make mirror an exact copy of the source skill; answer what changed."""
    source_files = files_of(source)
    mirror_files = files_of(mirror)
    mirror.mkdir(parents=True, exist_ok=True)
    copied = 0
    for rel, file in source_files.items():
        target = mirror / rel
        if target.is_file() and filecmp.cmp(file, target, shallow=False) and mode_of(file) == mode_of(target):
            continue
        target.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(file, target)
        shutil.copymode(file, target)
        copied += 1
    removed = 0
    for rel in sorted(mirror_files):
        if rel not in source_files:
            mirror_files[rel].unlink()
            removed += 1
    prune_empty_dirs(mirror)
    return copied, removed


def main(argv=None):
    parser = argparse.ArgumentParser(
        description="keep the .claude and .agents copies of the skills under skills/ identical"
    )
    parser.add_argument(
        "--check",
        action="store_true",
        help="report differences and exit 1 instead of copying",
    )
    args = parser.parse_args(argv)

    ok = True
    for skill in SKILLS:
        source = ROOT / "skills" / skill
        if not source.is_dir():
            print(f"error: {source.relative_to(ROOT)} is not a folder", file=sys.stderr)
            return 2
        for mirror in (root / skill for root in MIRROR_ROOTS):
            name = mirror.relative_to(ROOT).as_posix()
            if args.check:
                problems = differences(source, mirror)
                if problems:
                    ok = False
                    print(f"{name}: differs from skills/{skill}")
                    for problem in problems:
                        print("  " + problem)
                else:
                    print(f"{name}: in sync")
            else:
                copied, removed = sync(source, mirror)
                print(f"{name}: {copied} copied, {removed} removed")
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
