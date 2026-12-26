#!/bin/bash
# Run as a regular Linux user against the paired smb-acl CLI and daemon.
set -euo pipefail
umask 077
[[ $(id -u) != 0 && $# -ge 1 && $# -le 2 && $1 = /* && -x $1/layerfs ]]
mode=${2:-private}
case "$mode" in
    private) options=() ;;
    shared) options=(--allow-other) ;;
    *) echo 'Use private or shared' >&2; exit 1 ;;
esac
lab=$(mktemp -d "$HOME/lfs-attr-check-XXXXXXXX")
export PATH="$1:$PATH" LAYERFS_ROOT="$lab/home" LAYERFS_CALLER=windows_smb_probe
mkdir "$lab/home" "$lab/seed" "$lab/volume"
printf data > "$lab/seed/file"
echo "Fixture $lab"
layerfs store create local --machine linux-host
layerfs project init local/fixture "$lab/seed"
layerfs branch fork local/fixture work main
layerfs workspace mount local/fixture work --host --path "$lab/volume" --name probe "${options[@]}"
trap 'layerfs workspace unmount host:probe --discard' EXIT
python3 -I -B - "$lab/volume" "$mode" <<'PY'
import errno
import os
import sys
from pathlib import Path


def refused(expected, operation, *args):
    try:
        operation(*args)
    except OSError as error:
        if error.errno != expected:
            raise
    else:
        raise AssertionError(f"Expected errno {expected} from {operation.__name__}")


root = Path(sys.argv[1])
assert root.is_mount()
file = root / "file"
probe = "user.layerfs.capability"
keys = ("user.layerfs.smb", "user.DOSATTRIB")
# Reject an unrelated key first. The kernel must still ask about both
# supported keys on a private mount.
refused(errno.EOPNOTSUPP, os.getxattr, file, "user.layerfs")
refused(errno.EOPNOTSUPP, os.setxattr, file, "user.layerfs", b"x")
if sys.argv[2] == "shared":
    refused(errno.EOPNOTSUPP, os.getxattr, root, probe)
    for key in keys:
        refused(errno.EOPNOTSUPP, os.getxattr, file, key)
        refused(errno.EOPNOTSUPP, os.setxattr, file, key, b"x")
else:
    assert os.getxattr(root, probe) == b"smb-acl-v1"
    refused(errno.EOPNOTSUPP, os.getxattr, file, probe)
    refused(errno.EOPNOTSUPP, os.setxattr, root, probe, b"x")
    for key in keys:
        refused(errno.ENODATA, os.getxattr, file, key)
        os.setxattr(file, key, key.encode())
    alias = root / "alias"
    os.link(file, alias)
    for key in keys:
        assert os.getxattr(alias, key) == key.encode()
    assert os.getxattr(root, probe) == b"smb-acl-v1"
assert file.read_bytes() == b"data"
PY
trap - EXIT
layerfs workspace unmount host:probe --discard
echo "PASS $mode FUSE attribute scope"
