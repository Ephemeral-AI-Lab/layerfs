#!/usr/bin/env python3
"""Sync a LayerFS Branch from an upstream git commit without a host mount.

Splits text diffs at `diff --git ` boundaries into chunks <= 750 KiB so
`layerfs file apply --patch` stays safely below the 1 MiB CLI/engine cap
(Ephemeral-AI-Lab/layerfs#1986). Oversized single-file diffs, files whose
before/after content exceeds 1 MiB or fails UTF-8/NUL checks, empty-file
adds/deletes, mode+content changes, quoted/tab/newline paths, file/dir
replacements, symlink-to-regular typechanges, and binary files fall back to
`file rm` (before writes) and `file write --from` (with `--mode`). Mode-only
changes use JSON `chmod` ops with 4-digit octal text (`"0755"`, `"0644"`).

Before publishing (only with `--publish` on `--base main`), exports the
synced Branch and checks `diff -rq` (with `--no-dereference` when supported),
entry kinds/symlink targets, and regular-file executable bits (`0o111`)
against `git archive <S_new>` (skipping only root `.git`). Any mismatch
aborts without publishing. Note: `git archive` honors `.gitattributes`
`export-ignore` and `export-subst`.

Python 3 standard library only.
"""

from __future__ import annotations

import argparse
from dataclasses import dataclass, field
from datetime import datetime, timezone
import json
import os
from pathlib import Path
import re
import shlex
import stat
import subprocess
import sys
import tempfile

MAX_PATCH_CAP_BYTES = 1024 * 1024
DEFAULT_MAX_CHUNK_BYTES = 750 * 1024
DEFAULT_MAX_CHMOD_OPS = 500
REGULAR_MODES = {"100644", "100755"}
UNSUPPORTED_MODES = {"120000", "160000"}
GIT_DIFF_CONFIG = (
    "-c",
    "core.quotepath=false",
    "-c",
    "diff.noprefix=false",
    "-c",
    "diff.mnemonicPrefix=false",
    "-c",
    "diff.external=",
    "-c",
    "diff.suppressBlankEmpty=false",
    "-c",
    "diff.submodule=short",
    "-c",
    "diff.relative=false",
    "-c",
    "color.ui=false",
)
GIT_DIFF_FLAGS = ("--no-renames", "--no-color", "--no-textconv", "--no-ext-diff")
RAW_META_RE = re.compile(r"^:([0-7]{6}) ([0-7]{6}) [0-9a-f]+ [0-9a-f]+ ([A-Z][0-9]*)$")


class SyncError(RuntimeError):
    """Raised when sync planning, apply, verification, or publish fails."""


@dataclass(frozen=True)
class RawEntry:
    path: str
    old_mode: str
    new_mode: str
    status: str


@dataclass
class SyncPlan:
    old_sha: str
    new_sha: str
    max_chunk_bytes: int
    text_chunks: list[bytes] = field(default_factory=list)
    dir_deletes: list[str] = field(default_factory=list)
    fallback_writes: list[tuple[str, int]] = field(default_factory=list)
    fallback_deletes: list[str] = field(default_factory=list)
    binary_writes: list[tuple[str, int]] = field(default_factory=list)
    binary_deletes: list[str] = field(default_factory=list)
    chmod_ops: list[tuple[str, int]] = field(default_factory=list)

    def to_dict(self) -> dict[str, object]:
        return {
            "old_sha": self.old_sha,
            "new_sha": self.new_sha,
            "max_chunk_bytes": self.max_chunk_bytes,
            "dir_deletes": list(self.dir_deletes),
            "text_chunks": [len(chunk) for chunk in self.text_chunks],
            "fallback_writes": [{"path": p, "mode": f"{m:04o}"} for p, m in self.fallback_writes],
            "fallback_deletes": list(self.fallback_deletes),
            "binary_writes": [{"path": p, "mode": f"{m:04o}"} for p, m in self.binary_writes],
            "binary_deletes": list(self.binary_deletes),
            "chmod_ops": [{"path": p, "mode": f"{m:04o}"} for p, m in self.chmod_ops],
        }


def run_cmd(
    argv: list[str],
    *,
    input_bytes: bytes | None = None,
    env: dict[str, str] | None = None,
    check: bool = True,
) -> subprocess.CompletedProcess[bytes]:
    proc = subprocess.run(argv, input=input_bytes, capture_output=True, env=env, check=False)
    if check and proc.returncode != 0:
        stderr = proc.stderr.decode("utf-8", errors="replace").strip()
        stdout = proc.stdout.decode("utf-8", errors="replace").strip()
        detail = stderr or stdout or f"exit {proc.returncode}"
        if proc.returncode == 3:
            detail = (
                f"{detail}\n(exit 3: outcome is unknown; inspect Branch/Store state before retrying)"
            )
        raise SyncError(f"command failed ({proc.returncode}): {' '.join(argv)}\n{detail}")
    return proc


