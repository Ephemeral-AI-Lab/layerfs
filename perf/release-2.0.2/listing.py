"""listing.py <first> <second> <sqlite|postgresql> <flat|folders> <pairs> <out.json>
Each sample mounts one Branch in a new daemon: first listing with stat, second, first read of 2,000 files. Homes and Stores are made once."""
import json, os, shutil, signal, subprocess, sys, tempfile, time
from pathlib import Path
from statistics import median
sys.argv, argv = ["x", "x", "x", "sqlite", "x"], sys.argv; src = open("/b/perf/everyday.py").read().split("def run(build")[0]; exec(src); sys.argv = argv
a, b, engine, shape, pairs, out = sys.argv[1:]; pairs = int(pairs); N = 10_000; t0 = time.time()
root = Path(tempfile.mkdtemp(prefix="li-", dir="/work")); data = root / "data"
name = (lambda i: f"all/f{i:05}") if shape == "flat" else (lambda i: f"d{i % 200:03}/f{i:05}")
for i in range(N): p = data / name(i); p.parent.mkdir(parents=True, exist_ok=True); p.write_bytes(body(f"seed{i}"))
class H:
    def __init__(s, build, tag):
        s.build, s.home, s.mnt, s.db = os.path.realpath(build), root / tag, root / f"mnt{tag}", f"li_{os.getpid()}_{tag}"
        s.home.mkdir(); s.mnt.mkdir(); s.env = {**os.environ, "LAYERFS_ROOT": str(s.home), "LAYERFS_CALLER": "user_bench"}; s("home", "init")
        if engine == "sqlite": s("store", "create", "s")
        else:
            subprocess.run(["psql", "-qX", "-h", os.environ["PGHOST10"], "-U", "postgres", "-c", f"CREATE DATABASE {s.db}"], check=True)
            s("store", "connect", "s", f"postgresql://{os.environ['PGHOST10']}:5432/{s.db}?sslmode=disable", "--user", "postgres", "--password-stdin", stdin=os.environ["PGPASSWORD"] + "\n"); s("store", "attach", "s", "--machine", "linux-host")
        s("project", "init", "s/p", str(data)); s("branch", "fork", "s/p", "w", "main")
    def __call__(s, *w, stdin=None):
        d = subprocess.run([s.build, *w], env=s.env, input=stdin, text=True, capture_output=True, timeout=100)
        if d.returncode: raise RuntimeError(f"{w[:3]}: {d.stderr[-300:]}")
    def stop(s):
        for g in (signal.SIGTERM, signal.SIGKILL):
            for pid, _ in pids(s.home):
                try: os.kill(pid, g)
                except OSError: pass
            for _ in range(80):
                if not pids(s.home): return
                time.sleep(.025)
    def sample(s):
        for wait in (0.1, 0.5, 1, 2, None):  # not measured: the daemon ended before may still be closing
            time.sleep(wait or 0)
            try: s("workspace", "mount", "s/p", "w", "--host", "--name", "w", "--path", str(s.mnt)); break
            except RuntimeError as e:
                print("mount again:", s.build, str(e)[:160], file=sys.stderr)
                if wait is None: raise
        r = {}
        try:
            c0 = usage(s.home)[0]
            def ls():
                n = 0
                for d, _, fs in os.walk(s.mnt):
                    for f in fs: os.lstat(os.path.join(d, f)); n += 1
                assert n == N
            def rd(): assert sum(len((s.mnt / name(i)).read_bytes()) for i in range(0, N, 5)) == 1500 * 2000
            for k, f in (("first listing", ls), ("second listing", ls), ("first read of 2,000", rd)):
                t = time.perf_counter(); f(); r[k] = (time.perf_counter() - t) * 1000
            c, r["daemon peak MB"] = usage(s.home); r["daemon CPU ms"] = c - c0
        finally: s("workspace", "unmount", "host:w"); s.stop()
        return r
hs, rows = [], [[], []]
try:
    hs = [H(a, "a"), H(b, "b")]
    for h in hs: h.stop(); h.sample()  # one unmeasured each
    for p in range(pairs):
        for arm in (0, 1) if p % 2 == 0 else (1, 0): rows[arm].append(hs[arm].sample())
finally:
    for h in hs:
        h.stop()
        if os.path.ismount(h.mnt): sys.exit("still mounted")
        if engine != "sqlite": subprocess.run(["psql", "-qX", "-h", os.environ["PGHOST10"], "-U", "postgres", "-c", f"DROP DATABASE IF EXISTS {h.db} WITH (FORCE)"])
    shutil.rmtree(root)
res = {}
print(f"{engine} {shape}, {len(rows[0])} pairs, {time.time()-t0:.0f} s, load {os.getloadavg()[0]:.1f}")
for k in rows[0][0]:
    x, y = [r[k] for r in rows[0]], [r[k] for r in rows[1]]; d = sorted((q - p) / p * 100 for p, q in zip(x, y)); res[k] = [x, y]
    print(f"  {k:22}{median(x):9.1f} -> {median(y):9.1f}  {(median(y)-median(x))/median(x)*100:+5.0f}%  second slower in {sum(q > p for p, q in zip(x, y))}/{len(x)}; paired median {median(d):+.0f}%")
json.dump(res, open(out, "w"))
