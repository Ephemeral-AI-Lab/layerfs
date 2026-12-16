"""Unit tests for native macOS benchmark environment probing, runner, and PR report rendering."""

from __future__ import annotations

from pathlib import Path
import stat
import sys
import tempfile
import unittest
from unittest.mock import patch

REPO_ROOT = Path(__file__).resolve().parents[3]
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from tools.bench.macos.env import (
    BinaryInfo,
    MacHostInfo,
    RouteProbeResult,
    _detect_mount_fstype,
    _find_macos_route_node,
    _parse_marketing_model,
    build_mac_env_dict,
    probe_macos_route,
)
from tools.bench.macos.report import parse_suite_report, render_pr_comment
from tools.bench.macos.run import main as run_main, resolve_suite_plan


class MacosBenchTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = Path(tempfile.mkdtemp(prefix="lfs-macos-bench-test-"))

    def test_parse_marketing_model_and_doctor_node(self) -> None:
        hw_out = "Hardware:\n    Hardware Overview:\n      Model Name: MacBook Air\n      Model Identifier: Mac14,2\n"
        self.assertEqual(_parse_marketing_model(hw_out), "MacBook Air")
        self.assertIsNone(_find_macos_route_node({"machines": [{"id": "macos-host", "status": "ok"}]}))
        notice = {
            "machines": [
                {
                    "id": "macos-host",
                    "status": "notice",
                    "check": "machine.macos_route",
                    "evidence": {"route": "nfs", "reason": "version_below_27"},
                }
            ]
        }
        node = _find_macos_route_node(notice)
        assert node is not None
        self.assertEqual(node["evidence"]["reason"], "version_below_27")
        with patch("tools.bench.macos.env._run_text", return_value="127.0.0.1:/export on /private/tmp/ws (nfs, nodev, nosuid)"):
            with patch.object(Path, "resolve", return_value=Path("/private/tmp/ws")):
                self.assertEqual(_detect_mount_fstype(Path("/tmp/ws")), "nfs")

    def test_probe_macos_route_parses_apfs_and_nfs_notice(self) -> None:
        fake_cli = self.tmp / "layerfs"
        fake_cli.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
        fake_cli.chmod(fake_cli.stat().st_mode | stat.S_IXUSR)
        root = self.tmp / "root"
        (root / "home").mkdir(parents=True)

        with patch("tools.bench.macos.env._run_cli_json", return_value={"machines": [{"id": "macos-host", "status": "ok"}]}):
            res = probe_macos_route(fake_cli, root, route_mode="auto", probe_mount=False)
            self.assertEqual(res.effective_route, "apfs")
            self.assertIsNone(res.fallback_reason)

        doctor_nfs = {
            "machine": "macos-host",
            "status": "notice",
            "check": "machine.macos_route",
            "message": "macOS host mount route fell back to NFSv3: macOS version 15.7 is below 27",
            "evidence": {
                "route": "nfs",
                "configured": "auto",
                "reason": "version_below_27",
                "os_version": "15.7",
                "nfs_direct": False,
                "detail": None,
            },
        }
        with patch("tools.bench.macos.env._run_cli_json", return_value=doctor_nfs):
            res = probe_macos_route(fake_cli, root, route_mode="auto", probe_mount=False)
            self.assertEqual(res.effective_route, "nfs")
            self.assertEqual(res.fallback_reason, "version_below_27")
            self.assertFalse(res.nfs_direct)

    def test_resolve_suite_plan_and_dry_run(self) -> None:
        smoke = resolve_suite_plan("smoke")
        self.assertEqual(smoke, [("fs-workspace-one-shot", "tiny-files-read", ["--case", "T1", "--size", "1k"])])
        author = resolve_suite_plan("author")
        self.assertEqual(len(author), 9)
        full = resolve_suite_plan("full")
        self.assertEqual(len(full), 21)

        rc = run_main(["--profile", "smoke", "--work-dir", str(self.tmp / "work"), "--dry-run"])
        self.assertEqual(rc, 0)

    def test_parse_suite_report_and_render_pr_comment(self) -> None:
        rep = self.tmp / "report.md"
        rep.write_text(
            "# tiny-files-read — 2026-12-16\n\n"
            "## Run\n\n"
            "| Item | Value |\n| --- | --- |\n"
            "| Host load | 1-minute load average 2.10 → 2.30 |\n"
            "| Wall time | 1.8 s for the whole suite |\n\n"
            "## Results\n\n"
            "| Case | Size | Mount | Exec | Commit | Unmount |\n"
            "| --- | --- | ---: | ---: | ---: | ---: |\n"
            "| T1 | 1k | 38.2 | 120.4 | 11.1 | 14.2 |\n\n"
            "### By size\n\n| Case | Phase | 1k |\n| --- | --- | ---: |\n| T1 | Mount | 38.2 |\n\n"
            "## Failed and unrun rows\n\n"
            "| Case | Size | Outcome | Reason |\n| --- | --- | --- | --- |\n| none | — | — | — |\n\n"
            "## Cleanup\n\nCOMPLETE (all tracked resources released)\n",
            encoding="utf-8",
        )
        parsed = parse_suite_report(rep)
        self.assertEqual(len(parsed["workspace_rows"]), 1)
        self.assertEqual(parsed["wall_s"], 1.8)

        host = MacHostInfo("Mac14,2", "MacBook Air", "Apple M2", 8, 16.0, "27.2.1", "26B131", "macOS 27.2.1 (26B131)", "arm64")
        binary = BinaryInfo("/bin/layerfs", "/bin/layerfs-daemon", "a" * 64, "b" * 64, "8842aa84f1" + "0" * 30, "2.0.0", False)
        route = RouteProbeResult("auto", "apfs", None, "", "", None, "apfs")
        env_payload = build_mac_env_dict(binary=binary, host=host, route_probe=route, work_dir=self.tmp / "w", bench_commit="adfa4f4")
        md = render_pr_comment(
            env_payload=env_payload,
            profile="smoke",
            date_str="2026-12-16",
            suite_reports={"tiny-files-read": parsed},
        )
        self.assertIn("MacBook Air (`Mac14,2`)", md)
        self.assertIn("Apple M2 / 8 CPUs", md)
        self.assertIn("16 GiB", md)
        self.assertIn("macOS 27.2.1 (26B131)", md)
        self.assertIn("APFSX", md)
        self.assertIn("mount_fstype=apfs", md)
        self.assertIn("| tiny-files-read | T1 | 1k | 38.2 | 120.4 | 11.1 | 14.2 |", md)


if __name__ == "__main__":
    unittest.main()