def _validate_rel_path(path: str, source: str) -> None:
    if not path or path.startswith("/") or "\0" in path:
        raise SyncError(f"invalid path in {source}: {path!r}")


def _split_lf(data: bytes) -> list[bytes]:
    """Split bytes strictly on LF (b'\\n'), keeping the delimiter."""
    if not data:
        return []
    parts = data.split(b"\n")
    lines = [part + b"\n" for part in parts[:-1]]
    if parts[-1]:
        lines.append(parts[-1])
    return lines


def _strip_crlf(line: bytes) -> bytes:
    if line.endswith(b"\n"):
        line = line[:-1]
    if line.endswith(b"\r"):
        line = line[:-1]
    return line


def git_rev_parse(git_dir: Path, ref: str) -> str:
    proc = run_cmd(["git", "-C", str(git_dir), "rev-parse", "--verify", f"{ref}^{{commit}}"])
    return proc.stdout.decode("utf-8").strip()


def git_is_ancestor(git_dir: Path, old_sha: str, new_sha: str) -> bool:
    proc = run_cmd(
        ["git", "-C", str(git_dir), "merge-base", "--is-ancestor", old_sha, new_sha],
        check=False,
    )
    if proc.returncode in (0, 1):
        return proc.returncode == 0
    stderr = proc.stderr.decode("utf-8", errors="replace").strip()
    raise SyncError(f"git merge-base failed ({proc.returncode}): {stderr}")


def git_blob_sizes(git_dir: Path, rev: str, paths: list[str]) -> dict[str, int]:
    """Return blob byte sizes at `rev` for the given paths via one cat-file call."""
    if not paths:
        return {}
    payload = b"".join(f"{rev}:{path}\n".encode("utf-8") for path in paths)
    proc = run_cmd(
        ["git", "-C", str(git_dir), "cat-file", "--batch-check"],
        input_bytes=payload,
    )
    lines = _split_lf(proc.stdout)
    if len(lines) != len(paths):
        raise SyncError("git cat-file --batch-check returned unexpected line count")
    sizes: dict[str, int] = {}
    for path, raw_line in zip(paths, lines):
        text = _strip_crlf(raw_line).decode("utf-8", errors="replace")
        parts = text.split()
        if len(parts) < 3 or parts[1] != "blob":
            raise SyncError(f"expected blob for {path!r} at {rev}, got {text!r}")
        sizes[path] = int(parts[2])
    return sizes


def git_blob_is_patch_text(git_dir: Path, rev: str, rel_path: str) -> bool:
    """Return True if the blob at `rev:rel_path` is UTF-8 without NUL bytes."""
    proc = run_cmd(["git", "-C", str(git_dir), "show", f"{rev}:{rel_path}"])
    if b"\0" in proc.stdout:
        return False
    try:
        proc.stdout.decode("utf-8")
    except UnicodeDecodeError:
        return False
    return True


def git_show_to_file(git_dir: Path, rev: str, rel_path: str, dest: Path) -> None:
    """Stream `git show <rev>:<rel_path>` directly into `dest`."""
    with dest.open("wb") as out_fh, tempfile.TemporaryFile() as err_fh:
        proc = subprocess.run(
            ["git", "-C", str(git_dir), "show", f"{rev}:{rel_path}"],
            stdout=out_fh,
            stderr=err_fh,
            check=False,
        )
        if proc.returncode != 0:
            err_fh.seek(0)
            detail = err_fh.read().decode("utf-8", errors="replace").strip()
            raise SyncError(
                f"git show {rev}:{rel_path} failed ({proc.returncode}): {detail}"
            )


def parse_raw_diff(raw_bytes: bytes) -> dict[str, list[RawEntry]]:
    """Parse `git diff --no-renames --raw -z` into path -> RawEntry list."""
    entries: dict[str, list[RawEntry]] = {}
    tokens = raw_bytes.split(b"\0")
    if tokens and tokens[-1] == b"":
        tokens.pop()
    idx = 0
    while idx < len(tokens):
        try:
            meta = tokens[idx].decode("ascii")
        except UnicodeDecodeError as exc:
            raise SyncError(f"invalid --raw metadata token: {tokens[idx]!r}") from exc
        match = RAW_META_RE.match(meta)
        if not match:
            raise SyncError(f"unexpected --raw entry: {meta!r}")
        old_mode, new_mode, status = match.groups()
        if idx + 1 >= len(tokens):
            raise SyncError(f"missing path after --raw metadata: {meta!r}")
        try:
            path = tokens[idx + 1].decode("utf-8")
        except UnicodeDecodeError as exc:
            raise SyncError(f"non-UTF-8 path in --raw diff: {tokens[idx + 1]!r}") from exc
        _validate_rel_path(path, "--raw")
        entries.setdefault(path, []).append(RawEntry(path, old_mode, new_mode, status))
        idx += 2
    return entries


