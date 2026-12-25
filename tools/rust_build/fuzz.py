"""Random work of one task after another: edits, reverts, broken builds, merges, part builds, lint, publishes. No step may use stale output.
usage: LAYERFS=.. LAYERFS_CALLER=.. RB=rust_build.py fuzz.py <seed> <seconds> [<existing tiny project>]"""

import random

from tiny import *

seed, until = int(sys.argv[1]), time.time() + float(sys.argv[2])
rnd = random.Random(seed)
src, bld = (
    (SOURCE + "/" + sys.argv[3], BUILD + "/" + sys.argv[3])
    if len(sys.argv) > 3
    else project("tinyf%d-%d-%d" % (seed, time.time(), os.getpid()))
)
k, gen, n, count, steps, fresh = "f%d-%d-%d" % (seed, time.time(), os.getpid()), 0, 0, {}, [], 0
fork = lambda b, frm="main", *at: lfs("branch", "fork", src, b, frm, *at)
head = lambda b: (b, json.loads(lfs("branch", "get", src, b).stdout)["commit"])


def edit(b):
    c = rnd.choice("aabbdm")
    write(src, b, "/%s/src/lib.rs" % c, lib(c, rnd.randrange(10**6)))


def stop(what, out):
    if "STOPPED: layerfs" in out:
        what = "NO RESULT, a call was refused, at a step that looks for " + what
    sys.exit("%s: seed %d step %d %s\n%s" % (what, seed, n, steps[-8:], out[-1200:]))


def tool(*a):
    rc, out = rb(a[0], bld, box, *a[1:], "--branch", cur) if a[0] != "done" else rb("done", bld, box)
    count[a[0]] = count.get(a[0], 0) + 1
    return rc, out


cur = box = k
fork(cur)
rc, out = rb("start", bld, box)
history = [head("main")]
if rc:
    sys.exit(out)
while time.time() < until:
    n += 1
    op = rnd.choice(
        ["edit"] * 3
        + ["feature"] * 2
        + ["add", "remove", "remove"]
        + ["break", "old", "old", "oldbreak", "peer", "publish", "publish", "restart", "same"]
    )
    steps.append(op)
    broke = op in ("break", "oldbreak")
    if op == "edit":
        edit(cur)
    elif op == "feature":
        on = "features" in text(src, cur, "/app/Cargo.toml")
        write(src, cur, *feature(src, cur, not on))
    elif op == "add":
        write(src, cur, "/b/data/f%d" % n, "x")
    elif op == "remove":
        extra = [f for f in files(src, cur) if f != "keep"]
        if extra:
            lfs("file", "rm", src, cur, "/b/data/" + rnd.choice(extra), "-m", "test")
        else:
            write(src, cur, "/b/data/f%d" % n, "x")
    elif op in ("old", "oldbreak"):
        gen += 1
        cur = "%s-%d" % (k, gen)
        b, at = rnd.choice(history)
        fork(cur, b, "--at", at)
    elif op == "peer":
        gen += 1
        p = "%s-p%d" % (k, gen)
        fork(p, cur)
        edit(p)
        lfs("branch", "merge", src, cur, p, ok=True)
    elif op == "same":
        c = rnd.choice("abm")
        v = value(src, cur, c)
        write(src, cur, "/%s/src/lib.rs" % c, lib(c, 77))
        write(src, cur, "/%s/src/lib.rs" % c, lib(c, v))
    if broke:
        if op == "break":
            edit(cur)
        write(src, cur, "/app/src/main.rs", "fn main(){ broken }\n")
        write(src, cur, "/app/tests/whole.rs", "broken")
        hows = rnd.choice([("round",), ("round", "--check"), ("test", "app"), ("test", "whole"), ("test", "a/a")])
        rc, out = tool(*hows)
        if (rc == 0) != (hows == ("test", "a/a")) and rc == 0:
            stop("PASSED A BROKEN SOURCE " + str(hows), out)
        if rnd.random() < 0.5:
            edit(cur)
    reseal(src, cur)
    history.append(head(cur))
    how = [
        rnd.choice(
            ["whole", "app/app", "app/.*", "a/a", "a/a", "check", "check", "both", ".", "--doc", "--doc", "run", "look"]
        )
        for _ in range(rnd.choice([1, 2, 2, 3]))
    ]
    if rnd.random() < 0.4:
        how.append(how[-1])  # again, unchanged
    for h in how:
        steps.append(h)
        if h in ("run", "look"):
            rc, out = tool("run", "cargo run -q --locked --bin app" if h == "run" else "cat Cargo.toml")
            want = "vals %s %s %s %d\n" % (*(value(src, cur, c) for c in "abm"), len(files(src, cur)))
            if rc or h == "run" and want not in out:
                stop("STALE", "wanted " + want + out)
            continue
        rc, out = (
            tool("round", "--check") if h == "check" else tool("round", "--both") if h == "both" else tool("test", h)
        )
        if rc and not (h == "a/a" and "no test ran" in out):
            stop("STALE", out)
    if op in ("publish", "restart"):
        if op == "publish":
            rnd.random() < 0.5 and tool("round", "--both")
            lfs("branch", "merge", src, cur, "main", ok=True)
            if lfs("branch", "publish", src, cur, ok=True).returncode == 0:
                history.append(head("main"))
        rc, out = tool("done")
        count["saved"] = count.get("saved", 0) + out.rstrip().endswith("build saved")
        gen += 1
        cur = box = "%s-%d" % (k, gen)
        fork(cur)
        rc, out = rb("start", bld, box)
        if rc:
            stop("START", out)
        if "; 0 paths differ" in rb("status", bld)[1]:
            rc, out = tool("round")
            fresh += 1
            if rc or " 0 crates" not in out:
                stop("NOT WARM", out)
tool("done")
print("seed %d on %s: %d steps, %s, %d untouched new tasks all warm: no stale output" % (seed, src, n, count, fresh))
