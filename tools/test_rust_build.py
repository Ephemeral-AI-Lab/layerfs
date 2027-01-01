"""Only user checks carry the check tag. The executed command returns the test verdict."""

import importlib.util
import io
import json
import os
import subprocess
import sys
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
import sandbox_plan as sandbox

HELPER = Path(__file__).resolve().parents[1] / "skills/develop-in-layerfs/examples/rust_build.py"
SPEC = importlib.util.spec_from_file_location("rust_build", HELPER)
rb = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(rb)


class SandboxTests(unittest.TestCase):
    def test_only_mount_only_tests_are_set_aside_in_a_mixed_program(self):
        selection = sandbox.test_selection
        with (
            patch.object(selection, "metadata"),
            patch.object(selection, "mount_targets", return_value=[("p", "t", "mount")]),
            patch.object(selection, "BOTH_HALVES", {("p", "t", "mount::shared")}),
            patch.object(
                sandbox.run_tests,
                "listed",
                side_effect=[
                    ["mount::ignored"],
                    [
                        "mount::ignored",
                        "mount::shared",
                        "mount::one",
                        "plain",
                    ],
                ],
            ),
        ):
            rows = list(sandbox.plan({"/deps/t-abc": "p/t", "/deps/u-abc": "p/u"}))
        self.assertEqual(rows, [("/deps/t-abc", "mount::one", "default --mount")])

    def test_database_and_listener_requirements(self):
        with patch.dict(os.environ, {}, clear=True):
            self.assertIn("PostgreSQL", sandbox.requirement(sandbox.POSTGRES, set()))
            os.environ["LAYERFS_TEST_POSTGRES_URL"] = "dbname=scratch"
            self.assertIsNone(sandbox.requirement(sandbox.POSTGRES, set()))
        for key in sandbox.LISTENER:
            self.assertIn("listener", sandbox.requirement(key, set()))

    def test_status_distinguishes_partial_and_older_full_reports(self):
        args = SimpleNamespace(build="build/demo", source_branch="main", task=None)
        report = {"tested": "abc", "programs": 1, "passed": 3, "failing": {}, "new": []}
        with (
            patch.object(rb, "settings", return_value={"source": "src/demo", "built": "abc"}),
            patch.object(rb, "head", return_value="abc"),
            patch.object(rb, "changed", return_value=set()),
            patch.object(rb, "saved", return_value=report),
        ):
            with redirect_stdout(io.StringIO()) as full:
                rb.c_status(args)
            self.assertIn("last full test run", full.getvalue())
            report["skipped"] = 1
            with redirect_stdout(io.StringIO()) as partial:
                rb.c_status(args)
            self.assertNotIn("full test run", partial.getvalue())
            self.assertIn("INCOMPLETE: 1 skip reports", partial.getvalue())