def parse_numstat_z(raw_bytes: bytes) -> dict[str, tuple[str, str]]:
    """Parse `git diff --no-renames --numstat -z` into path -> (added, deleted)."""
    counts: dict[str, tuple[str, str]] = {}
    tokens = raw_bytes.split(b"\0")
    if tokens and tokens[-1] == b"":
        tokens.pop()
    for token in tokens:
        try:
            text = token.decode("utf-8")
        except UnicodeDecodeError as exc:
            raise SyncError(f"non-UTF-8 path in --numstat diff: {token!r}") from exc
        parts = text.split("\t", 2)
        if len(parts) != 3:
            raise SyncError(f"unexpected --numstat entry: {text!r}")
        added, deleted, path = parts
        _validate_rel_path(path, "--numstat")
        counts[path] = (added, deleted)
    return counts


def split_git_diff_blocks(raw_diff: bytes) -> list[bytes]:
    if not raw_diff:
        return []
    blocks: list[bytes] = []
    current: list[bytes] = []
    for line in _split_lf(raw_diff):
        if line.startswith(b"diff --git "):
            if current:
                blocks.append(b"".join(current))
            current = [line]
        elif current:
            current.append(line)
        else:
            raise SyncError(f"unexpected diff output before first 'diff --git ': {line!r}")
    if current:
        blocks.append(b"".join(current))
    return blocks


def _git_c_quote(text: str) -> str:
    """Apply git's C-style quoting for diff headers with quotes/escapes/controls."""
    out = []
    for ch in text:
        if ch == "\\":
            out.append("\\\\")
        elif ch == "\"":
            out.append("\\\"")
        elif ch == "\t":
            out.append("\\t")
        elif ch == "\n":
            out.append("\\n")
        elif ch == "\r":
            out.append("\\r")
        elif ch == "\a":
            out.append("\\a")
        elif ch == "\b":
            out.append("\\b")
        elif ch == "\f":
            out.append("\\f")
        elif ch == "\v":
            out.append("\\v")
        elif ord(ch) < 0x20 or ord(ch) == 0x7F:
            out.append(f"\\{ord(ch):03o}")
        else:
            out.append(ch)
    return "\"" + "".join(out) + "\""


def identify_block_path(block: bytes, known_paths: set[str]) -> str:
    first_line = _strip_crlf(_split_lf(block)[0])
    if not first_line.startswith(b"diff --git "):
        raise SyncError(f"diff block missing 'diff --git ' header: {first_line!r}")
    try:
        header = first_line.decode("utf-8")
    except UnicodeDecodeError as exc:
        raise SyncError(f"non-UTF-8 path in diff header: {first_line!r}") from exc
    payload = header[len("diff --git ") :]
    matches = [
        path
        for path in known_paths
        if payload == f"a/{path} b/{path}"
        or payload == f"{_git_c_quote('a/' + path)} {_git_c_quote('b/' + path)}"
    ]
    if len(matches) == 1:
        return matches[0]
    if len(matches) > 1:
        raise SyncError(f"ambiguous diff header {header!r}")

    old_path = None
    new_path = None
    try:
        for raw_line in _split_lf(block):
            line = _strip_crlf(raw_line)
            if line.startswith(b"@@ "):
                break
            if line.startswith(b"--- "):
                old_path = line[4:].split(b"\t", 1)[0].decode("utf-8")
            elif line.startswith(b"+++ "):
                new_path = line[4:].split(b"\t", 1)[0].decode("utf-8")
                break
    except UnicodeDecodeError as exc:
        raise SyncError(f"non-UTF-8 path in diff ---/+++ header: {header!r}") from exc

    if old_path is not None and new_path is not None:
        if old_path == "/dev/null" and new_path != "/dev/null":
            return new_path[2:] if new_path.startswith("b/") else new_path
        if new_path == "/dev/null" and old_path != "/dev/null":
            return old_path[2:] if old_path.startswith("a/") else old_path
        old_clean = old_path[2:] if old_path.startswith("a/") else old_path
        new_clean = new_path[2:] if new_path.startswith("b/") else new_path
        if old_clean == new_clean:
            return new_clean
    raise SyncError(f"cannot determine path from diff header {header!r}")


def _mode_int(git_mode: str, path: str) -> int:
    if git_mode in UNSUPPORTED_MODES:
        raise SyncError(
            f"unsupported git mode {git_mode} for {path!r} "
            "(symlinks/submodules cannot be synced via file write)"
        )
    if git_mode not in REGULAR_MODES:
        raise SyncError(f"unsupported git file mode {git_mode} for {path!r}")
    return int(git_mode, 8) & 0o7777


def _header_lines(block: bytes) -> list[bytes]:
    headers: list[bytes] = []
    for raw_line in _split_lf(block):
        line = _strip_crlf(raw_line)
        if line.startswith(b"@@ "):
            break
        headers.append(line)
    return headers


