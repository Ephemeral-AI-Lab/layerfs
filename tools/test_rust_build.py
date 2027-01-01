"""The Rust helper records user checks without recording its own workspace probes."""

import importlib.util
import io
import json
import os
import subprocess
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

HELPER = Path(__file__).resolve().parents[1] / "skills/develop-in-layerfs/examples/rust_build.py"
SPEC = importlib.util.spec_from_file_location("rust_build", HELPER)
rb = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(rb)


class EvidenceTests(unittest.TestCase):
    def setUp(self):
        self.enterContext(patch.dict(os.environ, LAYERFS_LOGS="1", LAYERFS_LOGS_TAG="gh:layerfs:1990"))
        self.enterContext(redirect_stdout(io.StringIO()))
        self.calls = []
        self.enterContext(patch.object(rb.subprocess, "run", side_effect=self.cli))
        self.conf = {"source": "src/demo", "build": "test --no-run", "check": "check", "toolchain": "", "env": {}}
        self.args = SimpleNamespace(task="demo", branch=None, build="build/demo", name="echo", args=[], after=[])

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
        elif "--doc" in cmd:
            out = "=test result: ok. 1 passed; 0 failed; 0 ignored\n"
        elif "cargo-test.err" in cmd:
            out = "RAN demo-test\nRESULT 1 0 0\n"
        return subprocess.CompletedProcess(argv, 0, out, "")

    def assert_check(self, prefix):
        tagged = []
        for op, cmd, logs, tag in self.calls:
            if op == "exec" and not cmd.startswith(prefix):
                self.assertEqual((logs, tag), ("0", None), cmd)
            else:
                self.assertEqual((logs, tag), ("1", "gh:layerfs:1990"), cmd)
                if op == "exec":
                    tagged.append(cmd)
        self.assertEqual(len(tagged), 1)
        self.assertIn("mount", [op for op, *_ in self.calls])

    def test_build_and_check_skip_zero_warning_probe(self):
        with patch.object(rb, "set_times"), patch.dict(os.environ, JOBS="6"):
            for kind in ("build", "check"):
                with self.subTest(kind=kind):
                    self.calls.clear()
                    self.assertEqual(rb.build(self.conf, "demo", "demo", kind), (0, "abc"))
                    self.assert_check("cargo ")
                    self.assertTrue(any("-j 6" in cmd for _, cmd, *_ in self.calls))
                    self.assertTrue(any(cmd.startswith("grep '^warning'") for _, cmd, *_ in self.calls))

    def test_doc_tests_hide_automatic_job_probe(self):
        os.environ.pop("JOBS", None)
        with patch.object(rb, "set_times"):
            self.assertEqual(rb.doc_tests(dict(self.conf, machine="docker"), self.args, []), 0)
        self.assert_check("cargo ")
        self.assertTrue(any("/proc/loadavg" in cmd for _, cmd, *_ in self.calls))

    def test_programs_log_test_execution(self):
        artifact = {"manifest_path": "m", "target": {"name": "t"}, "profile": {"test": True}, "executable": "demo-test"}
        with (
            patch.object(rb, "targets", return_value=({"demo/t": set()}, {"m": "demo"})),
            patch.object(rb, "passed", return_value="abc"),
            patch.object(rb, "changed", return_value=set()),
            patch.object(rb, "set_times"),
            patch.object(rb, "long", return_value=(0, json.dumps(artifact), "")),
        ):
            self.assertEqual(rb.programs(self.conf, self.args, ["demo/t"], [])["passed"], 1)
        self.assert_check("cargo ")

    def test_run_logs_user_command(self):
        with (
            patch.object(rb, "settings", return_value=self.conf),
            patch.object(rb, "set_times"),
            patch.object(rb, "long", return_value=(0, "", "")),
        ):
            self.assertEqual(rb.c_run(self.args), 0)
        self.assert_check("exec 2>&1")

    def test_disabled_logging_stays_disabled(self):
        os.environ["LAYERFS_LOGS"] = "0"
        rb.run("demo:build-src", "cargo test", logged=True)
        self.assertEqual(self.calls[0][2:], ("0", "gh:layerfs:1990"))


if __name__ == "__main__":
    unittest.main()