class EvidenceTests(unittest.TestCase):
    def setUp(self):
        self.enterContext(patch.dict(os.environ, LAYERFS_LOGS="1", LAYERFS_LOGS_TAG="gh:layerfs:1990"))
        self.enterContext(redirect_stdout(io.StringIO()))
        self.calls = []
        self.enterContext(patch.object(rb, "unmount_options", return_value=()))
        self.enterContext(patch.object(rb.subprocess, "run", side_effect=self.cli))
        self.conf = {
            "machine": "docker",
            "source": "src/demo",
            "build": "test --no-run",
            "check": "check",
            "toolchain": "",
            "env": {},
        }
        self.args = SimpleNamespace(
            task="demo", branch=None, build="build/demo", name="echo", check=True, args=[], after=[]
        )

    def cli(self, argv, **kwargs):
        env = kwargs.get("env") or os.environ
        op, cmd = argv[2], argv[4] if argv[2] == "exec" else ""
        self.calls.append((op, cmd, env.get("LAYERFS_LOGS"), env.get("LAYERFS_LOGS_TAG")))
        if op == "stats":
            stats = {"cpus": 2, "memory_total_bytes": 4 << 30, "memory_used_bytes": 0}
            return subprocess.CompletedProcess(argv, 0, json.dumps(stats), "")
        if op == "mount":
            return subprocess.CompletedProcess(argv, 0, '{"commit":"abc"}', "")
        if cmd.startswith("grep '^warning'"):
            return subprocess.CompletedProcess(argv, 1, "0\n", "")
        out = ""
        if "/proc/loadavg" in cmd:
            out = "1/100\n"
        return subprocess.CompletedProcess(argv, 0, out, "")

    def assert_check(self, prefix):
        tagged = [cmd for op, cmd, _, tag in self.calls if tag == "gh:layerfs:1990:check"]
        self.assertEqual(len(tagged), 1)
        self.assertTrue(tagged[0].startswith(prefix))
        for op, cmd, logs, tag in self.calls:
            expected = "gh:layerfs:1990:check" if op == "exec" and cmd == tagged[0] else "gh:layerfs:1990"
            self.assertEqual((logs, tag), ("1", expected), cmd)
        self.assertEqual([op for op, *_ in self.calls].count("mount"), 1)

    def test_build_and_check_skip_zero_warning_probe(self):
        with patch.object(rb, "set_times"), patch.dict(os.environ, JOBS="6"):
            for kind in ("build", "check"):
                with self.subTest(kind=kind):
                    self.calls.clear()
                    self.assertEqual(rb.build(self.conf, "demo", "demo", kind, execute=rb.check), (0, "abc"))
                    self.assert_check("cargo ")
                    self.assertTrue(any("-j 6" in cmd for _, cmd, *_ in self.calls))
                    self.assertTrue(any(cmd.startswith("grep '^warning'") for _, cmd, *_ in self.calls))

    def test_only_the_test_command_is_a_check(self):
        os.environ.pop("JOBS", None)
        result = {"passed": 1, "failed": 0, "ignored": 0, "missing": [], "failing": [], "programs": 1, "said": ""}

        def answer(ws, command, **kwargs):
            kwargs.pop("execute")(ws, command, **kwargs)
            return 0, json.dumps(result), ""

        with (
            patch.object(rb, "targets", return_value=({"demo/t": set()}, {"m": "demo"})),
            patch.object(rb, "set_times"),
            patch.object(rb, "long", side_effect=answer),
        ):
            for doc in (False, True):
                self.calls.clear()
                self.assertEqual(rb.programs(self.conf, self.args, ["demo/t"], [], doc=doc)["passed"], 1)
                self.assert_check("python3 -B")
                self.assertTrue(any("/proc/loadavg" in cmd for _, cmd, *_ in self.calls))
            self.calls.clear()
            rb.programs(self.conf, self.args, [], [])
            self.assertFalse(any(tag.endswith(":check") for *_, tag in self.calls))

    def test_only_explicit_run_checks_are_designated(self):
        with (
            patch.object(rb, "settings", return_value=self.conf),
            patch.object(rb, "set_times"),
            patch.object(rb, "long", return_value=(0, "", "")),
        ):
            self.args.check = False
            self.assertEqual(rb.c_run(self.args), 0)
            self.assertFalse(any(tag.endswith(":check") for *_, tag in self.calls))
            self.calls.clear()
            self.args.check = True
            self.assertEqual(rb.c_run(self.args), 0)
        self.assert_check("exec 2>&1")

    def test_run_flag_cannot_swallow_the_command(self):
        for words in (["--check", "cargo test"], ["cargo test", "--check"]):
            args = rb.arguments(["run", "build/demo", "demo", *words])
            self.assertEqual((args.name, args.check), ("cargo test", True))

    def test_replace_before_setup_preserves_unspecified_lint(self):
        words = ["--replace", "setup", "build/demo"]
        self.assertIsNone(rb.arguments(words).check)
        self.assertEqual(rb.arguments([*words, "--check", "clippy --locked"]).check, "clippy --locked")

    def test_missing_run_command_is_refused(self):
        with patch.object(sys, "stderr", io.StringIO()), self.assertRaises(SystemExit) as result:
            rb.arguments(["run", "build/demo", "demo", "--check"])
        self.assertEqual(result.exception.code, 2)

    def test_unmount_refusal_is_never_replayed(self):
        dirty = subprocess.CompletedProcess([], 125, "", '{"error":"Dirty"}')
        with patch.object(rb.subprocess, "run", return_value=dirty) as call, self.assertRaises(rb.Refused):
            rb.drop("demo", rb.SRC)
        call.assert_called_once()

    def test_interrupted_check_never_reads_a_previous_report(self):
        with (
            patch.object(rb, "run", return_value=(125, "", "interrupted")),
            patch.object(rb, "must") as fetch,
            self.assertRaisesRegex(rb.Refused, "interrupted"),
        ):
            rb.long("demo:build-src", "test", execute=rb.check)
        fetch.assert_not_called()

    def test_disabled_logging_stays_disabled(self):
        os.environ["LAYERFS_LOGS"] = "0"
        rb.check("demo:build-src", "cargo test")
        self.assertEqual(self.calls[0][2:], ("0", "gh:layerfs:1990"))


