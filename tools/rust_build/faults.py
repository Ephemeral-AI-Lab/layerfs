"""What goes wrong around a build, one check each: `keep.py` has the ordinary course.
usage: LAYERFS=.. LAYERFS_CALLER=.. RB=rust_build.py faults.py"""

import signal
import threading

from tiny import *

name = "tinyx%d-%d" % (time.time(), os.getpid())
src, bld = project(name, slow=7)
bad = []
box = "main-" + name
log = tempfile.mktemp()


def check(what, ok, out=""):
    print("%s %s" % ("ok  " if ok else "BAD ", what) + ("" if ok else "\n" + out[-900:]), flush=True)
    ok or bad.append(what)


def land(b, *fs):
    lfs("branch", "fork", src, b, "main")
    [write(src, b, *f) for f in fs]
    lfs("branch", "publish", src, b)


def settings(**new):
    conf = {**json.loads(text(bld, "main", "/rust-build.json")), **new}
    b = "s%d" % time.time_ns()
    lfs("branch", "fork", bld, b, "main")
    write(bld, b, "/rust-build.json", json.dumps(conf))
    lfs("branch", "publish", bld, b)
    return conf


def start(t):
    lfs("branch", "fork", src, t, "main")
    return rb("start", bld, t)


def cut(ws, after):
    threading.Timer(after, lambda: lfs("workspace", "cancel", ws, ok=True)).start()


old = json.loads(text(bld, "main", "/rust-build.json"))
t = name + "-cut"
start(t)
write(src, t, "/app/build.rs", text(src, t, "/app/build.rs") + "// again\n")
cut(t + ":build-src", 6)
rc, out = rb("round", bld, t)
check(
    "a build cut off is not called a failure of the source",
    rc and "STOPPED" in out and "did not finish" in out and "FAILED" not in out,
    out,
)
rc, out = rb("round", bld, t)
check("and the next one is right, without a false warning", rc == 0 and "WARNING" not in out, out)
lfs("workspace", "unmount", t + ":build-target", "--discard")
rc, out = rb("done", bld, t)
check(
    "done with its mount gone does not say saved, and leaves the Sandbox",
    rc
    and "saved" not in out.lower().replace("unsaved", "")
    and "sandbox remove" in out
    and lfs("sandbox", "get", t, ok=True).returncode == 0,
    out,
)
lfs("sandbox", "remove", t)
rc, out = rb("done", bld, t)
check("done without a Sandbox is harmless", rc == 0 and "nothing to end" in out, out)
conf = settings(saved_at=int(time.time()) + 30)
t = name + "-ahead"
start(t)
write(src, t, "/a/src/lib.rs", lib("a", 5))
reseal(src, t)
t0 = time.time()
rc, out = rb("test", bld, t, "whole")
check("a clock a little ahead: the edit waits and is built", rc == 0 and time.time() > conf["saved_at"] > t0 + 15, out)
settings(saved_at=int(time.time()) + 900)
rc, out = rb("test", bld, t, "app/app")
check("a clock far ahead is refused", rc and "clock" in out, out)
settings(saved_at=old["saved_at"])
rb("done", bld, t)
b = "m%d" % time.time()
lfs("branch", "fork", bld, b, "main")
names = ["pkg/program tests::a_rather_long_name_of_a_failing_test_%05d" % i for i in range(2500)]
write(
    bld,
    b,
    "/rust-main.json",
    json.dumps(
        {
            "tested": old["built"],
            "main": old["main"],
            "programs": 1,
            "passed": 1,
            "failed": 2500,
            "failing": dict.fromkeys(names),
            "new": [],
            "flaky": [],
            "landed": [],
            "output": "",
        },
        indent=1,
    ),
)
lfs("branch", "publish", bld, b)
rc, out = rb("status", bld, "--all")
check("a long list of failures is read whole", rc == 0 and names[-1] in out, out)
P = subprocess.Popen(["python3", RB, "keep", bld], stdout=open(log, "w"), stderr=subprocess.STDOUT)
said = lambda: open(log).read()


def until(word, n=1, wait=100):
    for _ in range(wait * 2):
        if len(re.findall(word, said())) >= n:
            return True
        time.sleep(0.5)
    check("said " + word, False, said())
    return False


