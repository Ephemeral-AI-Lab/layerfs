"""Unit tests for skills/develop-in-layerfs/examples/rust_build.py."""

import argparse
import base64
import gzip
import importlib.util
import io
import json
import os
import subprocess
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parent.parent
RUST_BUILD = ROOT / "skills" / "develop-in-layerfs" / "examples" / "rust_build.py"


def load_rust_build(path=RUST_BUILD):
    spec = importlib.util.spec_from_file_location("rust_build_under_test", path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def pack_long(text):
    return base64.b64encode(gzip.compress(text.encode())).decode()


def completed(returncode=0, stdout="", stderr=""):
    return subprocess.CompletedProcess(args=[], returncode=returncode, stdout=stdout, stderr=stderr)


def sample_conf():
    return {
        "source": "src/demo",
        "toolchain": "",
        "image": "demo:local",
        "machine": "docker",
        "build": "test --locked --workspace --tests --no-run",
        "check": "clippy --locked --workspace --all-targets -- -D warnings",
        "env": {},
        "cargo_config": "",
        "limit": 120,
        "built": "a" * 64,
        "branch": "main-build-1",
        "saved_at": 100,
        "since": 978400000,
    }


def is_unlogged(env):
    return env is not None and env.get("LAYERFS_LOGS") == "0" and "LAYERFS_LOGS_TAG" not in env


def keeps_tag(env, tag="gh:layerfs:1990"):
    if env is None:
        return os.environ.get("LAYERFS_LOGS_TAG") == tag and os.environ.get("LAYERFS_LOGS") != "0"
    return env.get("LAYERFS_LOGS_TAG") == tag and env.get("LAYERFS_LOGS") != "0"


def exec_calls(recorded):
    return [(args[4], env) for args, env in recorded if args[1:3] == ["workspace", "exec"]]


def meta_json():
    return json.dumps(
        {
            "workspace_members": ["pkg#0.1.0"],
            "resolve": {"nodes": [{"id": "pkg#0.1.0", "features": []}]},
            "packages": [
                {
                    "id": "pkg#0.1.0",
                    "name": "demo",
                    "manifest_path": "/layerfs/workspaces/build-src/Cargo.toml",
                    "targets": [{"name": "unit", "kind": ["test"], "test": True, "required-features": []}],
                }
            ],
        }
    )


def stats_json():
    return json.dumps({"cpus": 4, "memory_total_bytes": 16 << 30, "memory_used_bytes": 4 << 30})


class RustBuildTests(unittest.TestCase):
    def setUp(self):
        self.rb = load_rust_build()
        self.tag_patch = mock.patch.dict(
            os.environ,
            {"LAYERFS_LOGS": "1", "LAYERFS_LOGS_TAG": "gh:layerfs:1990", "LAYERFS_CALLER": "tester"},
            clear=False,
        )
        self.tag_patch.start()
        self.addCleanup(self.tag_patch.stop)

    def test_drop_passes_discard_on_unmount(self):
        recorded = []

        def fake_run(args, **kwargs):
            recorded.append((args, kwargs.get("env")))
            return completed(0, "{}")

        with mock.patch.object(self.rb.subprocess, "run", side_effect=fake_run):
            self.rb.drop("dx-gh-1990", "build-src")

        self.assertEqual(len(recorded), 1)
        args, env = recorded[0]
        self.assertEqual(args, [self.rb.LFS, "workspace", "unmount", "dx-gh-1990:build-src", "--discard", "--json"])
        self.assertTrue(keeps_tag(env))

    def test_drop_falls_back_without_discard_on_exit_2_unknown_option_discard(self):
        long_stderr = "layerfs: workspace.unmount: unknown option --discard\n" + ("x" * 700)
        for stderr in (
            "layerfs: workspace.unmount: unknown option --discard\n"
            "accepted options: --text, --json, --detail, --caller",
            long_stderr,
        ):
            with self.subTest(stderr_len=len(stderr)):
                recorded = []

                def fake_run(args, **kwargs):
                    recorded.append((args, kwargs.get("env")))
                    if "--discard" in args:
                        return completed(2, "", stderr)
                    return completed(0, "{}")

                with mock.patch.object(self.rb.subprocess, "run", side_effect=fake_run):
                    self.rb.drop("dx-gh-1990", "build-src")

                self.assertEqual(
                    [args for args, _ in recorded],
                    [
                        [self.rb.LFS, "workspace", "unmount", "dx-gh-1990:build-src", "--discard", "--json"],
                        [self.rb.LFS, "workspace", "unmount", "dx-gh-1990:build-src", "--json"],
                    ],
                )
                self.assertTrue(all(keeps_tag(env) for _, env in recorded))

    def test_drop_does_not_retry_other_refusals(self):
        cases = (
            ("busy_exit_125", 125, "", '{"error":"Busy","message":"workspace busy"}'),
            ("runtime_unknown_option_exit_125", 125, "", "worker: unknown option --discard"),
            ("wrong_unknown_option_exit_2", 2, "", "layerfs: workspace.unmount: unknown option --json"),
        )
        for label, rc, stdout, stderr in cases:
            with self.subTest(case=label):
                recorded = []

                def fake_run(args, **kwargs):
                    recorded.append(args)
                    return completed(rc, stdout, stderr)

                with mock.patch.object(self.rb.subprocess, "run", side_effect=fake_run):
                    with self.assertRaises(self.rb.Refused):
                        self.rb.drop("dx-gh-1990", "build-src")

                self.assertEqual(len(recorded), 1)
                self.assertIn("--discard", recorded[0])

    def test_drop_ignores_not_mounted_on_fallback(self):
        recorded = []

        def fake_run(args, **kwargs):
            recorded.append((args, kwargs.get("env")))
            if "--discard" in args:
                return completed(2, "", "layerfs: workspace.unmount: unknown option --discard")
            return completed(1, '{"error":"NotMounted","message":"not mounted"}', "")

        with mock.patch.object(self.rb.subprocess, "run", side_effect=fake_run):
            self.rb.drop("dx-gh-1990", "build-src")

        self.assertEqual(len(recorded), 2)
        self.assertTrue(all(keeps_tag(env) for _, env in recorded))

    def test_run_must_long_strip_logs_by_default_and_preserve_when_logged(self):
        recorded = []

        def fake_run(args, **kwargs):
            recorded.append((args, kwargs.get("env")))
            cmd = args[4]
            if "tail -c" in cmd:
                return completed(0, pack_long("payload"), "")
            return completed(0, "ok", "")

        with mock.patch.object(self.rb.subprocess, "run", side_effect=fake_run):
            self.rb.run("box:build-src", "echo probe")
            self.rb.must("box:build-src", "echo must")
            rc, out, _ = self.rb.long("box:build-src", "echo long")
            self.rb.run("box:build-src", "cargo test", logged=True)

        self.assertEqual((rc, out), (0, "payload"))
        execs = exec_calls(recorded)
        self.assertEqual(len(execs), 5)
        for cmd, env in execs[:4]:
            self.assertTrue(is_unlogged(env), cmd)
        self.assertTrue(keeps_tag(execs[4][1]), execs[4][0])
        self.assertEqual(os.environ.get("LAYERFS_LOGS_TAG"), "gh:layerfs:1990")
        self.assertEqual(os.environ.get("LAYERFS_LOGS"), "1")

    def test_run_respects_caller_log_env_variants(self):
        recorded = []

        def fake_run(args, **kwargs):
            recorded.append((args, kwargs.get("env")))
            return completed(0, "ok", "")

        with (
            mock.patch.dict(os.environ, {"LAYERFS_LOGS": "0", "LAYERFS_LOGS_TAG": "gh:layerfs:1990"}, clear=False),
            mock.patch.object(self.rb.subprocess, "run", side_effect=fake_run),
        ):
            self.rb.run("box:build-src", "cargo test", logged=True)

        env_no_unset = dict(os.environ)
        env_no_unset.pop("LAYERFS_LOGS", None)
        with (
            mock.patch.dict(os.environ, env_no_unset, clear=True),
            mock.patch.object(self.rb.subprocess, "run", side_effect=fake_run),
        ):
            self.rb.run("box:build-src", "echo probe")

        self.assertIsNone(recorded[0][1])
        self.assertTrue(is_unlogged(recorded[1][1]))

    def test_mount_preserves_logs_tag(self):
        recorded = []

        def fake_run(args, **kwargs):
            recorded.append((args, kwargs.get("env")))
            return completed(0, json.dumps({"commit": "b" * 64}))

        with mock.patch.object(self.rb.subprocess, "run", side_effect=fake_run):
            commit = self.rb.mount("src/demo", "task", "box", "build-src")

        self.assertEqual(commit, "b" * 64)
        self.assertEqual(recorded[0][0][:3], [self.rb.LFS, "workspace", "mount"])
        self.assertTrue(keeps_tag(recorded[0][1]))

    def test_housekeeping_helpers_suppress_logs(self):
        recorded = []
        long_payload = [""]

        def fake_run(args, **kwargs):
            recorded.append((args, kwargs.get("env")))
            sub = args[1:3]
            if sub == ["machine", "stats"]:
                return completed(0, stats_json())
            if sub == ["branch", "get"]:
                return completed(0, json.dumps({"commit": "c" * 64}))
            if sub in (["branch", "fork"], ["workspace", "unmount"], ["workspace", "commit"]):
                return completed(0, "{}")
            if sub == ["workspace", "mount"]:
                return completed(0, json.dumps({"commit": "b" * 64}))
            if sub == ["file", "read"]:
                return completed(0, json.dumps({"text": json.dumps(sample_conf())}))
            if sub in (["file", "write"], ["branch", "publish"]):
                return completed(0, "{}")
            if sub in (["sandbox", "create"], ["sandbox", "remove"]):
                return completed(0, "{}")
            if sub == ["commit", "diff"]:
                return completed(0, json.dumps({"items": []}))
            if sub == ["workspace", "exec"]:
                cmd = args[4]
                if "> ~/long;" in cmd:
                    long_payload[0] = meta_json() if "metadata" in cmd else ""
                    return completed(0, "")
                if "tail -c" in cmd:
                    return completed(0, pack_long(long_payload[0]), "")
                if "/proc/loadavg" in cmd:
                    return completed(0, "1/100\n1/100\n1/100\n1/100\n")
                if "date +%s.%N" in cmd:
                    return completed(0, "200.0\n")
                if "date +%s" in cmd:
                    return completed(0, "200\n")
                if "cat ~/owner" in cmd:
                    return completed(0, "otherhost 99999\n")
                return completed(0, "")
            raise AssertionError(f"unexpected call: {args}")

        conf = sample_conf()
        args = argparse.Namespace(build="bld/demo", task="dx-gh-1990")
        with mock.patch.object(self.rb.subprocess, "run", side_effect=fake_run), redirect_stdout(io.StringIO()):
            self.rb.jobs(conf, "dx-gh-1990:build-src")
            self.rb.leftover("dx-gh-1990")
            self.rb.times_of("dx-gh-1990:build-src")
            self.rb.note_times("dx-gh-1990:build-src", "b" * 64, {"README.md": "200.0"})
            self.rb.set_times(conf, "dx-gh-1990:build-src", "b" * 64)
            self.rb.passes("dx-gh-1990:build-target", "b" * 64, "build")
            self.rb.passed("dx-gh-1990", "build")
            self.rb.targets(conf, "dx-gh-1990:build-src")
            self.rb.c_start(args)
            self.rb.keep("bld/demo", dict(conf), "dx-gh-1990:build-target", "mine", "line", "b" * 64, 10, "b" * 64)
            self.rb.begin("dx-gh-1990")
            self.rb.end("dx-gh-1990")
            self.rb.c_done(argparse.Namespace(build="bld/demo", task="dx-gh-1990", branch="task", source_branch="main"))

        execs = exec_calls(recorded)
        self.assertGreater(len(execs), 10)
        for cmd, env in execs:
            self.assertTrue(is_unlogged(env), cmd)
        mounts = [env for a, env in recorded if a[1:3] == ["workspace", "mount"]]
        commits = [env for a, env in recorded if a[1:3] == ["workspace", "commit"]]
        self.assertTrue(mounts and all(keeps_tag(env) for env in mounts))
        self.assertTrue(commits and all(keeps_tag(env) for env in commits))

    def test_build_logs_only_cargo_command_and_hides_zero_warning_and_network_greps(self):
        for kind, fail in (("build", False), ("check", False), ("build", True)):
            with self.subTest(kind=kind, fail=fail):
                recorded = []

                def fake_run(args, **kwargs):
                    recorded.append((args, kwargs.get("env")))
                    sub = args[1:3]
                    if sub == ["workspace", "mount"]:
                        return completed(0, json.dumps({"commit": "b" * 64}))
                    if sub == ["workspace", "unmount"]:
                        return completed(0, "{}")
                    if sub == ["commit", "diff"]:
                        return completed(0, json.dumps({"items": [{"path": "/src/lib.rs", "change": "modified"}]}))
                    if sub == ["machine", "stats"]:
                        return completed(0, stats_json())
                    if sub == ["workspace", "exec"]:
                        cmd = args[4]
                        if cmd.startswith("cargo "):
                            return completed(1 if fail else 0, "1\n", "")
                        if "grep '^warning'" in cmd:
                            return completed(1, "0\n", "")
                        if "grep -qE 'signal:" in cmd:
                            return completed(1, "", "")
                        if "/proc/loadavg" in cmd:
                            return completed(0, "1/100\n1/100\n1/100\n1/100\n")
                        if "tail -c" in cmd:
                            return completed(0, pack_long("a" * 64 + "\n"), "")
                        if "date +%s.%N" in cmd:
                            return completed(0, "200.0\n")
                        if "cat .task/base" in cmd:
                            return completed(0, "a" * 64 + "\n")
                        return completed(0, "")
                    raise AssertionError(f"unexpected call: {args}")

                with mock.patch.object(self.rb.subprocess, "run", side_effect=fake_run), redirect_stdout(io.StringIO()):
                    rc, _ = self.rb.build(sample_conf(), "dx-gh-1990", "task", kind)

                self.assertEqual(rc, 1 if fail else 0)
                execs = exec_calls(recorded)
                logged = [cmd for cmd, env in execs if keeps_tag(env)]
                unlogged = [cmd for cmd, env in execs if is_unlogged(env)]
                self.assertEqual(len(logged) + len(unlogged), len(execs), execs)
                self.assertEqual(len(logged), 1, logged)
                self.assertTrue(logged[0].startswith("cargo "), logged[0])
                if fail:
                    self.assertTrue(any("grep -qE 'signal:" in cmd for cmd in unlogged))
                else:
                    self.assertTrue(any("grep '^warning'" in cmd for cmd in unlogged))
                self.assertTrue(any("touch -c" in cmd for cmd in unlogged))
                self.assertTrue(any("/proc/loadavg" in cmd for cmd in unlogged))
                self.assertTrue(any("cat .task/base" in cmd for cmd in unlogged))
                self.assertTrue(all(keeps_tag(env) for a, env in recorded if a[1:3] == ["workspace", "mount"]))
                unmounts = [a for a, _ in recorded if a[1:3] == ["workspace", "unmount"]]
                self.assertTrue(unmounts and all("--discard" in a for a in unmounts))

    def test_programs_doc_tests_and_c_run_log_only_user_command(self):
        exe_line = json.dumps(
            {
                "manifest_path": "/layerfs/workspaces/build-src/Cargo.toml",
                "target": {"name": "unit"},
                "profile": {"test": True},
                "executable": "/layerfs/workspaces/build-target/debug/deps/unit-abc123",
            }
        )

        def make_fake(recorded, kind):
            long_payload = [""]

            def fake_run(args, **kwargs):
                recorded.append((args, kwargs.get("env")))
                sub = args[1:3]
                if sub == ["workspace", "mount"]:
                    return completed(0, json.dumps({"commit": "a" * 64}))
                if sub == ["workspace", "unmount"]:
                    return completed(0, "{}")
                if sub == ["commit", "diff"]:
                    return completed(0, json.dumps({"items": []}))
                if sub == ["machine", "stats"]:
                    return completed(0, stats_json())
                if sub == ["file", "read"]:
                    return completed(0, json.dumps({"text": json.dumps(sample_conf())}))
                if sub == ["branch", "get"]:
                    return completed(0, json.dumps({"commit": "a" * 64}))
                if sub == ["workspace", "exec"]:
                    cmd = args[4]
                    if "> ~/long;" in cmd:
                        if kind == "programs":
                            long_payload[0] = meta_json() if "metadata" in cmd else exe_line + "\n"
                        else:
                            long_payload[0] = ""
                        return completed(0, "")
                    if "tail -c" in cmd:
                        return completed(0, pack_long(long_payload[0]), "")
                    if "cat .task/build" in cmd:
                        return completed(0, "a" * 64 + "\n")
                    if "date +%s.%N" in cmd:
                        return completed(0, "200.0\n")
                    if "/proc/loadavg" in cmd:
                        return completed(0, "1/100\n1/100\n1/100\n1/100\n")
                    if "cargo " in cmd and "runner=" in cmd:
                        return completed(0, "RAN unit-abc123\nRESULT 1 0 0\n")
                    if "cargo " in cmd and "--doc" in cmd:
                        return completed(0, "=test result: ok. 1 passed; 0 failed; 0 ignored;\n")
                    return completed(0, "")
                raise AssertionError(f"unexpected call: {args}")

            return fake_run

        cases = (
            (
                "programs",
                lambda: self.rb.programs(
                    sample_conf(), argparse.Namespace(task="dx-gh-1990", branch="task"), ["demo/unit"], []
                ),
                "runner=",
                "--message-format=json",
            ),
            (
                "doc_tests",
                lambda: self.rb.doc_tests(sample_conf(), argparse.Namespace(task="dx-gh-1990", branch="task"), []),
                "--doc",
                "/proc/loadavg",
            ),
            (
                "c_run",
                lambda: self.rb.c_run(
                    argparse.Namespace(
                        build="bld/demo", task="dx-gh-1990", branch="task", name="echo", args=["hi"], after=[]
                    )
                ),
                "echo hi",
                "touch running",
            ),
        )
        for kind, call, expect_logged, expect_unlogged in cases:
            with self.subTest(kind=kind):
                recorded = []
                with (
                    mock.patch.object(self.rb.subprocess, "run", side_effect=make_fake(recorded, kind)),
                    redirect_stdout(io.StringIO()),
                ):
                    call()
                execs = exec_calls(recorded)
                logged = [cmd for cmd, env in execs if keeps_tag(env)]
                unlogged = [cmd for cmd, env in execs if is_unlogged(env)]
                self.assertEqual(len(logged) + len(unlogged), len(execs), execs)
                self.assertEqual(len(logged), 1, logged)
                self.assertIn(expect_logged, logged[0])
                self.assertTrue(any(expect_unlogged in cmd for cmd in unlogged), unlogged)
                self.assertTrue(all(keeps_tag(env) for a, env in recorded if a[1:3] == ["workspace", "mount"]))
                unmounts = [a for a, _ in recorded if a[1:3] == ["workspace", "unmount"]]
                self.assertTrue(unmounts and all("--discard" in a for a in unmounts))


if __name__ == "__main__":
    unittest.main()