def _has_hunk_header(block: bytes) -> bool:
    return any(_strip_crlf(line).startswith(b"@@ ") for line in _split_lf(block))


def _patch_block_supported(path: str, block: bytes, max_chunk_bytes: int) -> bool:
    if len(block) > max_chunk_bytes:
        return False
    if b"\0" in block:
        return False
    try:
        block.decode("utf-8")
    except UnicodeDecodeError:
        return False
    if any(ch in path for ch in ('"', "\\", "\t", "\n", "\r")):
        return False
    if not _has_hunk_header(block):
        return False
    headers = _header_lines(block)
    has_old = any(line.startswith(b"--- ") for line in headers)
    has_new = any(line.startswith(b"+++ ") for line in headers)
    if not (has_old and has_new):
        return False
    if any(line.startswith((b"old mode ", b"new mode ")) for line in headers):
        return False
    return True


def _parent_prefixes(paths: set[str]) -> set[str]:
    parents: set[str] = set()
    for path in paths:
        parts = path.split("/")
        for depth in range(1, len(parts)):
            parents.add("/".join(parts[:depth]))
    return parents


def _pack_chunks(blocks: list[bytes], max_chunk_bytes: int) -> list[bytes]:
    chunks: list[bytes] = []
    current: list[bytes] = []
    current_size = 0
    for block in blocks:
        block_size = len(block)
        if block_size > max_chunk_bytes:
            raise SyncError(
                f"internal error: patch block ({block_size} bytes) exceeds chunk cap "
                f"{max_chunk_bytes}"
            )
        if current and current_size + block_size > max_chunk_bytes:
            chunks.append(b"".join(current))
            current = [block]
            current_size = block_size
        else:
            current.append(block)
            current_size += block_size
    if current:
        chunks.append(b"".join(current))
    return chunks


def _extract_raw_action(entries: list[RawEntry]) -> tuple[str, str, str]:
    """Summarize one path's RawEntry list into (kind, old_mode, new_mode)."""
    statuses = {entry.status for entry in entries}
    if len(entries) == 1:
        entry = entries[0]
        return entry.status, entry.old_mode, entry.new_mode
    if statuses == {"D", "A"}:
        deleted = next(entry for entry in entries if entry.status == "D")
        added = next(entry for entry in entries if entry.status == "A")
        return "T", deleted.old_mode, added.new_mode
    raise SyncError(f"unexpected multi-entry --raw records for {entries[0].path!r}: {entries!r}")