WRONG = "#[test] fn wrong(){ assert!(false) }\n"
time.sleep(4)
land("one", ("/b/src/lib.rs", lib("b", 1) + WRONG), ("/app/build.rs", text(src, "main", "/app/build.rs") + "// one\n"))
time.sleep(9)
lfs("workspace", "cancel", box + ":build-src", ok=True)
until("KEPT 1")
check(
    "the builder's build cut off: tried again, nobody blamed",
    "beginning again" in said() and "BROKEN" not in said(),
    said(),
)
one = json.loads(lfs("branch", "get", src, "main").stdout)["commit"][:14]
until("TESTS of source " + one)
land("two", ("/b/src/lib.rs", lib("b", 1) + WRONG + "#[test] fn zz(){ std::process::abort() }\n"))
two = json.loads(lfs("branch", "get", src, "main").stdout)["commit"][:14]
until("TESTS of source " + two)
s = rb("status", bld)[1]
check(
    "a program that now dies is new, though a test in it failed already",
    "NEW FAILURE: b/b (exit 134)" in s and "two" in s,
    s,
)
good = text(src, "main", "/a/src/lib.rs")
HANG = """#[test] fn hang(){ let f = std::env::temp_dir().join("hang");
    if f.exists() { std::thread::sleep(std::time::Duration::from_secs(300)); } std::fs::write(f, "").unwrap(); panic!() }\n"""
land("hangs", ("/a/src/lib.rs", good + HANG))
until("TESTS of source " + json.loads(lfs("branch", "get", src, "main").stdout)["commit"][:14])
s = rb("status", bld)[1]
check("a test that fails, and hangs when it runs again, is a new failure", "NEW FAILURE: a/a hang" in s, s)
check("a living builder is there", "main-" + name in lfs("sandbox", "list").stdout)
land("three", ("/a/src/lib.rs", "broken"))
until("BROKEN")
land("four", ("/a/src/lib.rs", good))
for _ in range(40):
    if "BROKEN" not in rb("status", bld)[1]:
        break
    time.sleep(1)
