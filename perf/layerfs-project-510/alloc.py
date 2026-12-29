"""Separate allocation-only run. Build count.c as a shared object with gcc -O2 -fPIC -shared."""
import struct
from calls import Path, os, json, sys, guest, call, tempfile, random, hashlib, statistics, signal


def counter(root, name, env):
    file = root / name
    file.write_bytes(bytes(16))
    return dict(env, LD_PRELOAD=sys.argv[5], BENCH_COUNTER=str(file)), lambda: struct.unpack(
        "=QQ", file.read_bytes()
    )


def measure(exe, data):
    with tempfile.TemporaryDirectory(dir=Path.home()) as tmp:
        root = Path(tmp)
        env = dict(os.environ, LAYERFS_ROOT=tmp, TMPDIR=tmp, LAYERFS_CALLER="codex_510a72")
        caller, read_caller = counter(root, "caller", env)
        worker, read_worker = counter(root, "worker", env)
        seed = root / "seed"
        seed.mkdir()
        (seed / "seed").write_text("seed")
        call(exe, env, "home", "init")
        with guest(exe, worker, root):
            call(exe, env, "store", "create", "s", "--machine", "docker")
            call(exe, env, "project", "init", "s/p", seed)
            call(exe, env, "branch", "fork", "s/p", "work", "main")
            before = read_worker()
            call(exe, caller, "file", "write", "s/p", "work", "/large", "--create", "--from", data)
            after = read_worker()
            allocated, count = read_caller()
            assert allocated > data.stat().st_size and after[0] - before[0] > data.stat().st_size
            call(exe, env, "project", "export", "s/p", root / "out", "--branch", "work")
            with data.open("rb") as src, (root / "out/large").open("rb") as dst:
                assert hashlib.file_digest(src, "sha256").digest() == hashlib.file_digest(dst, "sha256").digest()
            return dict(caller_requested_mib=allocated / 2**20, caller_requests=count,
                        worker_requested_mib=(after[0]-before[0]) / 2**20, worker_requests=after[1]-before[1])


signal.alarm(118)
with tempfile.TemporaryDirectory(dir=Path.home()) as folder:
    data = Path(folder) / "input"
    rng = random.Random(510)
    with data.open("wb") as f:
        for _ in range(100):
            f.write(rng.randbytes(1 << 20))
    rows = []
    for order in [(0, 1), (1, 0), (0, 1)]:
        pair = [None, None]
        for i in order:
            pair[i] = measure(sys.argv[i+1], data)
        rows.append(pair)
    pairs = {k: [[a[k], b[k]] for a, b in rows] for k in rows[0][0]}
    print(json.dumps(dict(case="alloc", main=sys.argv[3], change=sys.argv[4], pairs=pairs,
                          median={k: list(map(statistics.median, zip(*v))) for k,v in pairs.items()})))
