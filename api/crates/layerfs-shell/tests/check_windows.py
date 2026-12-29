"""Bounded, noninteractive checks for the Windows Shell pair and Rust owner.

Requires a private, non-elevated Windows session 0. No Explorer window,
registration, existing attachment, credentials or mounted drive is used.
"""

import argparse
import os
import subprocess
import time
from pathlib import Path


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--checks", type=Path, required=True, help="trusted checks directory from build_windows.py")
    parser.add_argument("--work", type=Path, required=True, help="new local directory for empty markers")
    args = parser.parse_args()
    if not __debug__ or os.name != "nt":
        raise SystemExit("Requires Windows and assertions enabled")
    programs = args.checks.absolute()
    work = args.work.absolute()
    if programs.resolve(strict=True) != programs or work.parent.resolve(strict=True) != work.parent:
        raise SystemExit("Use private local directories")
    for name in ("layerfs-shell.exe", "LayerFSView.dll", "shellcheck.exe", "viewcheck.exe"):
        file = programs / name
        if not file.is_file() or file.is_symlink() or file.resolve(strict=True) != file:
            raise SystemExit(f"Missing or redirected {name}")
    work.mkdir()
    end = time.monotonic() + 75

    def run(case, app, arguments, lines):
        root = work / case
        root.mkdir()
        if case in ("local", "unsupported"):
            entries = root / "entries"
            entries.mkdir()
            (entries / "draft").mkdir()
            (entries / ("receipt.txt" if case == "local" else "文件.txt")).write_bytes(b"original")
        remaining = end - time.monotonic()
        if remaining <= 0:
            raise TimeoutError("Windows Shell check deadline")
        return subprocess.run(
            [programs / app, *arguments],
            cwd=programs,
            env=dict(os.environ, TEMP=str(root), TMP=str(root)),
            input=("\n".join(lines) + "\n").encode("ascii"),
            capture_output=True,
            check=False,
            timeout=min(16, remaining),
        )

    def markers(case):
        found = list((work / case).glob("LayerFS-*/LayerFS.{18DDADF6-D342-4938-A941-D171F7915D3B}"))
        assert len(found) == 1 and found[0].is_dir() and not any(found[0].iterdir()), case

    for case, invalid in [
        ("duplicate", ["F name", "D NAME"]),
        ("device", ["F Lpt9.txt"]),
        ("reserved", ["D .nfs.01020304.aaaa"]),
        ("traversal", ["D .."]),
        ("separator", ["F file/name"]),
        ("long", ["F " + "a" * 256]),
    ]:
        result = run(case, "layerfs-shell.exe", ["--serve"], [*invalid, "."])
        assert result.returncode == 66 and not result.stdout and not result.stderr, (case, result.returncode)
        assert not list((work / case).glob("LayerFS-*")), case
    local = run("local", "shellcheck.exe", [], ["local"])
    assert (
        local.returncode == 0 and not local.stderr and local.stdout.splitlines() == [b"enumerated 1 closed 1 edits 0"]
    )
    markers("local")
    assert (work / "local" / "entries" / "receipt.txt").read_bytes() == b"original"
    unsupported = run("unsupported", "shellcheck.exe", [], ["unsupported"])
    assert (
        unsupported.returncode == 0
        and not unsupported.stderr
        and unsupported.stdout.splitlines() == [b"unsupported 1 opened 0"]
    )
    assert not list((work / "unsupported").glob("LayerFS-*"))
    for case, count in [
        ("close", 1),
        ("listing", 50_000),
        ("windows-empty", 0),
        ("windows-close", 1),
        ("windows-listing", 50_000),
    ]:
        close = run(case, "shellcheck.exe", [], [case])
        expected = [f"opened 1 closed 1 edits 0 rows {count}".encode("ascii")]
        assert close.returncode == 0 and not close.stderr and close.stdout.splitlines() == expected
        markers(case)
    print(
        "CHECK controller opened=1 closed=1 mutations=0 invalid_catalogs=6 empty=0 large=50000 enumerated=1 rejected_unicode=1",
        flush=True,
    )

    for system in (False, True):
        for kind in ("F", "D"):
            src, dst = ("plan.txt", "annual plan.txt") if kind == "F" else ("draft.v2", "final.v2")
            for action in ("batch", "reuse", "unknown", "cancel", "conflict"):
                key = "windows-" if system else ""
                case = f"{key}{kind}-{action}"
                spec = [key + action, src, dst]
                rows = [f"{kind} {src}", f"{kind} second"]
                answers = []
                expected = []
                ok = 0
                if action == "batch":
                    spec.append("occupied")
                    rows.append("F occupied")
                    answers.append("exists")
                    expected.extend(["rename", src, "occupied"])
                if action == "conflict":
                    rows.append(f"{kind} {dst}")
                    answers.append("exists")
                if action != "cancel":
                    expected.extend(["rename", src, dst])
                if action in ("batch", "reuse"):
                    answers.append("renamed")
                    ok = 1
                if action == "reuse":
                    answers.extend(["renamed", "renamed"])
                    expected.extend(["rename", dst, src, "rename", "second", dst])
                    ok = 3
                requests = len(expected) // 3
                expected.append(f"done {len(rows)} {requests} {ok}")
                result = run(case, "shellcheck.exe", [], [*spec, *rows, ".", *answers])
                if result.returncode != 0:
                    diagnostic = result.stderr.splitlines()[0] if result.stderr else b""
                    raise AssertionError((case, result.returncode, diagnostic[:220]))
                assert result.stdout.decode("ascii").splitlines() == expected, case
                assert b"view=0 adapter=1 closed=1" in result.stderr, case
                if system:
                    assert b"initial_selected=0 space=1 home=1 keyboard_f2=1" in result.stderr, case
                    assert b"defview=1 dorename=1 unarmed=0" in result.stderr, case
                    assert b"f2=1 modal=0 checked=1" in result.stderr, case
                    if action == "batch":
                        assert b"invalid=5 occupied=1" in result.stderr, case
                    assert b"blur=1 repeated=0" in result.stderr, case
                else:
                    assert b"browser=1 f2=1 foreign=1 modal=0 checked=1" in result.stderr, case
                    assert b"click=1 resized=1" in result.stderr
                    if action == "batch":
                        assert b"blur=1" in result.stderr
                    if kind == "F":
                        assert b"base_only=1" in result.stderr
                if action == "reuse":
                    assert b"stale_rejected=1" in result.stderr
                markers(case)
                print("CHECK views", kind, key + action, len(rows), requests, ok, flush=True)


if __name__ == "__main__":
    main()