def build_plan(git_dir: Path, old_sha: str, new_sha: str, max_chunk_bytes: int) -> SyncPlan:
    raw_proc = run_cmd(
        ["git", "-C", str(git_dir), *GIT_DIFF_CONFIG, "diff", *GIT_DIFF_FLAGS, "--raw", "-z",
         old_sha, new_sha]
    )
    numstat_proc = run_cmd(
        ["git", "-C", str(git_dir), *GIT_DIFF_CONFIG, "diff", *GIT_DIFF_FLAGS, "--numstat", "-z",
         old_sha, new_sha]
    )
    raw_entries = parse_raw_diff(raw_proc.stdout)
    numstat = parse_numstat_z(numstat_proc.stdout)

    # Validate unsupported modes/typechanges up front before touching LayerFS.
    actions: dict[str, tuple[str, str, str]] = {}
    for path, entries in raw_entries.items():
        status, old_mode, new_mode = _extract_raw_action(entries)
        if status == "D":
            if old_mode == "160000":
                raise SyncError(f"unsupported submodule deletion for {path!r}")
        else:
            if status in ("M", "T") and old_mode == "160000":
                raise SyncError(f"unsupported submodule change for {path!r}")
            if status == "M" and old_mode == "120000":
                raise SyncError(f"unsupported symlink modification for {path!r}")
            _mode_int(new_mode, path)
        actions[path] = (status, old_mode, new_mode)

    diff_proc = run_cmd(
        ["git", "-C", str(git_dir), *GIT_DIFF_CONFIG, "diff", *GIT_DIFF_FLAGS, old_sha, new_sha]
    )
    blocks = split_git_diff_blocks(diff_proc.stdout)
    known_paths = set(actions)
    blocks_by_path: dict[str, list[bytes]] = {}
    for block in blocks:
        path = identify_block_path(block, known_paths)
        blocks_by_path.setdefault(path, []).append(block)

    # Pre-detect file <-> directory replacements across all changed paths.
    deleted_paths = {
        path for path, (status, _om, _nm) in actions.items() if status in ("D", "T")
    }
    written_paths = {
        path for path, (status, _om, _nm) in actions.items() if status in ("A", "M", "T")
    }
    delete_parents = _parent_prefixes(deleted_paths)
    write_parents = _parent_prefixes(written_paths)
    replaced_dirs = written_paths & delete_parents
    replaced_files = deleted_paths & write_parents
    dir_delete_prefixes = tuple(f"{d}/" for d in sorted(replaced_dirs))
    file_write_prefixes = tuple(f"{f}/" for f in sorted(replaced_files))
    colliding_paths = replaced_dirs | replaced_files | {
        path for path in written_paths if path.startswith(file_write_prefixes)
    }

    # Check before/after blob sizes in batch so >1 MiB files never go to --patch.
    # Skip paths needing fallback (quotes/escapes/tabs/newlines) before line-based batch-check.
    candidate_old: list[str] = []
    candidate_new: list[str] = []
    for path, (status, old_mode, new_mode) in actions.items():
        if status == "T" or path in colliding_paths:
            continue
        if path.startswith(dir_delete_prefixes) and status == "D":
            continue
        if any(ch in path for ch in ('"', "\\", "\t", "\n", "\r")):
            continue
        if numstat.get(path) == ("-", "-"):
            continue
        if status in ("M", "D") and old_mode in REGULAR_MODES:
            candidate_old.append(path)
        if status in ("A", "M") and new_mode in REGULAR_MODES:
            candidate_new.append(path)
    old_sizes = git_blob_sizes(git_dir, old_sha, candidate_old)
    new_sizes = git_blob_sizes(git_dir, new_sha, candidate_new)

    plan = SyncPlan(old_sha=old_sha, new_sha=new_sha, max_chunk_bytes=max_chunk_bytes)
    plan.dir_deletes = sorted(replaced_dirs, key=lambda p: (-len(p), p))
    patch_blocks: list[bytes] = []

    for path in sorted(actions):
        status, old_mode, new_mode = actions[path]
        is_binary = numstat.get(path) == ("-", "-")
        path_blocks = blocks_by_path.get(path, [])
        single_block = path_blocks[0] if len(path_blocks) == 1 else b""

        if status == "D":
            if path.startswith(dir_delete_prefixes):
                # Removed recursively with its replaced parent directory before writes.
                continue
            if old_mode == "120000" or is_binary:
                (plan.binary_deletes if is_binary else plan.fallback_deletes).append(path)
            elif (
                path in colliding_paths
                or not single_block
                or any(ch in path for ch in ('"', "\\", "\t", "\n", "\r"))
                or old_sizes.get(path, 0) > MAX_PATCH_CAP_BYTES
                or not _patch_block_supported(path, single_block, max_chunk_bytes)
                or not git_blob_is_patch_text(git_dir, old_sha, path)
            ):
                plan.fallback_deletes.append(path)
            else:
                patch_blocks.append(single_block)
            continue

        if status == "T":
            # Symlink -> regular file (delete symlink first, then write regular file).
            plan.fallback_deletes.append(path)
            plan.fallback_writes.append((path, _mode_int(new_mode, path)))
            continue

        if is_binary:
            plan.binary_writes.append((path, _mode_int(new_mode, path)))
            continue

        mode_changed = status == "M" and old_mode != new_mode
        if mode_changed:
            if single_block and _has_hunk_header(single_block):
                plan.fallback_writes.append((path, _mode_int(new_mode, path)))
            else:
                plan.chmod_ops.append((path, _mode_int(new_mode, path)))
            continue

        special_path = any(ch in path for ch in ('"', "\\", "\t", "\n", "\r"))
        too_large = (
            (status == "M" and old_sizes.get(path, 0) > MAX_PATCH_CAP_BYTES)
            or new_sizes.get(path, 0) > MAX_PATCH_CAP_BYTES
        )
        can_patch = (
            path not in colliding_paths
            and not special_path
            and not too_large
            and bool(single_block)
            and _patch_block_supported(path, single_block, max_chunk_bytes)
            and (status != "M" or git_blob_is_patch_text(git_dir, old_sha, path))
        )
        if can_patch:
            patch_blocks.append(single_block)
        else:
            plan.fallback_writes.append((path, _mode_int(new_mode, path)))

    plan.fallback_deletes = sorted(set(plan.fallback_deletes), key=lambda p: (-len(p), p))
    plan.binary_deletes = sorted(set(plan.binary_deletes), key=lambda p: (-len(p), p))
    plan.text_chunks = _pack_chunks(patch_blocks, max_chunk_bytes)
    return plan


def _layerfs_call(layerfs_bin: str, caller: str, *args: str) -> subprocess.CompletedProcess[bytes]:
    return run_cmd([layerfs_bin, *args, "--caller", caller])


