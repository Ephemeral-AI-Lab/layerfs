"""Look only at the unprivileged file server in this mount's PID namespace."""

import os
from pathlib import Path

busy = 0
servers = 0
for process in Path("/proc").glob("[0-9]*"):
    try:
        if process.joinpath("comm").read_text().strip() != "smbd":
            continue
        servers += 1
        for fd in process.joinpath("fd").iterdir():
            try:
                target = os.readlink(fd)
            except FileNotFoundError:
                continue
            # Samba keeps a descriptor on the share root for the session.
            if target.startswith("/vol/work/"):
                busy += 1
    except FileNotFoundError:
        continue
if not servers:
    raise SystemExit("no running smbd in this mount")
print(busy)
