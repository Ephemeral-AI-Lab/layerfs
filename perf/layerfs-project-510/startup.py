"""Run in scratch output directory with two builds, their commits and count.so plus peak."""
import hashlib
import json
import os
import struct
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from statistics import median

from calls import call, invoke


def sample(exe, args):
    with tempfile.TemporaryDirectory(dir=Path.home()) as tmp:
        env = dict(os.environ, LAYERFS_ROOT=tmp, TMPDIR=tmp, LAYERFS_CALLER="codex_510review")
        call(exe, env, "home", "init")
        start = time.monotonic_ns()
        rows = [invoke(exe, env, args) for _ in range(80)]
        elapsed = (time.monotonic_ns() - start) / 80e6
        counter = Path(tmp) / "memory"
        counter.write_bytes(bytes(16))
        answer = call(exe, dict(env, LD_PRELOAD=sys.argv[5], BENCH_COUNTER=str(counter)), *args)
        assert answer and all(row[0] == answer for row in rows)
        probes = [subprocess.run([sys.argv[6], exe, *args], env=env, timeout=10,
                                 check=True, capture_output=True) for _ in range(10)]
        assert all(p.stdout == answer for p in probes)
        size, requests = struct.unpack("=QQ", counter.read_bytes())
        assert size > 0
        return dict(ms=elapsed, cpu_ms=sum(r[1] for r in rows)/80, rss_mib=median(int(p.stderr) for p in probes)/1024,
                    allocated_bytes=size, requests=requests, digest=hashlib.sha256(answer).hexdigest())


bins = [Path(x).absolute() for x in sys.argv[1:3]]
result = dict(main=sys.argv[3], change=sys.argv[4],
              sha256=[hashlib.sha256(p.read_bytes()).hexdigest() for p in bins])
for case, args in [("startup", ["--help"]), ("dispatch", ["project", "list", "--json"])]:
    pairs = []
    for order in [(0, 1), (1, 0), (0, 1)]:
        pair = [None, None]
        for i in order:
            pair[i] = sample(bins[i], args)
        pairs.append(pair)
    assert len({x["digest"] for pair in pairs for x in pair}) == 1
    stats = {}
    for k in ("ms", "cpu_ms", "rss_mib", "allocated_bytes", "requests"):
        left, right = [median(p[i][k] for p in pairs) for i in (0, 1)]
        stats[k] = dict(medians=[left, right], delta_pct=100*(right/left-1),
                        spread_pct=max(abs(100*(b[k]/a[k]-1)) for a, b in pairs))
    result[case] = dict(pairs=pairs, stats=stats)
    print(case, {k: [round(v["delta_pct"], 2), round(v["spread_pct"], 2)] for k, v in stats.items()})
Path("result.json").write_text(json.dumps(result, indent=2) + "\n")
