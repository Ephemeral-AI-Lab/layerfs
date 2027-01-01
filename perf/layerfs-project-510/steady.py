"""Linux worker RSS on one path. Run from a disposable output directory."""
import concurrent.futures
import hashlib
import json
import os
import platform
import random
import sys
import tempfile
import time
from pathlib import Path
from statistics import median

from calls import call, guest, status


def sample(exe):
    with tempfile.TemporaryDirectory(dir=Path.home()) as tmp:
        root = Path(tmp)
        env = dict(os.environ, LAYERFS_ROOT=tmp, TMPDIR=tmp, LAYERFS_CALLER="codex_510review")
        seed = root / "seed"
        seed.mkdir()
        call(exe, env, "home", "init")
        rng = random.Random(510)
        data = [rng.randbytes(65536), b"steady510" + b"x" * 65527]
        paths = [root / str(i) for i in range(2)]
        for path, raw in zip(paths, data):
            path.write_bytes(raw)
        with guest(exe, env, root) as pid:
            call(exe, env, "store", "create", "s", "--machine", "docker")
            call(exe, env, "project", "init", "s/p", seed)
            call(exe, env, "branch", "fork", "s/p", "work", "main")
            result = {}
            for phase in ("write", "read"):
                rss = []
                start = time.monotonic()
                for i in range(1200):
                    args = ["file", phase, "s/p", "work", "/fixed"]
                    if phase == "write":
                        reply = call(exe, env, *args, "--from", paths[i % 2], "--json")
                        assert json.loads(reply)["commit"]
                    else:
                        reply = call(exe, env, *args)
                        assert b"steady510" in reply and reply == expected
                    rss.append(status(pid, "VmRSS"))
                windows = [median(rss[j:j+100]) for j in range(0, len(rss), 100)]
                result[phase] = dict(windows=windows, tail_delta=median(rss[-300:])-median(rss[600:900]),
                                     seconds=time.monotonic()-start, peak=status(pid, "VmHWM"))
                time.sleep(10)
                result[phase]["idle"] = status(pid, "VmRSS")
                if phase == "write":
                    expected = call(exe, env, "file", "read", "s/p", "work", "/fixed")
            out = root / "out"
            call(exe, env, "project", "export", "s/p", out, "--branch", "work")
            assert (out / "fixed").read_bytes() == data[1]
            result["digest"] = hashlib.sha256(expected).hexdigest()
            return result


def pair(order):
    return [sample(bins[i]) for i in order][::1 if order[0] == 0 else -1]


if __name__ == "__main__":
    bins = [Path(x).resolve() for x in sys.argv[1:3]]
    a, b = sys.argv[3:]
    summary = dict(main=a, change=b, sha256=[hashlib.sha256(p.read_bytes()).hexdigest() for p in bins],
                   os=platform.system(), cpu=platform.machine(), cores=len(os.sched_getaffinity(0)),
                   store="sqlite", units="MiB", calls_per_phase=1200)
    with concurrent.futures.ThreadPoolExecutor(3) as pool:
        rows = list(pool.map(pair, [(0, 1), (1, 0), (0, 1)]))
    assert len({x["digest"] for row in rows for x in row}) == 1
    summary["pairs"] = rows
    for phase in ("write", "read"):
        summary[phase] = {k: [median(row[i][phase][k] for row in rows) for i in (0, 1)]
                          for k in ("peak", "idle", "tail_delta")}
        print(phase, summary[phase], flush=True)
    Path("result.json").write_text(json.dumps(summary, indent=2) + "\n")
