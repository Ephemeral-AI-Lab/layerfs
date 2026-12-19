"""The CCE image adapter adds exactly the mtab symlink and preserves the base."""

import hashlib
import io
import json
import subprocess
import sys
import tarfile
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).with_name("append_mtab_layer.py")


def blob(root, value):
    ref = "sha256:" + hashlib.sha256(value).hexdigest()
    path = root / "blobs" / "sha256" / ref[7:]
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(value)
    return ref, len(value)


class AppendMtabLayerTests(unittest.TestCase):
    def test_requires_an_oci_layout_argument(self):
        result = subprocess.run([sys.executable, str(SCRIPT)], check=False, capture_output=True, text=True, timeout=30)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("usage: append_mtab_layer.py OCI_LAYOUT_DIRECTORY", result.stderr)
        self.assertNotIn("Traceback", result.stderr)

    def test_appends_only_the_mtab_symlink(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            config_ref, config_size = blob(
                root,
                json.dumps(
                    {
                        "architecture": "amd64",
                        "os": "linux",
                        "config": {"Env": ["PATH=/usr/bin"]},
                        "rootfs": {"type": "layers", "diff_ids": []},
                    }
                ).encode(),
            )
            manifest = {
                "schemaVersion": 2,
                "mediaType": "application/vnd.oci.image.manifest.v1+json",
                "config": {
                    "mediaType": "application/vnd.oci.image.config.v1+json",
                    "digest": config_ref,
                    "size": config_size,
                },
                "layers": [],
            }
            manifest_ref, manifest_size = blob(root, json.dumps(manifest).encode())
            (root / "index.json").write_text(
                json.dumps(
                    {
                        "schemaVersion": 2,
                        "mediaType": "application/vnd.oci.image.index.v1+json",
                        "manifests": [
                            {
                                "mediaType": "application/vnd.oci.image.manifest.v1+json",
                                "digest": manifest_ref,
                                "size": manifest_size,
                            }
                        ],
                    }
                )
            )
            (root / "oci-layout").write_text('{"imageLayoutVersion":"1.0.0"}')

            result = subprocess.run(
                [sys.executable, str(SCRIPT), str(root)],
                check=True,
                capture_output=True,
                text=True,
                timeout=30,
            )
            adapted_ref = json.loads(result.stdout)["manifest"]
            self.assertNotEqual(adapted_ref, manifest_ref)

            index = json.loads((root / "index.json").read_text())
            adapted = index["manifests"][0]
            self.assertEqual(adapted["digest"], adapted_ref)
            new_manifest = json.loads((root / "blobs" / "sha256" / adapted_ref[7:]).read_bytes())
            self.assertEqual(len(new_manifest["layers"]), 1)
            layer_ref = new_manifest["layers"][0]["digest"]
            layer_bytes = (root / "blobs" / "sha256" / layer_ref[7:]).read_bytes()
            self.assertEqual(new_manifest["layers"][0]["size"], len(layer_bytes))

            new_config_ref = new_manifest["config"]["digest"]
            new_config = json.loads((root / "blobs" / "sha256" / new_config_ref[7:]).read_bytes())
            self.assertEqual(new_config["config"], {"Env": ["PATH=/usr/bin"]})
            self.assertEqual(new_config["rootfs"]["diff_ids"], ["sha256:" + hashlib.sha256(layer_bytes).hexdigest()])

            with tarfile.open(fileobj=io.BytesIO(layer_bytes), mode="r:") as layer:
                self.assertTrue(layer.getmember("etc/").isdir())
                link = layer.getmember("etc/mtab")
                self.assertTrue(link.issym())
                self.assertEqual(link.linkname, "/proc/self/mounts")
                # tarfile normalizes a directory's trailing slash on read.
                self.assertEqual(layer.getnames(), ["etc", "etc/mtab"])


if __name__ == "__main__":
    unittest.main()