def _layerfs_json(layerfs_bin: str, caller: str, *args: str) -> dict[str, object]:
    proc = run_cmd([layerfs_bin, *args, "--caller", caller, "--json"])
    try:
        data = json.loads(proc.stdout.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise SyncError(f"invalid JSON from layerfs {' '.join(args)}: {exc}") from exc
    if not isinstance(data, dict):
        raise SyncError(f"unexpected JSON answer from layerfs {' '.join(args)}: {data!r}")
    return data


def _layerfs_path(rel_path: str) -> str:
    return "/" + rel_path.lstrip("/")


def apply_plan(
    plan: SyncPlan,
    *,
    layerfs_bin: str,
    caller: str,
    project: str,
    branch: str,
    git_dir: Path,
) -> None:
    msg_base = f"sync from upstream {plan.new_sha}"
    total_steps = (
        len(plan.dir_deletes)
        + len(plan.fallback_deletes)
        + len(plan.binary_deletes)
        + len(plan.text_chunks)
        + len(plan.fallback_writes)
        + len(plan.binary_writes)
        + ((len(plan.chmod_ops) + DEFAULT_MAX_CHMOD_OPS - 1) // DEFAULT_MAX_CHMOD_OPS)
    )
    single_step = total_steps == 1

    with tempfile.TemporaryDirectory(prefix="layerfs-sync-main-") as tmp_str:
        tmp = Path(tmp_str)

        # 1. Deletes first so file <-> directory replacements never collide.
        for rel_dir in plan.dir_deletes:
            msg = msg_base if single_step else f"{msg_base} (rmdir {rel_dir})"
            _layerfs_call(
                layerfs_bin, caller, "file", "rm", project, branch,
                _layerfs_path(rel_dir), "--recursive", "-m", msg,
            )
        for label, deletes in (
            ("fallback", plan.fallback_deletes),
            ("binary", plan.binary_deletes),
        ):
            for rel_path in deletes:
                msg = msg_base if single_step else f"{msg_base} ({label} rm {rel_path})"
                _layerfs_call(
                    layerfs_bin, caller, "file", "rm", project, branch,
                    _layerfs_path(rel_path), "-m", msg,
                )

        # 2. Chunked text patches (reuse one temp file to limit disk usage).
        chunk_file = tmp / "chunk.patch"
        total_chunks = len(plan.text_chunks)
        for index, chunk in enumerate(plan.text_chunks, 1):
            chunk_file.write_bytes(chunk)
            msg = msg_base if single_step else f"{msg_base} (chunk {index}/{total_chunks})"
            try:
                _layerfs_call(
                    layerfs_bin, caller, "file", "apply", project, branch,
                    "--patch", str(chunk_file), "-m", msg,
                )
            finally:
                chunk_file.unlink(missing_ok=True)

        # 3. Fallback and binary writes (stream straight to one reused temp file).
        blob_file = tmp / "blob.bin"
        for label, writes in (
            ("fallback", plan.fallback_writes),
            ("binary", plan.binary_writes),
        ):
            for rel_path, mode in writes:
                git_show_to_file(git_dir, plan.new_sha, rel_path, blob_file)
                msg = msg_base if single_step else f"{msg_base} ({label} write {rel_path})"
                try:
                    _layerfs_call(
                        layerfs_bin, caller, "file", "write", project, branch,
                        _layerfs_path(rel_path), "--from", str(blob_file),
                        "--mode", f"{mode:04o}", "-m", msg,
                    )
                finally:
                    blob_file.unlink(missing_ok=True)

        # 4. Mode-only changes via JSON chmod ops (4-digit octal text per control contract).
        json_file = tmp / "chmod.json"
        for start in range(0, len(plan.chmod_ops), DEFAULT_MAX_CHMOD_OPS):
            batch = plan.chmod_ops[start : start + DEFAULT_MAX_CHMOD_OPS]
            ops = [
                {"op": "chmod", "path": _layerfs_path(rel_path), "mode": f"{mode:04o}"}
                for rel_path, mode in batch
            ]
            json_file.write_text(json.dumps(ops), encoding="utf-8")
            msg = msg_base if single_step else f"{msg_base} (chmod)"
            try:
                _layerfs_call(
                    layerfs_bin, caller, "file", "apply", project, branch,
                    "--from", str(json_file), "-m", msg,
                )
            finally:
                json_file.unlink(missing_ok=True)


def _archive_commit(git_dir: Path, rev: str, dest: Path) -> None:
    dest.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryFile() as arc_err_fh:
        archive = subprocess.Popen(
            ["git", "-C", str(git_dir), "archive", "--format=tar", rev],
            stdout=subprocess.PIPE,
            stderr=arc_err_fh,
        )
        assert archive.stdout is not None
        tar = subprocess.Popen(
            ["tar", "-xp", "-C", str(dest)],
            stdin=archive.stdout,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        archive.stdout.close()
        _tar_out, tar_err = tar.communicate()
        archive.wait()
        arc_err_fh.seek(0)
        arc_err = arc_err_fh.read()
    if archive.returncode != 0:
        detail = arc_err.decode("utf-8", errors="replace").strip()
        raise SyncError(f"git archive failed ({archive.returncode}): {detail}")
    if tar.returncode != 0:
        detail = tar_err.decode("utf-8", errors="replace").strip()
        raise SyncError(f"tar extract failed ({tar.returncode}): {detail}")


def _diff_supports_no_dereference() -> bool:
    proc = subprocess.run(["diff", "--help"], capture_output=True, text=True, check=False)
    return "--no-dereference" in (proc.stdout + proc.stderr)


def _entry_mismatches(exported: Path, upstream: Path) -> list[str]:
    """Compare kinds, symlink targets, and regular-file execute bits (skipping root `.git`)."""
    mismatches: list[str] = []
    up_names = {entry.name for entry in upstream.iterdir() if entry.name != ".git"}
    ex_names = {entry.name for entry in exported.iterdir() if entry.name != ".git"}
    for name in sorted(up_names - ex_names):
        mismatches.append(f"Only in upstream: {name}")
    for name in sorted(ex_names - up_names):
        mismatches.append(f"Only in exported: {name}")

    def walk_rel(rel: Path) -> None:
        up_path = upstream / rel
        ex_path = exported / rel
        up_st = up_path.lstat()
        ex_st = ex_path.lstat()
        up_kind = stat.S_IFMT(up_st.st_mode)
        ex_kind = stat.S_IFMT(ex_st.st_mode)
        if up_kind != ex_kind:
            mismatches.append(
                f"Entry type differs for {rel.as_posix()}: "
                f"exported={oct(ex_kind)} upstream={oct(up_kind)}"
            )
            return
        if stat.S_ISLNK(up_st.st_mode):
            up_target = os.readlink(up_path)
            ex_target = os.readlink(ex_path)
            if up_target != ex_target:
                mismatches.append(
                    f"Symlink target differs for {rel.as_posix()}: "
                    f"exported={ex_target!r} upstream={up_target!r}"
                )
            return
        if stat.S_ISREG(up_st.st_mode):
            if (up_st.st_mode & 0o111) != (ex_st.st_mode & 0o111):
                mismatches.append(
                    f"Mode differs for {rel.as_posix()}: "
                    f"exported={stat.S_IMODE(ex_st.st_mode):04o} "
                    f"upstream={stat.S_IMODE(up_st.st_mode):04o}"
                )
            return
        if stat.S_ISDIR(up_st.st_mode):
            sub_up = {entry.name for entry in up_path.iterdir()}
            sub_ex = {entry.name for entry in ex_path.iterdir()}
            for name in sorted(sub_up - sub_ex):
                mismatches.append(f"Only in upstream: {(rel / name).as_posix()}")
            for name in sorted(sub_ex - sub_up):
                mismatches.append(f"Only in exported: {(rel / name).as_posix()}")
            for name in sorted(sub_up & sub_ex):
                walk_rel(rel / name)

    for name in sorted(up_names & ex_names):
        walk_rel(Path(name))
    return mismatches


def verify_tree(
    *,
    layerfs_bin: str,
    caller: str,
    project: str,
    branch: str,
    git_dir: Path,
    new_sha: str,
) -> tuple[bool, str]:
    with tempfile.TemporaryDirectory(prefix="layerfs-sync-verify-") as tmp_str:
        tmp = Path(tmp_str)
        exported = tmp / "exported"
        upstream = tmp / "upstream"
        _layerfs_call(
            layerfs_bin, caller, "project", "export", project, str(exported), "--branch", branch
        )
        _archive_commit(git_dir, new_sha, upstream)

        meta_issues = _entry_mismatches(exported, upstream)
        if meta_issues:
            return False, "\n".join(meta_issues)

        diff_cmd = ["diff", "-rq"]
        if _diff_supports_no_dereference():
            diff_cmd.append("--no-dereference")
        up_names = sorted(entry.name for entry in upstream.iterdir() if entry.name != ".git")
        for name in up_names:
            diff_proc = run_cmd(
                [*diff_cmd, str(exported / name), str(upstream / name)],
                check=False,
            )
            if diff_proc.returncode != 0:
                out = (diff_proc.stdout + diff_proc.stderr).decode("utf-8", errors="replace").strip()
                return False, out or f"diff exited {diff_proc.returncode} on {name}"
    return True, ""


def default_branch_name(new_sha: str) -> str:
    stamp = datetime.now(timezone.utc).strftime("%Y%m%d-%H%M%S")
    return f"sync-{stamp}-{new_sha[:12]}"


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Sync a LayerFS Branch from upstream git without a host mount (chunked < 1 MiB)."
    )
    parser.add_argument("--git", required=True, help="path to the plain upstream git clone")
    parser.add_argument("--project", required=True, help="LayerFS project, written <store>/<name>")
    parser.add_argument(
        "--caller",
        default=os.environ.get("LAYERFS_CALLER"),
        help="LayerFS caller (or LAYERFS_CALLER)",
    )
    parser.add_argument(
        "--old", required=True, help="upstream commit the LayerFS base holds (<S_old>)"
    )
    parser.add_argument(
        "--new", required=True, help="target upstream ref/commit (<S_new>, e.g., origin/main)"
    )
    parser.add_argument(
        "--base", default="main", help="LayerFS base Branch to fork from (default: main)"
    )
    parser.add_argument(
        "--branch", help="new plumbing Branch name (default: sync-<UTC timestamp>-<sha12>)"
    )
    parser.add_argument(
        "--expected", help="expected Commit head of --base before forking/publishing"
    )
    parser.add_argument(
        "--max-chunk-bytes",
        type=int,
        default=DEFAULT_MAX_CHUNK_BYTES,
        help=(
            f"maximum bytes per text patch chunk "
            f"(default: {DEFAULT_MAX_CHUNK_BYTES}, max: {MAX_PATCH_CAP_BYTES})"
        ),
    )
    parser.add_argument(
        "--publish",
        action="store_true",
        help="publish the verified Branch to main with --expected <H>",
    )
    parser.add_argument(
        "--dry-run",
        action="store_true",
        help="print the sync plan as JSON without modifying LayerFS",
    )
    parser.add_argument(
        "--layerfs",
        default=os.environ.get("LAYERFS", "layerfs"),
        help="layerfs binary (default: layerfs)",
    )
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    if args.max_chunk_bytes < 1 or args.max_chunk_bytes > MAX_PATCH_CAP_BYTES:
        print(
            f"sync_main: --max-chunk-bytes must be between 1 and {MAX_PATCH_CAP_BYTES}",
            file=sys.stderr,
        )
        return 2
    if args.publish and args.base != "main":
        print("sync_main: --publish requires --base main", file=sys.stderr)
        return 2
    if not args.dry_run and not args.caller:
        print("sync_main: pass --caller or set LAYERFS_CALLER", file=sys.stderr)
        return 2

    git_dir = Path(args.git).resolve()
    created_branch: str | None = None
    try:
        old_sha = git_rev_parse(git_dir, args.old)
        new_sha = git_rev_parse(git_dir, args.new)
        if old_sha == new_sha:
            print(f"already up to date at {new_sha}")
            return 0
        if args.publish and not git_is_ancestor(git_dir, old_sha, new_sha):
            raise SyncError(f"{new_sha} is not a fast-forward descendant of {old_sha}")

        plan = build_plan(git_dir, old_sha, new_sha, args.max_chunk_bytes)
        if args.dry_run:
            print(json.dumps(plan.to_dict(), indent=2))
            return 0

        branch = args.branch or default_branch_name(new_sha)
        head_info = _layerfs_json(
            args.layerfs, args.caller, "branch", "get", args.project, args.base
        )
        base_head = head_info.get("commit")
        if not isinstance(base_head, str) or not base_head:
            raise SyncError(f"branch get {args.project} {args.base} returned no commit id")
        if args.expected and not (base_head == args.expected or base_head.startswith(args.expected)):
            raise SyncError(
                f"{args.project} {args.base} is at {base_head}, expected {args.expected}"
            )

        _layerfs_call(
            args.layerfs, args.caller, "branch", "fork",
            args.project, branch, args.base, "--at", base_head,
        )
        created_branch = branch
        apply_plan(
            plan,
            layerfs_bin=args.layerfs,
            caller=args.caller,
            project=args.project,
            branch=branch,
            git_dir=git_dir,
        )
        ok, diff_report = verify_tree(
            layerfs_bin=args.layerfs,
            caller=args.caller,
            project=args.project,
            branch=branch,
            git_dir=git_dir,
            new_sha=new_sha,
        )
        if not ok:
            print(
                f"sync_main: verification failed for {args.project} {branch} against {new_sha}; "
                f"NOT publishing:\n{diff_report}",
                file=sys.stderr,
            )
            return 1

        if args.publish:
            _layerfs_call(
                args.layerfs, args.caller, "branch", "publish",
                args.project, branch, "--expected", base_head,
            )
            print(f"verified and published {args.project} {branch} -> main (expected {base_head})")
        elif args.base != "main":
            print(f"verified {args.project} {branch} == {new_sha} (not published; --base is {args.base})")
        else:
            quoted_caller = shlex.quote(args.caller)
            print(
                f"verified {args.project} {branch} == {new_sha} "
                "(not published; pass --publish or run:\n"
                f"  {args.layerfs} branch publish --caller {quoted_caller} "
                f"{args.project} {branch} --expected {base_head})"
            )
        return 0
    except SyncError as exc:
        if created_branch:
            print(
                f"sync_main: {exc}\n(created branch {args.project} {created_branch} left unpublished)",
                file=sys.stderr,
            )
        else:
            print(f"sync_main: {exc}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
