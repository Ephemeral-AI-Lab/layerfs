"""reinstall.py <old> <new> <PostgreSQL url> <out.json>: 10,000 files in 500 folders, every folder removed and written
again (as a package reinstall does, one file in 20 changed), then merged and published. Each reply is held 10 ms during a timed call."""
import json, os, shutil, sys, tempfile, time
from pathlib import Path
from statistics import median
from urllib.parse import urlsplit
sys.path.insert(0, "/b/perf/layerfs-project-527"); import merge as m
FOLDERS, EACH, CHUNK, PAIRS = 500, 20, 100, 3
def text(n, k, changed=False): return f"file {n}/{k} {'changed' if changed else 'as before'}\n" * 8
def measure(home, run, compare):
    p, data, r = f"postgresql/p{run}", home.root / f"data{run}", {}
    for n in range(FOLDERS):
        d = data / f"m/{n // 25:02}/pkg{n:03}"; d.mkdir(parents=True)
        for k in range(EACH): (d / f"f{k:02}").write_text(f"run{run} " + text(n, k))
    home.run("project", "init", p, str(data))
    for b in ("again", "left"): home.run("branch", "fork", p, b, "main")
    for at in range(0, FOLDERS, CHUNK):
        ops = []
        for n in range(at, at + CHUNK):
            d = f"/m/{n // 25:02}/pkg{n:03}"; ops.append({"op": "rm", "path": d, "recursive": True})
            ops += [{"op": "write", "path": f"{d}/f{k:02}", "content": f"run{run} " + text(n, k, k == n % EACH)} for k in range(EACH)]
        (home.root / "ops.json").write_text(json.dumps(ops)); home.run("file", "apply", p, "again", "--from", str(home.root / "ops.json"))
    (home.root / "x").write_text("x\n"); home.run("file", "write", p, "left", "/left", "--create", "--from", str(home.root / "x"))
    for name, call in (("merge", ["branch", "merge", p, "left", "again", "--into", "both"]), ("publish", ["branch", "publish", p, "again"])):
        home.stop(); home.run("branch", "get", p, "main"); (cpu, _), trips = home.usage(), home.link.trips
        home.link.delay = 0.010; t = time.perf_counter(); used = home.run(*call); took = (time.perf_counter() - t) * 1000; home.link.delay = 0
        after, peak = home.usage(); r |= {f"{name} ms": took, f"{name} CPU ms": after - cpu + used, f"{name} peak MB": peak, f"{name} round trips": home.link.trips - trips}
    trees = []
    for b in ("both", "main") if compare else ():
        o = home.root / f"out{run}{b}"; home.run("project", "export", p, str(o), "--branch", b); trees.append(m.exported(o, f"run{run} "))
    home.stop(); return trees, r
old, new, url, out = sys.argv[1:]; u = urlsplit(url); link = m.Link(u.hostname, u.port); link.database = u.path + ("?" + u.query if u.query else "")
root = Path(tempfile.mkdtemp(prefix="re-", dir="/work")); homes, rows, t0, run = [], [[], []], time.time(), 0
try:
    homes = [m.Home(root / n, Path(b).resolve(), link) for n, b in (("a", old), ("b", new))]; trees = [None, None]
    for pair in range(PAIRS):
        for arm in (0, 1) if pair % 2 == 0 else (1, 0):
            run += 1; t, r = measure(homes[arm], run, pair == 0); rows[arm].append(r); trees[arm] = t or trees[arm]
            print(f"pair {pair+1} arm {arm} {time.time()-t0:.0f} s {r}", file=sys.stderr, flush=True)
finally:
    for h in homes: h.stop()
    shutil.rmtree(root)
assert trees[0] == trees[1], "different files"
res = {k: {"median": [median(r[k] for r in a) for a in rows], "pairs": [[round(a[k], 1), round(b[k], 1)] for a, b in zip(*rows)]} for k in rows[0][0]}
json.dump(res, open(out, "w"), indent=1)
for k, v in res.items(): a, b = v["median"]; print(f"| {k} | {a:,.1f} | {b:,.1f} | {(b-a)/a*100:+.0f}% | {v['pairs']} |")
print(f"same files; {time.time()-t0:.0f} s")
