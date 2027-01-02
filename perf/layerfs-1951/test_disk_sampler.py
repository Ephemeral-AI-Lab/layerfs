"""Check the disk sampler with different template and transient Workspace sizes."""

import json
import tempfile
import time
import unittest
from pathlib import Path
from unittest.mock import patch

import copy_hardlinks as bench


class DiskSampler(unittest.TestCase):
    def sample(self, workspace):
        def child(binary, env, timeout):
            run = Path(env["BENCH_RUN_DIR"])
            folder = run / "overlay"
            folder.mkdir(parents=True)
            (run / "store.sqlite").write_bytes(bytes(4096))
            (run / "store.sqlite-wal").touch()
            (folder / "overlay.sqlite").write_bytes(bytes(73728))
            (folder / "other.sqlite").write_bytes(bytes(512))
            db = folder / "42.sqlite"
            if workspace:
                db.write_bytes(bytes(131072))
            time.sleep(0.1)
            if workspace:
                with db.open("ab") as handle:
                    handle.write(bytes(4096))
                db.unlink()
            return {"returncode": 0, "roots": ["same"], "process_wall_s": 0.1}

        with tempfile.TemporaryDirectory() as temp, patch.object(bench, "OUT", Path(temp)):
            (bench.OUT / "fixtures").mkdir()
            (bench.OUT / "fixtures" / "pairs_2.sqlite").write_bytes(bytes(1024))
            with patch.object(bench, "run_bin", child):
                run, stats = bench.run_measure_keep_dir("time", "main", "pairs", 2, False)
                return bench._disk_sample_pub(run, stats, "main", "AB#1")

    def test_retains_numbered_file_through_growth_and_unlink(self):
        row = self.sample(True)
        self.assertEqual(row["workspace_after_bytes"], 135168)
        self.assertEqual(row["overlay_after_bytes"], 73728)
        self.assertEqual(row["store_delta_kb"], 3)

    def test_local_report_uses_build_manifest_and_observed_results(self):
        with tempfile.TemporaryDirectory() as temp, patch.object(bench, "OUT", Path(temp)):
            out = bench.OUT
            (out / "bin").mkdir()
            builds = {}
            for arm in ("main", "change"):
                binary = out / "bin" / f"time_{arm}"
                binary.write_bytes(arm.encode())
                builds[arm] = {"sha256": bench.sha256_file(binary)}
            (out / "timing_builds.json").write_text(json.dumps(builds))
            ids = {"layerfs_store_main_commit": "base", "layerfs_store_task_commit": "task",
                   "cpus_pin": "0-1"}
            (out / "src_ids.json").write_text(json.dumps(ids))
            for name in ("quick", "large", "diag", "rss"):
                (out / f"{name}_results.json").write_text("[]")
            bench.cmd_result()
            result = json.loads((out / "result.json").read_text())
            self.assertEqual(result["pg_equivalence"]["frozen_clock_untimed_verification"]["cases"], 0)
            self.assertNotIn("10/10", str(result))
            self.assertNotIn("30-vCPU", str(result))
            self.assertIn(builds["change"]["sha256"], result["source_identity_proof"])
            self.assertIn("0-1", result["cases"]["ordinary_copy"]["none"]["env"]["cpu"])
            pins = out / "pins.json"
            pins.write_text(json.dumps({"task_measured_commit": "stale"}))
            with self.assertRaisesRegex(ValueError, "src_ids"):
                bench.cmd_result()
            pins.unlink()
            (out / "bin" / "time_main").write_bytes(b"changed")
            with self.assertRaisesRegex(ValueError, "build manifest"):
                bench.cmd_result()

    def test_missing_workspace_is_unknown(self):
        self.assertIsNone(self.sample(False)["workspace_after_bytes"])


if __name__ == "__main__":
    unittest.main()
