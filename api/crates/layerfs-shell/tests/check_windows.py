"""Bounded, noninteractive checks for the Windows Shell pair and Rust owner.

Requires a private, non-elevated Windows session 0. No Explorer window,
registration change, existing attachment, credentials or mounted drive is used.
An optional lane verifies direct COM creation with an existing test registration.
"""

import argparse
import os
import queue
import re
import subprocess
import threading
import time
from pathlib import Path


def refuse_private_view(programs, work):
    # A second copy of the ordinary private host must not satisfy the
    # desktop-only broker, even in the same test logon with a correct marker.
    root = work / "private-peer"
    root.mkdir()
    env = dict(os.environ, TEMP=str(root), TMP=str(root))
    result = queue.Queue(maxsize=1)
    process = subprocess.Popen(
        [programs / "layerfs-shell.exe", "--serve-explorer"],
        cwd=programs,
        env=env,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    with process:
        reader = threading.Thread(target=lambda: result.put(process.stdout.readline(64)), daemon=True)
        reader.start()
        try:
            process.stdin.write(b"F draft.txt\n.\n")
            process.stdin.flush()
            line = result.get(timeout=5)
            assert re.fullmatch(rb"ready \{[0-9A-F]{8}(?:-[0-9A-F]{4}){3}-[0-9A-F]{12}\}\n", line)
            marker = root / ("LayerFS-" + line[6:-1].decode("ascii")) / "LayerFS.{18DDADF6-D342-4938-A941-D171F7915D3B}"
            marker.mkdir(parents=True)
            wrong = subprocess.run(
                [programs / "layerfs-shell.exe", "--view"],
                input=(str(marker) + "\n").encode(),
                capture_output=True,
                env=env,
                cwd=programs,
                timeout=8,
                check=False,
            )
            assert wrong.returncode == 22 and not wrong.stdout and not wrong.stderr, wrong.returncode
            assert process.wait(timeout=4) == 70
            assert not process.stdout.read(1) and not process.stderr.read(1)
        finally:
            if process.poll() is None:
                process.kill()
                process.wait(timeout=3)
            reader.join(timeout=1)
            assert not reader.is_alive()
    assert not any(marker.iterdir())
    print("CHECK desktop private_host_refused=1 edits=0", flush=True)


def check_unc_input(run):
    # All inputs are synthetic. Session 0 must stop before any filesystem
    # lookup, even for the two valid endpoint shapes.
    key = "0123456789abcdef" * 2
    public = r"\\127.0.1.254\layerfs"
    writer = public + "\\" + key
    reader = rf"\\127.0.254.1\{key}"
    for case, path in [("writer", writer), ("reader", reader)]:
        denied = run("unc-" + case, "layerfs-explorer.exe", ["--open"], [path])
        assert denied.returncode == 11 and not denied.stdout and not denied.stderr, case
    bad = [
        public,
        writer + "\\src",
        writer + "\\..",
        writer + ":data",
        writer + "\\",
        writer[:-1],
        writer + "a",
        writer[:-1] + "g",
        writer.upper(),
        reader.upper(),
        reader.replace("254", "255", 1),
        reader.replace("254", "025", 1),
        reader.replace("254", "0", 1),
        reader.replace("254", "1x", 1),
        reader.replace("127.0.", "192.0.", 1),
        reader.replace("127.0.254.1", "127.0.254.0"),
        reader.replace("127.0.254.1", "127.0.254.255"),
        reader.replace("127.0.254.1", "localhost"),
        writer.replace("layerfs", "other"),
        writer.replace("layerfs", "layerfs\\layerfs"),
        "\\\\?\\UNC\\" + reader[2:],
        writer + "\n" + reader,
        reader + "\0ignored",
    ]
    for index, path in enumerate(bad):
        denied = run(f"bad-unc-{index}", "layerfs-explorer.exe", ["--open"], [path])
        assert denied.returncode == 10 and not denied.stdout and not denied.stderr, index
    print(f"CHECK UNC roots=2 rejected={len(bad)} session_zero=refused", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--checks", type=Path, required=True, help="trusted checks directory from build_windows.py")
    parser.add_argument("--work", type=Path, required=True, help="new local directory for empty markers")
    parser.add_argument(
        "--registered",
        action="store_true",
        help="check only explicit registered activation with an already registered test DLL",
    )
    args = parser.parse_args()
    if not __debug__ or os.name != "nt":
        raise SystemExit("Requires Windows and assertions enabled")
    programs = args.checks.absolute()
    work = args.work.absolute()
    if programs.resolve(strict=True) != programs or work.parent.resolve(strict=True) != work.parent:
        raise SystemExit("Use private local directories")
    required = ["layerfs-shell.exe", "LayerFSView.dll", "shellcheck.exe", "viewcheck.exe", "layerfs-explorer.exe"]
    if args.registered:
        required.append("registered-view.exe")
    for name in required:
        file = programs / name
        if not file.is_file() or file.is_symlink() or file.resolve(strict=True) != file:
            raise SystemExit(f"Missing or redirected {name}")
    work.mkdir()
    end = time.monotonic() + 75

    def run(case, app, arguments, lines):
        root = work / case
        root.mkdir()
        if case in ("local", "unsupported", "no-desktop"):
            entries = root / "entries"
            entries.mkdir()
            (entries / "draft").mkdir()
            (entries / ("文件.txt" if case == "unsupported" else "receipt.txt")).write_bytes(b"original")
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

    no_desktop = run("no-desktop", "shellcheck.exe", [], ["no-desktop"])
    assert no_desktop.returncode == 0 and not no_desktop.stderr
    assert no_desktop.stdout.splitlines() == [b"desktop 0 opened 0 edits 0"]
    assert not list((work / "no-desktop").glob("LayerFS-*"))
    assert (work / "no-desktop" / "entries" / "receipt.txt").read_bytes() == b"original"
    bad = run("bad-marker", "layerfs-explorer.exe", ["--open"], [r"\\localhost\not-a-marker"])
    assert bad.returncode == 10 and not bad.stdout and not bad.stderr
    print("CHECK desktop missing=1 bad_marker=1 edits=0 markers=0", flush=True)
    check_unc_input(run)
    refuse_private_view(programs, work)
    if args.registered:
        edits(run, markers, ["registered-"])
        return

    for action, expected in [("hold", "clean"), ("early", "unconfirmed")]:
        release = run(action, "shellcheck.exe", [], [action, "old", "new", "F old", ".", "renamed"])
        assert release.returncode == 0, (action, release.returncode, release.stderr[:96])
        assert release.stdout.decode("ascii").splitlines() == ["rename", "old", "new", f"release {expected}"]
        assert f"retained=1 nested={int(action == 'early')}".encode("ascii") in release.stderr
        markers(action)
        print("CHECK release", action, expected, flush=True)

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

    edits(run, markers, ["", "windows-"])


def edits(run, markers, modes):
    for key in modes:
        system = key == "windows-"
        for kind in ("F", "D"):
            src, dst = ("plan.txt", "annual plan.txt") if kind == "F" else ("draft.v2", "final.v2")
            for action in ("batch", "reuse", "unknown", "cancel", "conflict"):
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
                    assert b"defview=1 initial_selected=0" in result.stderr, case
                    assert b"wrong_host=0 wrong_child=0 deselected=0" in result.stderr, case
                    assert b"callback=1 modal=0 checked=1" in result.stderr, case
                    if action == "batch":
                        assert b"invalid=5 occupied=1" in result.stderr, case
                else:
                    assert b"browser=1 label=1 foreign=1 modal=0 checked=1" in result.stderr, case
                    assert b"click=1 resized=1 initial_selected=0" in result.stderr, case
                    if action == "batch":
                        assert b"resize_cancel=1 blur=1" in result.stderr, case
                if key == "registered-":
                    assert b"registered=1 explicit=1 private_mapping=0" in result.stderr, case
                if action == "reuse":
                    assert b"stale_rejected=1" in result.stderr
                markers(case)
                print("CHECK views", kind, key + action, len(rows), requests, ok, flush=True)


if __name__ == "__main__":
    main()
