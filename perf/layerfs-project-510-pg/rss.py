"""Separate, sampled VmHWM pass. No timing evidence from this run."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time

def observe(exe, delay):
    with tempfile.TemporaryDirectory() as root:
        env = dict(os.environ, LAYERFS_ROOT=root)
        for name in ("LD_PRELOAD", "LD_LIBRARY_PATH", "NSS_WRAPPER_PASSWD", "NSS_WRAPPER_GROUP"):
            env.pop(name, None)
        with subprocess.Popen([exe, str(delay)], env=env, stdout=subprocess.PIPE) as child:
            status = Path(f"/proc/{child.pid}/status")
            high = 0
            while child.poll() is None:
                try:
                    for line in status.read_text().splitlines():
                        if line.startswith("VmHWM:"):
                            high = max(high, int(line.split()[1]))
                except ProcessLookupError:
                    pass
                except FileNotFoundError:
                    pass
                time.sleep(0.005)
            assert child.returncode == 0 and high > 0
            return high

report = {}
for key, change in [("noise", 1), ("comparison", 2)]:
    pairs = []
    for order in [(0, 1), (1, 0), (0, 1)]:
        sides = [None, None]
        for index in order:
            sides[index] = [observe(sys.argv[change if index else 1], d) for d in (0, 5, 10, 15, 20)]
        pairs.append(sides)
    report[key] = pairs
print(json.dumps(report))
