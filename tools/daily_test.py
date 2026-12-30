#!/usr/bin/env python3
"""Run every test on the newest `main`, with every step of the long ones:

  daily_test.py <folder>

A computer with Docker starts it once a day. <folder> is for this command alone: it keeps a
clone of `main` there, and `results.jsonl` with one line for each run that ended. It ends as
tools/test_container.py does: PASS (exit 0), FAIL (1) or INCOMPLETE (2), and with 2 when nothing
could run. A commit that passed is not run again, nor one that failed in a named test: a FAIL
without one is a build or a Docker that failed."""

import contextlib
import datetime
import fcntl
import json
import shutil
import signal
import subprocess
import sys
from pathlib import Path

URL = "https://github.com/Ephemeral-AI-Lab/layerfs.git"
RUN = "default --all-steps"
CODE = {"PASS": 0, "FAIL": 1, "INCOMPLETE": 2}


def git(copy, *words):
    words = ["git", "-C", str(copy), "--git-dir=.git", "--work-tree=.", *words]  # never a repository further up
    return subprocess.run(words, check=True, stdout=subprocess.PIPE, text=True).stdout.strip()


def newest(copy):
    if not copy.exists():
        shutil.rmtree(half := copy.with_name("layerfs.half"), ignore_errors=True)  # of a run that was stopped
        subprocess.run(["git", "clone", "-q", URL, str(half)], check=True)
        half.rename(copy)
    git(copy, "fetch", "-q", "origin", "main")
    if git(copy, "status", "--porcelain"):
        raise ValueError(f"somebody changed files in {copy}")
    git(copy, "checkout", "-q", "--detach", "origin/main")
    return git(copy, "rev-parse", "HEAD")


def run(copy):
    """The verdict and the failed tests. A verdict is the last line and the exit code that goes with it."""
    words, line, failed = [sys.executable, "-B", "tools/test_container.py", *RUN.split(), "--name", "daily"], "", []
    pipe = {"stdout": subprocess.PIPE, "stderr": subprocess.STDOUT, "text": True, "errors": "replace"}
    with subprocess.Popen(words, cwd=copy, **pipe) as tests:
        try:
            for line in tests.stdout:
                print(line, end="", flush=True)
                failed += [line.removeprefix("  FAILED ").strip()] if line.startswith("  FAILED ") else []
        except BaseException:  # stopped: so are the tests, which remove their containers
            tests.terminate()
            raise
    verdict = line.strip().removeprefix(f"{RUN}: ")
    return verdict if CODE.get(verdict) == tests.returncode else "INCOMPLETE", failed


def main(folder):
    folder.mkdir(parents=True, exist_ok=True)
    signal.signal(signal.SIGTERM, lambda number, _: sys.exit(128 + number))
    copy, path, past = folder / "layerfs", folder / "results.jsonl", []
    with (folder / "lock").open("a") as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            commit = newest(copy)
        except (BlockingIOError, subprocess.CalledProcessError, ValueError) as error:
            print(f"nothing ran in {folder}:", "a run is going on" if isinstance(error, BlockingIOError) else error)
            return 2
        text = path.read_text() if path.exists() else ""
        for line in text.splitlines():
            with contextlib.suppress(ValueError):  # a line that a crash cut off is no result
                past.append(json.loads(line))
        for one in past:
            if one["commit"] == commit and (one["verdict"] == "PASS" or one["verdict"] == "FAIL" and one["failed"]):
                print(f"nothing to do: {commit[:10]} ended as {one['verdict']}, {one['at']}")
                return CODE[one["verdict"]]
        at = datetime.datetime.now().astimezone().isoformat(timespec="seconds")
        verdict, failed = run(copy)
        with path.open("a") as out:
            out.write("\n" if text and not text.endswith("\n") else "")
            out.write(json.dumps({"at": at, "commit": commit, "verdict": verdict, "failed": failed}) + "\n")
        print(f"daily: {verdict} at {commit[:10]}")
        if verdict != "PASS":
            since = [f"{one['commit']}..{commit}" for one in past if one["verdict"] == "PASS"][-1:]
            merges = [git(copy, "log", "--first-parent", "--format=  %h %s", one) for one in since]
            print(*(["merged since the last pass:", *merges] if since else ["no run has passed before"]), sep="\n")
        return CODE[verdict]


if __name__ == "__main__":
    if len(sys.argv) != 2 or sys.argv[1].startswith("-"):
        print(__doc__)
        sys.exit(2)
    sys.exit(main(Path(sys.argv[1]).resolve()))
