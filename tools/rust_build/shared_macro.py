"""Build and lint share procedural macros and build scripts. A macro is changed, built, and changed back: the lint must not use the
output of the change, and neither must the build after the reverse.   usage: LAYERFS=.. LAYERFS_CALLER=.. RB=rust_build.py shared_macro.py"""

from tiny import *

src, bld = project("tinys%d-%d" % (time.time(), os.getpid()))
t = "s%d-%d" % (time.time(), os.getpid())
bad = 0


def at(m):
    write(src, t, "/m/src/lib.rs", lib("m", m))
    reseal(src, t)


lfs("branch", "fork", src, t, "main")
rb("start", bld, t)
for m, step in (
    (5, ("test", "whole")),
    (1, ("round", "--check")),
    (6, ("round", "--check")),
    (1, ("test", "whole")),
    (7, ("test", "a/a")),
    (1, ("round", "--check")),
    (1, ("round", "--both")),
):
    at(m)
    rc, out = rb(step[0], bld, t, *step[1:])
    stale = rc and not (step[1] == "a/a" and "no test ran" in out)  # crate a has none
    bad |= bool(stale)
    print("macro says %d, %s: %s" % (m, " ".join(step), "STALE\n" + out[-500:] if stale else "ok"), flush=True)
rb("done", bld, t)


def warm(who):
    global bad
    n = "%s-%s" % (t, who)
    lfs("branch", "fork", src, n, "main")
    rb("start", bld, n)
    for step in (("round",), ("round", "--check")):
        out = rb(step[0], bld, n, *step[1:])[1]
        ok = " 0 crates" in out
        bad |= not ok
        print(
            "saved by %s, new task, %s: %s" % (who, " ".join(step), "warm" if ok else "NOT WARM " + out.strip()[:200]),
            flush=True,
        )
    rb("done", bld, n)


for who, m in (("main", 8), ("done", 9)):  # a macro changed: the saved build must need no work, whoever saved it
    n = "%s-e%s" % (t, who)
    lfs("branch", "fork", src, n, "main")
    write(src, n, "/m/src/lib.rs", lib("m", m))
    reseal(src, n)
    if who == "done":
        rb("start", bld, n)
        rb("round", bld, n)
        rb("round", bld, n, "--check")
    lfs("branch", "publish", src, n)
    out = rb("main", bld)[1] if who == "main" else rb("done", bld, n)[1]
    print(out.strip().splitlines()[-1])
    warm(who)
sys.exit(bad)
