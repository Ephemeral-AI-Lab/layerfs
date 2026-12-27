"""`keep` end to end on a tiny project.   usage: LAYERFS=.. LAYERFS_CALLER=.. RB=rust_build.py keep.py"""

import signal

from tiny import *

name = "tinyw%d" % time.time()
src, bld = project(name, slow=6)
log = tempfile.mktemp()
bad = []
P = subprocess.Popen(["python3", RB, "keep", bld], stdout=open(log, "w"), stderr=subprocess.STDOUT)
said = lambda: open(log).read()


def until(word, n=1, wait=100):
    for _ in range(wait * 2):
        if len(re.findall(word, said())) >= n:
            return True
        time.sleep(0.5)
    bad.append("never said %s (%d)" % (word, n))
    return False


def check(what, ok):
    print("%s %s" % ("ok  " if ok else "BAD ", what), flush=True)
    ok or bad.append(what)


def land(b, *files):
    lfs("branch", "fork", src, b, "main")
    [write(src, b, *f) for f in files]
    lfs("branch", "publish", src, b)


status = lambda: rb("status", bld)[1]
at = lambda: (
    lfs("branch", "get", src, "main").stdout[:0] or json.loads(lfs("branch", "get", src, "main").stdout)["commit"][:14]
)
until("TESTS of source")
check("first full run is recorded, nothing is new", "3 tests passed, 0 failed" in status() and "NEW" not in status())
rc, out = rb("main", bld)
check("`main` says there is nothing to do", rc == 0 and "is current" in out)
land("one", ("/a/src/lib.rs", lib("a", 2)), *seal(2, 1, 1))
one = at()
until("source %s" % one, 1)
time.sleep(3)
land("two", ("/b/src/lib.rs", lib("b", 2)), *seal(2, 2, 1))
two = at()
rc, out = rb("main", bld)
check("a second writer on this machine is refused", rc != 0 and "exists" in out)
until("KEPT", 2)
check(
    "main moved during a build: both saves name what they compiled",
    re.findall(r"KEPT \d.*source (\w+)", said())[:2] == [one, two],
)
lfs("branch", "fork", src, "t", "main")
rb("start", bld, "t")
rc, out = rb("round", bld, "t", "--both")
rt, ran = rb("test", bld, "t", ".")
check("the next task is warm and right", rc == rt == 0 and out.count(" 0 crates") == 2 and "3 tests passed" in ran)
rb("done", bld, "t")
land("three", ("/b/src/lib.rs", "broken"))
until("BROKEN")
check("a broken main is reported with who published", "BROKEN" in status() and "three" in status())
FLAKY = '#[test] fn once(){ let f = std::env::temp_dir().join("once"); if !f.exists() { std::fs::write(f, "").unwrap(); panic!() } }\n'
land(
    "four",
    ("/b/src/lib.rs", lib("b", 2) + "#[test] fn wrong(){ assert!(false) }\n"),
    ("/a/src/lib.rs", lib("a", 2) + FLAKY),
)
four = at()
until("KEPT", 3)
until("TESTS of source " + four)
s = status()
check("a repaired main is no longer called broken", "BROKEN" not in s)
check(
    "a new failure is named, with who published and what it said",
    "NEW FAILURE: b/b wrong" in s and "four" in s and "assertion failed" in s,
)
check("a test that passes when run again is not", "once" not in s and "1 passed when run again" in said())
land("five", ("/a/src/lib.rs", lib("a", 2)))
five = at()
until("TESTS of source " + five)
s = status()
check(
    "a failure that stays is not new again, and keeps its name and its Branch",
    "NEW" not in s and "STILL FAILING: b/b wrong" in s and "before it: four, three\n" in s,
)
# a Branch that breaks a test, and a harmless one before the tests of the first have run: only the first is named
land("six", ("/a/src/lib.rs", lib("a", 2) + "#[test] fn six(){ assert!(false) }\n"))
six = at()
until("source %s" % six)
land("seven", ("/notes.txt", "harmless"))
until("TESTS of source " + six)
who = re.findall(r"published since the last full run: (.*)", said())
check("only what the tested Commit holds is named: %s" % who[-1:], who and who[-1] == "six")
until("TESTS of source " + at())
s = rb("status", bld, "seven")[1]
check("a task can ask whether its change was tested", "seven: published; in the saved build; its tests have run" in s)
P.send_signal(signal.SIGTERM)
P.wait(60)
left = lfs("sandbox", "list").stdout
check("ended by kill: its Sandboxes are gone", name not in left)
print(said() if bad else "all right")
sys.exit(bool(bad))
