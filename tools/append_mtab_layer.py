#!/usr/bin/env python3
"""Append only /etc/mtab -> /proc/self/mounts to an existing OCI layout."""

import hashlib
import io
import json
import sys
import tarfile
from pathlib import Path

if len(sys.argv) != 2:
    raise SystemExit("usage: append_mtab_layer.py OCI_LAYOUT_DIRECTORY")
root = Path(sys.argv[1])
if not (root / "index.json").is_file():
    raise SystemExit("usage: append_mtab_layer.py OCI_LAYOUT_DIRECTORY")


def digest(data):
    return "sha256:" + hashlib.sha256(data).hexdigest()


def put_blob(data):
    ref = digest(data)
    path = root / "blobs" / "sha256" / ref[7:]
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(data)
    return ref, len(data)


index = json.loads((root / "index.json").read_text())
if len(index.get("manifests", [])) != 1:
    raise SystemExit("expected exactly one OCI image manifest")
entry = index["manifests"][0]
manifest = json.loads((root / "blobs" / "sha256" / entry["digest"][7:]).read_bytes())
config = json.loads((root / "blobs" / "sha256" / manifest["config"]["digest"][7:]).read_bytes())

buf = io.BytesIO()
with tarfile.open(fileobj=buf, mode="w", format=tarfile.USTAR_FORMAT) as layer:
    directory = tarfile.TarInfo("etc/")
    directory.type = tarfile.DIRTYPE
    directory.mode = 0o755
    directory.mtime = 0
    layer.addfile(directory)
    link = tarfile.TarInfo("etc/mtab")
    link.type = tarfile.SYMTYPE
    link.linkname = "/proc/self/mounts"
    link.mode = 0o777
    link.mtime = 0
    layer.addfile(link)
layer_bytes = buf.getvalue()
layer_ref, layer_size = put_blob(layer_bytes)
config.setdefault("rootfs", {}).setdefault("diff_ids", []).append(digest(layer_bytes))
config_bytes = json.dumps(config, separators=(",", ":"), sort_keys=True).encode()
config_ref, config_size = put_blob(config_bytes)
manifest["config"]["digest"] = config_ref
manifest["config"]["size"] = config_size
manifest.setdefault("layers", []).append(
    {
        "mediaType": "application/vnd.oci.image.layer.v1.tar",
        "digest": layer_ref,
        "size": layer_size,
    }
)
manifest_bytes = json.dumps(manifest, separators=(",", ":"), sort_keys=True).encode()
manifest_ref, manifest_size = put_blob(manifest_bytes)
entry["digest"] = manifest_ref
entry["size"] = manifest_size
entry["annotations"] = {
    "io.containerd.image.name": "localhost/layerfs-cce-orca@" + manifest_ref,
    "org.opencontainers.image.ref.name": "localhost/layerfs-cce-orca@" + manifest_ref,
}
(root / "index.json").write_text(json.dumps(index, separators=(",", ":"), sort_keys=True))
print(
    json.dumps(
        {
            "image": "localhost/layerfs-cce-orca@" + manifest_ref,
            "manifest": manifest_ref,
            "layer": layer_ref,
            "layer_bytes": layer_size,
        },
        indent=2,
    )
)