class CargoTests(unittest.TestCase):
    """Use real Cargo and libtest with no dependencies or network."""

    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory(dir=os.getenv("CARGO_TARGET_DIR")))).resolve()
        (self.root / "Cargo.toml").write_text('[package]\nname="demo"\nversion="0.1.0"\nedition="2021"\n')
        (self.root / "tests").mkdir()
        (self.root / "tests/a.rs").write_text(
            '#[test] fn bad() { println!("RESULT 999 0 0"); panic!("bad"); }\n'
            "#[test] fn slow() { std::thread::sleep(std::time::Duration::from_secs(30)); }\n"
        )
        (self.root / "tests/b.rs").write_text(
            '#[test] fn good() { assert_eq!(std::env::current_dir().unwrap(), std::path::Path::new(env!("CARGO_MANIFEST_DIR"))); }\n'
        )

    def cargo(self, wanted, *args, doc=False, bulk=False):
        words = ["cargo", "test", "--offline", *(["--doc"] if doc else ["--tests", "--no-run"])]
        request = {
            "cargo": words,
            "names": {str(self.root / "Cargo.toml"): "demo"},
            "todo": wanted,
            "args": args,
            "limit": 1,
            "quiet": False,
            "doc": doc,
            "bulk": bulk,
        }
        proc = subprocess.run(
            [sys.executable, "-B", HELPER.with_name("rust_test.py")],
            input=json.dumps(request),
            cwd=self.root,
            env=dict(
                os.environ,
                CARGO_TARGET_DIR=str(self.root / "target"),
                HOME=str(self.root),
                RUSTUP_HOME=os.environ.get("RUSTUP_HOME", str(Path.home() / ".rustup")),
            ),
            capture_output=True,
            text=True,
            check=False,
            timeout=60,
        )
        if not proc.stdout:
            self.assertNotEqual(proc.returncode, 0)
            self.assertIn("could not compile", proc.stderr)
            return proc.returncode, None
        return proc.returncode, json.loads(proc.stdout)

    def test_bulk_plan_excludes_exact_names_and_keeps_named_runs(self):
        hook = self.root / "tools/sandbox_plan.py"
        hook.parent.mkdir(parents=True)
        hook.write_text(
            'import json, sys\nprint(json.dumps([[next(iter(json.load(sys.stdin))), "good", "mount"]]))\n'
        )
        (self.root / "tests/b.rs").write_text("#[test] fn good() {} #[test] fn good_neighbor() {}")
        code, got = self.cargo(["demo/b"], bulk=True)
        self.assertEqual((code, got["passed"], got["skipped"]), (2, 1, ["demo/b good: needs mount"]))
        self.assertEqual(self.cargo(["demo/b"])[1]["passed"], 2)
        self.assertEqual(self.cargo(["demo/b"], "--exact", "good", bulk=True)[0], 0)

    def test_nested_failure_is_counted_once(self):
        (self.root / "tests/b.rs").write_text(
            '#[test] fn bad() { println!("test bad ... FAILED\\ntest result: FAILED. 0 passed; 1 failed; 0 ignored;"); panic!(); }'
        )
        code, got = self.cargo(["demo/b"])
        self.assertEqual((code, got["failed"], got["failing"]), (1, 1, ["demo/b bad"]))

    def test_failure_then_success_and_missing_results(self):
        code, got = self.cargo(["demo/a", "demo/b"], "--skip", "slow", "--nocapture")
        self.assertEqual((code, got["passed"], got["failing"]), (1, 1, ["demo/a bad"]))
        self.assertEqual(self.cargo(["demo/b"])[0], 0)
        self.assertEqual(self.cargo(["demo/b"], "absent")[0], 2)
        self.assertEqual(self.cargo(["demo/b", "demo/missing"])[0], 2)
        code, got = self.cargo(["demo/a"], "slow")
        self.assertEqual((code, got["failing"]), (1, ["demo/a (stopped after 1 s)"]))

    def test_successful_return_with_a_skip_marker_is_incomplete(self):
        (self.root / "tests/b.rs").write_text('#[test] fn skip() { eprintln!("NOT_RUN: needs a Mac"); }')
        code, got = self.cargo(["demo/b"])
        self.assertEqual((code, got["skipped"]), (2, ["demo/b: NOT_RUN: needs a Mac"]))

    def test_a_build_error_returns_failure_without_reusing_a_passing_run(self):
        self.assertEqual(self.cargo(["demo/b"])[0], 0)
        (self.root / "tests/b.rs").write_text('compile_error!("broken");')
        self.assertEqual(self.cargo(["demo/b"]), (1, None))

    def test_empty_doc_tests_are_incomplete(self):
        (self.root / "src").mkdir()
        (self.root / "src/lib.rs").touch()
        self.assertEqual(self.cargo([], doc=True)[0], 2)


if __name__ == "__main__":
    unittest.main()
