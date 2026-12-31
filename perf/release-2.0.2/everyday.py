"""everyday.py <old layerfs> <new layerfs> <sqlite|postgresql> <out.json>
Everyday work through a FUSE mount. Each run: a new home, a new Store, a new daemon. 3 pairs, taking turns going first.
PostgreSQL: PGHOST10/PGPASSWORD name the server; the 10 ms delay is in its container's network."""
import hashlib, json, os, random, re, shutil, signal, subprocess, sys, tempfile, time
from pathlib import Path
from statistics import median
SMALL = sys.argv[3] == 'postgresql'  # each step waits for the server, so fewer files show the same
FILES, FOLDERS, NEW, EDITS, BIG, PAIRS = (2_000, 100, 400, 10, 16 << 20, 3) if SMALL else (10_000, 200, 2_000, 10, 64 << 20, 3)
READ = FILES // 5
rng = random.Random(202)
def body(tag, n=1500): return (hashlib.sha256(tag.encode()).hexdigest() * (n // 64 + 1))[:n].encode()

def pids(home):
    out = []
    for p in Path("/proc").glob("[0-9]*"):
        try: c = (p / "cmdline").read_bytes().replace(b"\0", b" ").decode()
        except OSError: continue
        try: e = (p / "environ").read_bytes()
        except OSError: e = b""  # a daemon hides it; its command line names the home
        if int(p.name) != os.getpid() and "layerfs" in c and (str(home) in c or str(home).encode() in e): out.append((int(p.name), c))
    return out
def usage(home):
    cpu = peak = 0
    for pid, c in pids(home):
        if "layerfs-daemon" not in c: continue
        f = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split(); cpu += (int(f[11]) + int(f[12])) * 1000 / os.sysconf("SC_CLK_TCK")
        peak += int(re.search(r"VmHWM:\s+(\d+)", Path(f"/proc/{pid}/status").read_text())[1]) / 1e3
    return cpu, peak
def tree(folder):
    h = hashlib.sha256()
    for p in sorted(folder.rglob("*")): h.update(repr(str(p.relative_to(folder))).encode() + (p.read_bytes() if p.is_file() else b""))
    return h.hexdigest()

def run(build, engine, serial, data, big):
    root = Path(tempfile.mkdtemp(prefix="ev-", dir="/work")); home, mnt = root / "home", root / "mnt"; mnt.mkdir()
    env = {**os.environ, "LAYERFS_ROOT": str(home), "LAYERFS_CALLER": "user_bench"}; r = {}
    def lfs(*w, stdin=None):
        d = subprocess.run([build, *w], env=env, input=stdin, text=True, capture_output=True, timeout=240)
        if d.returncode: raise RuntimeError(f"{w[:4]} -> {d.returncode}: {d.stderr[-400:]}")
        return d.stdout
    def timed(name, call):
        t = time.perf_counter(); v = call(); r[name] = (time.perf_counter() - t) * 1000; return v
    mounted, db = False, f"ev_{os.getpid()}_{serial}"
    sql = lambda q: subprocess.run(["psql", "-qX", "-h", os.environ["PGHOST10"], "-U", "postgres", "-c", q], check=True, capture_output=True)
    try:
        home.mkdir(); lfs("home", "init")
        if engine == "sqlite": lfs("store", "create", "s")
        else:
            sql(f"CREATE DATABASE {db}")
            lfs("store", "connect", "s", f"postgresql://{os.environ['PGHOST10']}:5432/{db}?sslmode=disable", "--user", "postgres", "--password-stdin", stdin=os.environ["PGPASSWORD"] + "\n")
            lfs("store", "attach", "s", "--machine", "linux-host")
        timed(f"import {FILES:,} files", lambda: lfs("project", "init", "s/p", str(data)))
        lfs("branch", "fork", "s/p", "w", "main")
        mounted = True
        timed("mount", lambda: lfs("workspace", "mount", "s/p", "w", "--host", "--name", "w", "--path", str(mnt)))
        cpu0 = usage(home)[0]
        def listing():
            n = 0
            for d, _, fs in os.walk(mnt):
                for f in fs: os.lstat(os.path.join(d, f)); n += 1
            return n
        assert timed(f"first listing and stat of {FILES:,} files", listing) == FILES
        assert timed("second listing and stat", listing) == FILES
        def read():
            return sum(len((mnt / f"d{i % FOLDERS:03}/f{i:05}").read_bytes()) for i in range(0, FILES, 5))
        assert timed(f"first read of {READ:,} files", read) == 1500 * READ
        def write():
            for i in range(NEW):
                if i % 100 == 0: (mnt / f"n{i // 100:02}").mkdir()
                (mnt / f"n{i // 100:02}/f{i:05}").write_bytes(body(f"new{i}"))
        timed(f"write {NEW:,} new files", write)
        commit = lambda: lfs("workspace", "commit", "host:w", "-m", "c")
        timed(f"Commit {NEW:,} new files", commit)
        one = []
        for i in range(EDITS):
            (mnt / f"d{i:03}/f{i:05}").write_bytes(body(f"edit{i}"))
            t = time.perf_counter(); commit(); one.append((time.perf_counter() - t) * 1000)
        r["Commit 1 edited file (median of 10)"] = median(one)
        timed(f"write a {BIG >> 20} MiB file", lambda: shutil.copyfile(big, mnt / "big"))
        timed(f"Commit a {BIG >> 20} MiB file", commit)
        c, p = usage(home); r["daemon CPU, ms"], r["daemon peak memory, MB"] = c - cpu0, p
        timed("unmount", lambda: lfs("workspace", "unmount", "host:w")); mounted = False
        if SMALL and serial > 1: return None, r  # half a minute each time; the first pair compares the files
        timed("export the project", lambda: lfs("project", "export", "s/p", str(root / "out"), "--branch", "w"))
        return tree(root / "out"), r
    finally:
        if mounted:
            subprocess.run([build, "workspace", "unmount", "host:w"], env=env, capture_output=True)
        if os.path.ismount(mnt): sys.exit(f"still mounted: {mnt}")
        for s in (signal.SIGTERM, signal.SIGKILL):
            for pid, _ in pids(home):
                try: os.kill(pid, s)
                except OSError: pass
            for _ in range(60):
                if not pids(home): break
                time.sleep(.05)
        if engine != "sqlite": sql(f"DROP DATABASE IF EXISTS {db} WITH (FORCE)")
        shutil.rmtree(root, ignore_errors=True)

old, new, engine, out = sys.argv[1:]
builds = [os.path.realpath(old), os.path.realpath(new)]; t0 = time.time()
data = Path(tempfile.mkdtemp(prefix="data-", dir="/work")); big = data.parent / (data.name + ".big")
try:
    for f in range(FOLDERS): (data / f"d{f:03}").mkdir()
    for i in range(FILES): (data / f"d{i % FOLDERS:03}/f{i:05}").write_bytes(body(f"seed{i}"))
    big.write_bytes(rng.randbytes(BIG)); rows, trees = [[], []], set()
    for pair in range(PAIRS):
        for arm in (0, 1) if pair % 2 == 0 else (1, 0):
            t, r = run(builds[arm], engine, pair * 2 + arm, data, big); trees.add(t) if t else None; rows[arm].append(r)
            print(f"pair {pair+1} arm {arm} done at {time.time()-t0:.0f} s {({k: round(v) for k, v in r.items()})}", file=sys.stderr, flush=True)
finally: shutil.rmtree(data); big.unlink(missing_ok=True)
assert len(trees) == 1, "different files"
res = {k: {"median": [median(r[k] for r in a) for a in rows], "pairs": [[round(a[k], 1), round(b[k], 1)] for a, b in zip(*rows)]} for k in rows[0][-1]}
json.dump({"engine": engine, "builds": sys.argv[1:3], "results": res}, open(out, "w"), indent=1)
print(f"| {engine} | first | second | change | pairs |\n|---|---:|---:|---:|---|")
for k, v in res.items(): a, b = v["median"]; print(f"| {k} | {a:,.1f} | {b:,.1f} | {(b-a)/a*100 if a else 0:+.0f}% | {v['pairs']} |")
print("export the project, first pair only:", [round(a[0].get("export the project", 0)) for a in rows])
print(f"same files; {time.time()-t0:.0f} s; load at the end {os.getloadavg()[0]:.1f}")
