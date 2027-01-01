"""Run the selected Cargo programs in the Sandbox. Also used by tools/run_tests.py."""

import contextlib
import json
import os
import re
import signal
import subprocess
import sys
import tempfile
from pathlib import Path

PASS, FAIL, INCOMPLETE = 0, 1, 2


def verdict(failed, missing, passed, may_be_empty=False):
    if failed:
        return FAIL
    return INCOMPLETE if missing or not passed and not may_be_empty else PASS


def execute(words, output, limit, **kwargs):
    """A file avoids waiting for daemons that keep stdout open. Stop the whole group."""
    run = subprocess.Popen(
        words, stdin=subprocess.DEVNULL, stdout=output, stderr=subprocess.STDOUT, start_new_session=True, **kwargs
    )
    try:
        return run.wait(timeout=limit)
    except subprocess.TimeoutExpired:
        return f"stopped after {limit} s"
    finally:
        with contextlib.suppress(ProcessLookupError, PermissionError):
            os.killpg(run.pid, signal.SIGKILL)
        run.wait()


def program(folder, binary, *args):
    """Cargo supplies the package directory and environment. Only selected programs leave a result."""
    selected = json.loads((folder / "selected").read_text())
    if binary not in selected["files"]:
        return PASS
    name = Path(binary).name
    if excluded := selected["exclude"].get(binary):
        args = [*args, "--exact", *(word for test in excluded for word in ("--skip", test))]
    with (Path.home() / f"test.{name}.log").open("wb") as log:
        code = execute([binary, *args], log, selected["limit"])
    with (folder / name).open("x") as result:
        json.dump(code, result)
    # The parent owns the verdict. A nonzero Cargo exit now always means
    # the harness itself failed, even if some programs already reported.
    return PASS


# not `field=NOT_RUN`: that is a value which was not measured, of a test that ran
SAYS_NOT_RUN = re.compile(
    r"^(?:test \S+ \.\.\. )?(.*(?<![=\w\"'])(?:NOT[_ ]RUN|SKIPPED)(?![=\w\"'])(?!\s*=)(?!:\s*0\s*$).*)",
    re.MULTILINE | re.IGNORECASE,
)
SUMMARY = re.compile(r"^test result: (ok|FAILED)\. (\d+) passed; (\d+) failed; (\d+) ignored;", re.MULTILINE)


def sandbox_plan(files, skipped):
    """Ask the project for exact exclusions inside the Sandbox. Each leaves the run incomplete."""
    hook = Path("tools/sandbox_plan.py")
    if not hook.is_file():
        return {}
    plan = subprocess.run(
        [sys.executable, "-B", hook], input=json.dumps(files), text=True, capture_output=True, timeout=120, check=True
    )
    exclude = {}
    for binary, test, reason in json.loads(plan.stdout):
        skipped.append(f"{files[binary]} {test}: needs {reason}")
        exclude.setdefault(binary, []).append(test)
    return exclude


def run_programs(run, args, names, todo, limit, missing, collect, bulk_skips):
    """Build once, then let Cargo launch the programs with each package's own environment."""
    path = Path.home() / "cargo-test.err"
    with tempfile.TemporaryDirectory() as tmp, path.open("wb") as log:
        folder = Path(tmp)
        build = subprocess.run(
            [*run, "--no-run", "--message-format=json-render-diagnostics"],
            stdout=subprocess.PIPE,
            stderr=log,
            check=False,
        )
        if build.returncode:
            sys.exit(path.read_text(errors="replace")[-6000:] or "Cargo build failed")
        files = {}
        for line in build.stdout.splitlines():
            artifact = json.loads(line)
            if artifact.get("executable") and artifact["profile"]["test"]:
                name = names[artifact["manifest_path"]] + "/" + artifact["target"]["name"]
                if name in todo:
                    files[artifact["executable"]] = name
        missing.extend(sorted(set(todo) - set(files.values())))
        exclude = sandbox_plan(files, bulk_skips) if bulk_skips is not None else {}
        (folder / "selected").write_text(json.dumps({"files": files, "limit": limit, "exclude": exclude}))
        runner = json.dumps([sys.executable, "-B", str(Path(__file__).resolve()), tmp])
        code = subprocess.call(
            [*run, "--config", 'target."cfg(all())".runner=' + runner, "--", *args],
            stdout=log,
            stderr=subprocess.STDOUT,
        )
        for binary, name in files.items():
            result = folder / Path(binary).name
            if result.exists():
                collect(name, json.loads(result.read_text()), Path.home() / f"test.{result.name}.log")
            else:
                missing.append(name)
        if code:
            sys.exit(path.read_text(errors="replace")[-6000:] or "Cargo test failed")


def tests(cargo, names, todo, args, limit, quiet, doc, bulk=False):
    got = {"programs": 0, "passed": 0, "failed": 0, "ignored": 0, "failing": [], "missing": [], "skipped": []}
    said = []

    def collect(name, code, path):
        text = path.read_text(errors="replace")
        rows = SUMMARY.findall(text)
        if not doc:
            rows = rows[-1:]  # libtest prints its own count after any test output
        if not code:
            for marker in SAYS_NOT_RUN.findall(text):
                got["skipped"].append(f"{name}: {marker.strip()}")
        for _, passed, failed, ignored in rows:
            got["passed"] += int(passed)
            got["failed"] += int(failed)
            got["ignored"] += int(ignored)
        if code or any(status != "ok" or int(failed) for status, _, failed, _ in rows):
            failures = re.findall(r"^test (.*?) \.\.\. FAILED$", text, re.MULTILINE)
            why = code if isinstance(code, str) else f"exit {code}"
            if failures and code in (0, 101):
                got["failing"].extend(name + " " + test.removesuffix(" - should panic") for test in failures)
            else:
                got["failing"].append(f"{name} ({why})")
            said.append(f"FAILED {name} ({why}), see {path}")
            if not quiet:
                said.extend(text[-8000:].splitlines()[-30:])
        elif not rows:
            got["missing"].append(name)
        got["programs"] += 1

    planned = [] if bulk and not args else None
    if not any(flag in args for flag in ("--show-output", "--nocapture", "--no-capture")):
        args = ["--show-output", *args]
    run = [word for word in cargo if word != "--no-run"]
    if "--no-fail-fast" not in run:
        run.append("--no-fail-fast")
    if doc:
        path = Path.home() / "doc.log"
        with path.open("wb") as log:
            code = execute([*run, "--", *args], log, limit)
        collect("documentation tests", code, path)
    else:
        run_programs(run, args, names, todo, limit, got["missing"], collect, planned)
    if planned:
        got["skipped"].extend(planned)
        for reason in sorted({line.rsplit(": needs ", 1)[1] for line in planned}):
            count = sum(line.endswith(": needs " + reason) for line in planned)
            said.append(f"INCOMPLETE: {reason} ({count})")
    if got["missing"]:
        said.append("NOT RUN: " + ", ".join(got["missing"]))
    elif not got["passed"] and not got["failing"]:
        said.append("NOT RUN: no test ran, check the filter and ignored tests")
    said.extend(got["skipped"][:10])
    got["said"] = "\n".join(said)
    got["failing"] = sorted(set(got["failing"]))
    print(json.dumps(got))
    return verdict(got["failing"], got["missing"] or got["skipped"], got["passed"])


if __name__ == "__main__":
    if len(sys.argv) > 1:
        sys.exit(program(Path(sys.argv[1]), *sys.argv[2:]))
    sys.exit(tests(**json.load(sys.stdin)))
