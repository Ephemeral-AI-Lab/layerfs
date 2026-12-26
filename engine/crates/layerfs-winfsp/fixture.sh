#!/bin/bash
# From the exported source root on Linux. No existing schema is reused.
set -euo pipefail
schema="$1"
data="$HOME/lfs-1217"
[[ "$schema" =~ ^spike1217_[a-z0-9_]+$ ]]
cd "$data"
python3 - "$schema" <<'PY'
from pathlib import Path
import sys

root = Path(sys.argv[1])
root.mkdir()
for d in range(64):
    sub = root / f"d{d:02}"
    sub.mkdir()
    for f in range(256):
        unit = f"{d:02}/{f:03}/".encode()
        (sub / f"f{f:03}.bin").write_bytes((unit * 586)[:4096])
PY
cd - >/dev/null
timeout -k 1s 115s target/debug/examples/winfsp_spike "$schema" "$data/$schema" < "$data/pg.pass"