time.sleep(8)
left = json.loads(text(bld, "main", "/rust-main.json")).get("broken")
check(
    "a revert ends BROKEN, in `status` and in the record", "BROKEN" not in rb("status", bld)[1] and not left, str(left)
)
rc, out = rb(
    "setup",
    bld,
    "--source",
    src,
    "--image",
    old["image"],
    "--toolchain",
    TOOLCHAIN,
    "--check",
    "check --locked --workspace",
)
check("setup twice is refused, and says how", rc and "--replace" in out, out)
P.send_signal(signal.SIGTERM)
P.wait(60)
rc, out = rb(
    "setup",
    bld,
    "--source",
    src,
    "--image",
    old["image"],
    "--toolchain",
    TOOLCHAIN,
    "--check",
    "cargo check --locked --workspace",
    "--limit",
    "90",
    "--replace",
)
now = json.loads(text(bld, "main", "/rust-build.json"))
check(
    "setup --replace records the new settings with a new build",
    rc == 0 and now["limit"] == 90 and now["check"] == "check --locked --workspace" and now["branch"] != old["branch"],
    out,
)
# a setup overtaken by another writer has recorded nothing, and says so
Q = subprocess.Popen(
    ["python3", RB, "setup", bld, "--source", src, "--image", old["image"], "--toolchain", TOOLCHAIN]
    + ["--check", "check --locked --workspace", "--limit", "80", "--replace"],
    text=True,
    stdout=subprocess.PIPE,
    stderr=subprocess.STDOUT,
)
time.sleep(5)
settings(branch=old["branch"])
out = Q.communicate()[0]
check("a setup overtaken by another save does not report success", Q.returncode and "not recorded" in out, out)
settings(**now)
# stopped at any moment, a builder leaves no Sandbox; killed outright, the next one clears it away
land("five", ("/a/src/lib.rs", lib("a", 3)), ("/app/build.rs", text(src, "main", "/app/build.rs") + "// five\n"))
there = lambda: "main-" + name in lfs("sandbox", "list").stdout
stays = []
for wait in [x / 10 for x in range(2, 17)] + [5]:
    Q = subprocess.Popen(["python3", RB, "main", bld], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    time.sleep(wait)
    Q.send_signal(signal.SIGTERM)
    Q.wait()
    if there():
        stays.append(wait)
        lfs("sandbox", "remove", "main-" + name, ok=True)
check("stopped after 0.2 to 5 s: no Sandbox stays", not stays, str(stays))
Q = subprocess.Popen(["python3", RB, "main", bld], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
time.sleep(6)
Q.kill()
Q.wait()
check("killed outright: its Sandbox stays", there())
time.sleep(12)  # what it had started ends
rc, out = rb("main", bld)
check("the next one removes it and goes on", rc == 0 and "exists" not in out and not there(), out)
# output no test program uses: the review's order of steps
t = name + "-doc"
start(t)
write(src, t, "/a/src/lib.rs", good)
write(src, t, "/d/src/lib.rs", lib("d", 2))
rc, out = rb("test", bld, t, "--doc")
check("a documentation test passes", rc == 0 and "1 passed" in out, out)
write(src, t, "/d/src/lib.rs", lib("d", 1))
rb("round", bld, t, "--both")
rc, out = rb("test", bld, t, "--doc")
check("and does not use the library of an earlier edit", rc == 0 and "1 passed" in out, out)
write(src, t, "/d/src/lib.rs", lib("d", 2))
rb("run", bld, t, "cargo build --locked --workspace")
write(src, t, "/d/src/lib.rs", lib("d", 1))
rc, out = rb("round", bld, t, "--both")
rb("run", bld, t, "cargo build --locked --workspace")
rc, out = rb("test", bld, t, "--doc")
check("nor what a command of `run` built", rc == 0 and "1 passed" in out, out)
lfs("branch", "publish", src, t)
rb("done", bld, t)
# the same over saved builds: what the full build does not compile stays in the target, from an older source
rb("main", bld)
land("on", feature(src, "main", True))
rb("main", bld)
land("off", feature(src, "main", False))
land("newer", ("/b/src/lib.rs", lib("b", 9)), *seal(1, 9, 1))
rb("main", bld)
t = name + "-again"
start(t)
write(src, t, *feature(src, "main", True))
rc, out = rb("test", bld, t, "whole")
check("a feature switched on, off and on again: not the library of the first time", rc == 0, out)
write(src, t, "/a/src/lib.rs", good)
for what, command in (
    ("wrote", "echo 'pub fn v() -> u32 { 5 }' > a/src/lib.rs; cargo build --locked --workspace --tests"),
    (
        "changed and put back",
        "sed -i.bak 's/{ .* }/{ 5 }/' a/src/lib.rs; cargo build --locked --workspace --tests; mv a/src/lib.rs.bak a/src/lib.rs",
    ),
):
    rc, out = rb("run", bld, t, command)
    check("`run` says that it %s a source file" % what, rc == 0 and "wrote in the source" in out, out)
    rc, out = rb("test", bld, t, "whole")
    check("and nothing builds on what is left", rc and "wrote in the source" in out, out)
    rb("done", bld, t)
    rb("start", bld, t)
    rc, out = rb("test", bld, t, "whole")
    check("after `done` and `start` it is right", rc == 0, out)
rc, out = rb("run", bld, t, "cat Cargo.toml")
rc, out = rb("test", bld, t, "whole")
check("a `run` that only reads changes nothing", rc == 0, out)
rc, out = rb("test", bld, t, "whole", "no-such-program")
check("a name that no program has is refused", rc and "no-such-program" in out, out)
for how in (signal.SIGTERM, signal.SIGKILL):
    Q = subprocess.Popen(
        ["python3", RB, "run", bld, t]
        + ["echo 'pub fn v() -> u32 { 6 }' > a/src/lib.rs; cargo build --locked --workspace --tests; sleep 60"],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    time.sleep(15)
    Q.send_signal(how)
    Q.wait()
    rc, out = rb("test", bld, t, "whole")
    check("after a `run` cut off by %s nothing builds on what is left" % how.name, rc and "cut off" in out, out)
    rc, out = rb("done", bld, t)
    check("nor is it saved", rc == 0 and "discarded" in out, out)
    start(t) if lfs("branch", "get", src, t, ok=True).returncode else rb("start", bld, t)
    rc, out = rb("test", bld, t, "whole")
    check("and after `done` and `start` it is right", rc == 0, out)
# more than one answer of LayerFS holds
ws = t + ":build-target"
lfs(
    "workspace",
    "exec",
    ws,
    "for i in $(seq 30000); do printf '1000000000.000000000\\tgone/a-rather-long-folder-name/file-%d.rs\\n' $i; done >> rust-times",
)
write(src, t, "/a/src/lib.rs", lib("a", 8))
reseal(src, t)
rc, out = rb("test", bld, t, "whole")
size = lfs("workspace", "exec", ws, "wc -l < rust-times; stat -c %s rust-times").stdout
check("a list of times over 1 MiB is read whole", rc == 0 and re.search(r"\b300\d\d\b", size), out + size)
rc, out = rb("test", bld, t)
check("a test program whose feature is on by default is listed", "a/needs" in out, out)
rc, out = rb("test", bld, t, "a/needs")
check("and runs", rc == 0 and "1 tests passed" in out, out)
rb("done", bld, t)
rb("main", bld)
t = name + "-new"
start(t)
rc, out = rb("round", bld, t, "--both")
check("a new task is warm with them", rc == 0 and out.count(" 0 crates") == 2, out)
rb("done", bld, t)
print("all right" if not bad else "%d BAD" % len(bad))
sys.exit(bool(bad))
