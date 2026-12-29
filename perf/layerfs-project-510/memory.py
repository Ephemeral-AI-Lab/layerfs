"""One fresh worker, 160 growing or 600 fixed-path writes, 10 s idle (60 s with --long)."""
import hashlib
import json
import os
import random
import statistics
import sys
import tempfile
import time
from pathlib import Path

from calls import call, guest, status


def sample(exe, long):
    with tempfile.TemporaryDirectory(dir=Path.home()) as tmp:
        root = Path(tmp)
        env = dict(os.environ, TMPDIR=tmp, LAYERFS_ROOT=tmp, LAYERFS_CALLER="codex_510review")
        seed = root / "seed"
        seed.mkdir()
        call(exe, env, "home", "init")
        source = root / "input"
        rng = random.Random(510)
        expected = {}
        with guest(exe, env, root) as pid:
            call(exe, env, "store", "create", "s", "--machine", "docker")
            call(exe, env, "project", "init", "s/p", seed)
            call(exe, env, "branch", "fork", "s/p", "work", "main")
            rss = []
            count = 600 if long else 160
            pool = [rng.randbytes(1 << 20) for _ in range(2)] if long else []
            for i in range(count):
                data = pool[i % 2] if long else rng.randbytes(1 << 20)
                source.write_bytes(data)
                name = "fixed" if long else f"item{i}"
                expected[name] = hashlib.sha256(data).digest()
                reply = call(exe, env, "file", "write", "s/p", "work", "/" + name,
                             *(() if long else ("--create",)), "--from", source, "--json")
                assert json.loads(reply)["commit"]
                rss.append(status(pid, "VmRSS"))
            windows = [statistics.median(rss[i:i+20]) for i in range(0, count, 20)]
            result = dict(worker_peak_mib=status(pid, "VmHWM"), median_per_20_mib=windows)
            time.sleep(10)
            result["idle_10s_mib"] = status(pid, "VmRSS")
            if long:
                time.sleep(50)
                result["idle_60s_mib"] = status(pid, "VmRSS")
            out = root / "out"
            call(exe, env, "project", "export", "s/p", out, "--branch", "work")
            assert {p.name: hashlib.sha256(p.read_bytes()).digest() for p in out.iterdir()} == expected
            return result


if __name__ == "__main__":
    print(json.dumps(sample(Path(sys.argv[1]).resolve(), "--long" in sys.argv)))
