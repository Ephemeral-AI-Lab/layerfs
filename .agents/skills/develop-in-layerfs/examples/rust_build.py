"""One warm Rust build of `main` in a build Store, shared by every task on every machine.

Only `layerfs` calls. Pass the caller in LAYERFS_CALLER. <build> is <build-store>/<name>.

  setup  <build> --source <store>/<name> --image I [--toolchain 1.96.0] [--cargo-config F] [--env K=V]...
                          [--build 'test --locked --workspace --tests --no-run ...'] [--check 'clippy ...']
                          once per project: record the settings, build `main` cold, save it. --limit S: a test program is stopped
                          after S seconds (120 by default). --replace: the same with other settings, all given again, in place of the old
  keep   <build>          stay and keep the saved build current: whenever `main` moved, build and check it, save it, and run
                          every test program on it, reporting failures that are new. One per project; end it with kill <pid>
  main   <build>          the same build and save once, without the tests; nothing to do = exit 0
  tests  <build>          run every test program on the saved build once, and record the result for `status`
  start  <build> <task>   a Sandbox of the task's own, with the saved build mounted warm
  test   <build> <task> <name>... [-- <filter and options>]   build and run only the test programs called <name> or
                          <package>/<name> (a regex; `.` is all of them), at the head of the task's Branch
  test   <build> <task>                 list the test programs, by package and name
  test   <build> <task> --doc [-- <options>]   compile and run the documentation tests, which no other step does
  round  <build> <task> --check   the project's lint command on the whole workspace
  round  <build> <task> [--both]  build everything; --both: first the check, which finds errors sooner, then the build
  files  <build> <task> [<text>]        the source files this build compiles, those whose path holds <text>: a file behind a feature
                                        the settings leave out is not among them
  run    <build> <task> '<command>'     any other command in the source, with the build's environment (what it writes in the source is dropped)
  done   <build> <task>   end the task's Sandbox. When `main` now holds exactly what the task built in full and checked, its build
                          becomes the saved one; otherwise it is discarded, which is normal
  status <build> [<task>] [--all]   the saved build, how far `main` is ahead of it, and what fails there since when; with a published
                          <task>, whether the full tests ran on it; --all names the failures the first run had too
"""

import argparse
import base64
import gzip
import hashlib
import json
import os
import re
import shlex
import signal
import subprocess
import sys
import time

DEFAULT_LIMIT = 120
LFS = os.environ.get("LAYERFS", "layerfs")
SRC, TGT = "build-src", "build-target"
ROOT, HOME = "/layerfs/workspaces", "/layerfs/home"
STRIP = {
    "CARGO_PROFILE_DEV_DEBUG": "0",
    "CARGO_PROFILE_TEST_DEBUG": "0",
    "CARGO_PROFILE_DEV_STRIP": "debuginfo",
    "CARGO_PROFILE_TEST_STRIP": "debuginfo",
}


class Refused(Exception):
    def __init__(self, message, returncode=None, raw=None):
        super().__init__(message)
        self.returncode = returncode
        self.raw = message if raw is None else raw


HELD = {"calls": 0, "by": 0, "left": False}


def stop(sig, _):
    """So that `finally` cleans up. LayerFS finishes a call whoever started it, so a stop waits for the call that runs."""
    HELD["by"] = sig
    leave()


def leave():
    if HELD["by"] and not HELD["calls"] and not HELD["left"]:
        HELD["left"] = True  # one stop is enough: another one must not cut off the clean-up
        sys.exit(128 + HELD["by"])


def resume():
    HELD["calls"] -= 1
    leave()


def lfs(*args, stdin=None, ok=()):
    """One call. `busy` and `read again` had no effect, so it is tried again; any other refusal stops the command."""
    for wait in (1, 2, 4, 8, 0):
        HELD["calls"] += 1
        try:
            p = subprocess.run(
                [LFS, *args, "--json"], input=stdin, text=True, capture_output=True, start_new_session=True
            )
        finally:
            resume()
        said = (p.stderr + p.stdout).strip()
        if p.returncode == 0:
            return json.loads(p.stdout) if p.stdout.strip() else {}
        if ("busy before effect" in said or "read again" in said) and wait:
            time.sleep(wait)
            continue
        if any(word in said for word in ok):
            return None
        raise Refused("layerfs %s: %s" % (" ".join(args[:4]), said[-600:]), returncode=p.returncode, raw=said)


def run(ws, command, env=None, stdin=None, logged=False):
    """Run one command in a Workspace. Internal probes stay out of the call log; user-facing steps pass logged=True."""
    args = ["workspace", "exec", ws, command]
    for k, v in (env or {}).items():
        args += ["--env", "%s=%s" % (k, v)]
    if stdin is not None:
        args.append("--stdin")
    proc_env = None
    if not logged:
        proc_env = os.environ.copy()
        proc_env["LAYERFS_LOGS"] = "0"
        proc_env.pop("LAYERFS_LOGS_TAG", None)
    p = subprocess.run([LFS, *args], input=stdin, text=True, capture_output=True, env=proc_env)
    return p.returncode, p.stdout, p.stderr


def long(ws, command, env=None):
    """`run` for an answer of any size: LayerFS answers only the last 1 MiB of an output, so it is fetched in pieces."""
    rc, _, err = run(
        ws, "( %s\n) > ~/long; rc=$?; gzip -c ~/long | base64 -w0 > ~/long.gz; exit $rc" % command, env=env
    )
    parts, size = [], 1000000
    while not parts or len(parts[-1]) == size:
        parts.append(must(ws, "tail -c +%d ~/long.gz | head -c %d; true" % (len(parts) * size + 1, size)))
    return rc, gzip.decompress(base64.b64decode("".join(parts))).decode(), err


def must(ws, command, **kw):
    rc, out, err = run(ws, command, **kw)
    if rc or "stdout was cut" in err:
        raise Refused("in %s: %s\n%s" % (ws, command[:80], (out + err)[-600:]))
    return out


def head(project, branch):
    return lfs("branch", "get", project, branch)["commit"]


def settings(build):
    """rust-build.json on the build project's `main`: the settings, the source Commit of the saved build, and the
    Branch that holds it. The build itself is not published: publishing gives a file with unchanged bytes its old
    time back, and Cargo would take part of the build for stale."""
    got = saved(build, "/rust-build.json")
    if not got:
        raise Refused("%s has no saved build: run setup, or connect its Store to this home" % build)
    return got


def changed(project, new, old, times=True):
    """The paths that differ; with times=False only those whose content or mode does."""
    paths, cursor = set(), None
    while new != old:
        page = lfs(
            "commit", "diff", project, new, "--from", old, "--limit", "1000", *(["--cursor", cursor] if cursor else [])
        )
        paths |= {i["path"].lstrip("/") for i in page["items"] if times or i["change"] not in ("mtime", "identity")}
        cursor = page.get("next_cursor")
        if not cursor:
            break
    return paths


def jobs(conf, ws):
    """What is free on the machine now: idle CPUs, at 1 GB of free memory each, at least a quarter of the CPUs."""
    if os.environ.get("JOBS"):
        return int(os.environ["JOBS"])
    m = lfs("machine", "stats", conf["machine"])
    running = must(ws, "for i in 1 2 3 4; do cut -d' ' -f4 /proc/loadavg; sleep 0.2; done").split()
    busy = sum(int(x.split("/")[0]) - 1 for x in running) // len(running)
    free = (m["memory_total_bytes"] - m["memory_used_bytes"]) >> 30
    return max(1, min(m["cpus"], free, max(m["cpus"] - busy, m["cpus"] // 4)))


def env_of(conf):
    t = "%s/%s" % (ROOT, TGT)
    return {**STRIP, "CARGO_TARGET_DIR": t, "CARGO_HOME": t + "/cargo-home", "TMPDIR": HOME + "/tmp", **conf["env"]}


def cargo(conf, words):
    return "cargo %s%s" % ("+%s " % conf["toolchain"] if conf["toolchain"] else "", words)


def mount(project, branch, box, name, *more):
    return lfs("workspace", "mount", project, branch, "--sandbox", box, "--name", name, "--detail", *more)["commit"]


def line_of(project, branch):
    """`main` is not mounted itself: a Branch at its head is, named after that head and kept as the record."""
    if branch != "main":
        return branch
    at = head(project, "main")
    lfs("branch", "fork", project, "build-" + at[:14], "main", "--at", at, ok=("Exists", "already exists"))
    return "build-" + at[:14]


def pinned(project, branch, at=None):
    """A Branch at one Commit, the head as it is now by default, which nobody moves: a build and its check must see one and
    the same source. Were `main` to move between them, the saved build would claim changes it never compiled."""
    at = at or head(project, branch)
    lfs("branch", "fork", project, "build-" + at[:14], branch, "--at", at, ok=("Exists", "already exists"))
    return "build-" + at[:14]


def drop(box, name):
    """Destroy our Workspace and its uncommitted output, including any running commands."""
    ws = "%s:%s" % (box, name)
    try:
        lfs("workspace", "unmount", ws, "--discard", ok=("not mounted", "NotFound", "NotMounted"))
    except Refused as e:
        if e.returncode != 2 or "unknown option --discard" not in e.raw:
            raise
        lfs("workspace", "unmount", ws, ok=("not mounted", "NotFound", "NotMounted"))


def sandbox(conf, box, ok=()):
    """Create one. A stop that arrives meanwhile waits for `resume`, the first call of the block that removes the Sandbox."""
    HELD["calls"] += 1
    try:
        return lfs("sandbox", "create", box, "--machine", conf["machine"], "--image", conf["image"], ok=ok)
    except Refused:
        resume()
        raise


def me():
    return "%s %d" % (os.uname().nodename, os.getpid())


def gone(who):
    """Whether the process `me` named has ended. Of another machine's process nobody here can tell."""
    host, pid = (who.split() + ["", ""])[:2]
    return (
        host == os.uname().nodename
        and pid.isdigit()
        and subprocess.run(["ps", "-p", pid], capture_output=True).returncode != 0
    )


def clear(box):
    """Both mounts, for a stop may come at any moment, and the Sandbox."""
    drop(box, SRC)
    drop(box, TGT)
    remove(box)


def leftover(box):
    """Remove the Sandbox of a builder or a test run of this script that was killed. True when it was one."""
    if not gone(run("%s:%s" % (box, TGT), "cat ~/owner 2>/dev/null")[1]):
        return False
    clear(box)
    return True


def remove(box):
    for wait in (2, 5, 0):
        try:
            return lfs("sandbox", "remove", box, ok=("NotFound",))
        except Refused as e:  # a process may still be ending on a loaded machine
            if not wait or not re.search("(?i)busy|cgroup", str(e)):
                raise
            time.sleep(wait)


def times_of(ws):
    """What `rust-times` in the target says: the last source seen by a command that compiles, and for every path changed since the
    first build when that was. And the time now. It stays with the output, in every save."""
    rc, out, err = long(ws, "[ ! -e {0} ] || cat {0}".format("%s/%s/rust-times" % (ROOT, TGT)))
    if rc:
        raise Refused("in %s: rust-times could not be read\n%s" % (ws, err[-600:]))
    lines = out.splitlines()
    now = must(ws, "date +%s.%N").strip()
    return lines[0] if lines else "", {p: at for at, _, p in (x.partition("\t") for x in lines[1:])}, now


def note_times(ws, seen, times):
    """Before anything compiles, so that a command cut off is known too. A full build of another source says nothing now."""
    order = sorted(times.items(), key=lambda x: (*map(int, x[1].split(".")), x[0]))
    must(
        ws,
        "cd %s/%s; mkdir -p .task; rm -f .task/build .task/check .task/part; cat > rust-times.new; mv rust-times.new rust-times"
        % (ROOT, TGT),
        stdin="".join("%s\n" % x for x in [seen, *("%s\t%s" % (at, p) for p, at in order)]),
    )


def set_times(conf, ws, at):
    """Cargo compares file times, so give every file the time its content last changed, as far as the kept output goes back:
    what was compiled before that is old, what was compiled after it is good, whichever command compiled it and whether it
    passed. All other files get one old time: a publish or a merge may have given them a new one. The first build runs over that
    old time too: Cargo runs a build script again when the newest time in its package is not the very same."""
    if must(ws, "[ ! -e %s/%s/.task/running ] || echo cut off" % (ROOT, TGT)).strip():
        raise Refused(
            "a `run` was cut off or wrote in the source, and nobody can tell what was compiled: end this task with `done`, "
            "then `start` it again"
        )
    seen, times, now = times_of(ws)
    # the kept output may come from a machine whose clock is ahead: a change must still look newer than it
    ahead = conf.get("saved_at", 0) + 1 - int(now.split(".")[0]) if seen else 0
    if ahead > 60:
        raise Refused("this machine's clock is %d s behind the one that saved the build: set it right first" % ahead)
    if ahead > 0:
        time.sleep(ahead)
        now = times_of(ws)[2]
    new = changed(conf["source"], at, seen, times=False) if seen else set()
    if new or not seen:
        times.update(dict.fromkeys(new, now))
        note_times(ws, at, times)
    must(
        ws,
        "find . -path ./.git -prune -o -newermt @%d -print0 | xargs -0 -r touch -c -h -d 2001-01-01 --"
        % conf.get("since", 978400000),
    )
    if times:
        # oldest first. For a path that is gone, the folder it was in: a build script may watch the folder
        must(
            ws,
            r"""put() { [ ${#all[@]} = 0 ] || printf '%s\0' "${all[@]}" | xargs -0 touch -c -d "@$last" --; all=(); }
            all=(); last=; { read -r _; while IFS=$'\t' read -r at p; do
            [ "$at" = "$last" ] || { put; last=$at; }
            until [ -e "$p" ]; do case $p in */*) p=${p%/*};; *) p=.;; esac; done; all+=("$p")
            done; put; } < """
            + "%s/%s/rust-times" % (ROOT, TGT),
        )


def build(conf, box, branch, kind, part=None):
    """Mount the source, set its times, build, unmount. <part> is the cargo options that pick a few targets: such a build is
    never a pass."""
    ws, t0 = "%s:%s" % (box, SRC), time.time()
    drop(box, SRC)
    at = mount(conf["source"], line_of(conf["source"], branch), box, SRC)
    try:
        set_times(conf, ws, at)
        base = must(ws, "cd %s/%s; rm -f .task/part; cat .task/base 2>/dev/null; true" % (ROOT, TGT)).strip()
        paths = changed(conf["source"], at, base, times=False) if base else set()
        words = picked(conf["build"], part) if part else conf[kind]
        first, _, rest = words.partition(" -- ")
        n = jobs(conf, ws)
        line = cargo(conf, first) + " -j %d" % n + (" -- " + rest if rest else "")
        log = "%s/%s.log" % (HOME, kind)
        rc, out, err = run(
            ws,
            "%s > %s 2>&1; rc=$?; grep -c '^ *\\(Compiling\\|Checking\\)' %s; [ $rc = 0 ] || { grep -A14 -E '^error' %s | head -60 | grep . ; } || tail -40 %s; exit $rc"
            % (line, log, log, log, log),
            env=env_of(conf),
            logged=True,
        )
        if rc and (
            rc >= 124
            or run(
                ws,
                "grep -qE 'signal: (9|15)[,)]|terminated with signal (9|15)|No space left on device|Cannot allocate memory"
                "|spurious network error|failed to download|Could not resolve host|Connection (timed out|refused|reset)|git fetch .*exit status' "
                + log,
            )[0]
            == 0
        ):
            raise Refused(
                "the %s did not finish (exit %d), which says nothing about the source:\n%s"
                % (kind, rc, (out + err)[-900:])
            )
        if rc == 0 and not part:
            passes(ws, at, kind, *(["base"] if kind == "build" else []))
        count, _, detail = out.partition("\n")
        warned = (
            run(ws, "grep '^warning' %s | grep -vcE '^warning: [^ ]+@[0-9]|generated [0-9]+ warning'" % log)[1].strip()
            if rc == 0
            else "0"
        )
        print(
            "%s: %s in %.0f s, %s crates compiled with %d jobs, %d files changed since the last full build%s, source %s"
            % (
                "part" if part else kind,
                "ok" if rc == 0 else "FAILED (exit %d)" % rc,
                time.time() - t0,
                count.strip() or "?",
                n,
                len(paths),
                "" if warned == "0" else ", %s warnings: see ~/%s.log" % (warned, kind),
                at[:14],
            )
        )
        if rc:
            print(detail + err)
        mine = sorted(p for p in paths if p.endswith(".rs"))
        if rc == 0 and mine:  # rustc's dependency lists name every file it read
            seen = must(
                ws,
                "cat > ~/changed; [ -s ~/changed ] && for f in $(cat ~/changed); do [ -e $f ] || echo $f; done; cat $CARGO_TARGET_DIR/debug/{deps,build/*}/*.d 2>/dev/null | grep -E '^[^ ]*[.]rs:$' | tr -d ':' | sed 's#^%s/%s/##' | sort -u | grep -xFf ~/changed; true"
                % (ROOT, SRC),
                env=env_of(conf),
                stdin="\n".join(mine) + "\n",
            ).split()
            for p in [p for p in mine if p not in seen][:10]:
                print(
                    "WARNING: %s changed but nothing compiled it: %sis it behind a feature these settings leave out?"
                    % (p, "a program you did not name? Or " if part else "")
                )
        return rc, at
    finally:
        drop(box, SRC)


def passed(box, kind):
    """The source the last full build or check of this kind passed on, while nothing else was compiled since. Else nothing."""
    return must("%s:%s" % (box, TGT), "cat .task/%s 2>/dev/null; true" % kind).strip()


def passes(ws, at, *kinds):
    must(ws, "cd %s/%s; mkdir -p .task; for k in %s; do echo %s > .task/$k; done" % (ROOT, TGT, " ".join(kinds), at))


def saved(build_, path):
    """A small file on the build project's `main`, or None. One answer holds 48 KiB at most, so it may take several."""
    text, line, at = "", 1, head(build_, "main")
    while line:
        got = lfs("file", "read", build_, "main", path, "--at", at, "--line", str(line), ok=("NotFound",))
        if got is None:
            return None
        text, line = text + got["text"], got.get("next_line")
    try:
        return json.loads(text)
    except ValueError as e:
        raise Refused("%s of %s cannot be read: %s" % (path, build_, e))


def record(build_, path, text, why, still=lambda: True):
    """Publish one small file to the build project's `main`. Another writer in between: look again, and try again."""
    for _ in range(8):
        base = head(build_, "main")
        if not still():
            return False
        branch = "note-%s-%d" % (base[:10], time.time_ns())
        lfs("branch", "fork", build_, branch, "main", "--at", base)
        lfs("file", "write", build_, branch, path, "-m", why, stdin=json.dumps(text(), indent=1) + "\n")
        if lfs("branch", "publish", build_, branch, "--expected", base, ok=('"Conflict"',)) is not None:
            return True
    raise Refused("%s keeps changing: could not record %s" % (build_, path))


def keep(build_, conf, ws, mine, line, at, size, main, name=None):
    """Commit the target to its Branch and publish the pointer to it, unless another build was saved since ours began.
    With a name, that Branch holds this save, and the mounted one goes on. <main> is the Commit of `main` it stands for: the
    same content, and another Commit than <at> when a task built it."""
    t0, before = time.time(), conf.pop("replaces", conf.get("branch"))
    saved_at = int(must(ws, "rm -rf .task tmp rust-build.json; date +%s"))
    lfs("workspace", "commit", ws, "-m", "main build, source %s" % at)
    if name:
        lfs("branch", "fork", build_, name, mine)
    new = {**conf, "built": at, "main": main, "line": line, "branch": name or mine, "saved_at": saved_at}
    if not record(
        build_,
        "/rust-build.json",
        lambda: new,
        "saved build %s, source %s" % (new["branch"], at),
        lambda: (saved(build_, "/rust-build.json") or {}).get("branch") == before,
    ):
        print("another build was saved first; ours is not used")
        return False
    print("saved in %.0f s, %d MB before the Store's deduplication" % (time.time() - t0, size), flush=True)
    return True


def writer(build_, conf):
    """The Sandbox that builds `main`, on a Branch of its own over the saved build. Refused while another one works here."""
    name = build_.split("/")[1]
    box, mine = (
        "main-" + name,
        "main-build-%s-%d" % (re.sub(r"[^a-z0-9]+", "-", os.uname().nodename.lower())[:20], time.time() * 1000),
    )
    made = sandbox(conf, box, ok=("Exists",))
    if made is None:
        resume()
        if leftover(box):
            made = sandbox(conf, box)
        if made is None:
            raise Refused(
                "Sandbox %s exists: `keep`, `main` or `setup` is at work on this machine. If none runs, one was cut off: "
                "layerfs sandbox remove %s" % (box, box)
            )
    try:
        resume()
        lfs("branch", "fork", build_, mine, conf.get("branch", "main"))
        mount(build_, mine, box, TGT, "--writeback")
        ws = "%s:%s" % (box, TGT)
        must(ws, "echo '%s' > ~/owner" % me())
        # incremental/ is a link to the Sandbox's own disk: fast there, and never in a save
        must(
            ws,
            "mkdir -p debug cargo-home ~/tmp ~/inc; [ -L debug/incremental ] || ln -s %s/inc debug/incremental" % HOME,
        )
        if conf.get("cargo_config"):
            must(ws, "cat > cargo-home/config.toml", stdin=conf["cargo_config"])
        if conf.get("built"):
            passes(ws, conf["built"], "build", "check", "base")
        return box, mine
    except BaseException:  # a stop too
        clear(box)
        raise


def whole(conf, box, line):
    """Build and check one source. Old variants pile up when dependencies or settings change: then once more, clean."""
    ws = "%s:%s" % (box, TGT)
    for cold in (False, True) if conf.get("built") else (True,):
        if cold:
            conf["since"] = int(time.time()) - 3600  # an hour for clocks that differ
        kinds = ["build"] + (["check"] if conf["check"] else [])
        for kind in reversed(kinds) if cold else kinds:  # cold, the check comes first: a wrong command shows sooner
            rc, at = build(conf, box, line, kind)
            sys.stdout.flush()
            if rc:
                return rc, at, kind
        if conf["check"] and not cold:
            # the check may have compiled procedural macros again, which makes the programs built with them look old
            rc, at = build(conf, box, line, "build")
            if rc:
                return rc, at, "build"
        size = int(must(ws, "du -sm . | cut -f1").strip())
        if cold:
            conf["size_mb"] = size
        if cold or size <= 1.3 * conf["size_mb"] + 200:
            return 0, at, size
        print(
            "%d MB, was %d: old variants piled up (dependencies or settings changed), building clean"
            % (size, conf["size_mb"])
        )
        must(
            ws,
            "find debug -mindepth 1 -maxdepth 1 ! -name incremental -exec rm -rf {} +; rm -rf ~/inc/* .task rust-times",
        )


def make(build_, conf, branch):
    """Build `branch` over the saved build once, and publish a pointer to it: two builds never mix. The exit code, and whether
    ours is the saved one now."""
    line = pinned(conf["source"], branch)
    box, mine = writer(build_, conf)
    try:
        rc, at, size = whole(conf, box, line)
        return rc, not rc and keep(build_, conf, "%s:%s" % (box, TGT), mine, line, at, size, at)
    finally:
        clear(box)


def c_setup(a):
    old = saved(a.build, "/rust-build.json")
    if old and not a.replace:
        raise Refused(
            "%s is set up already: use main. To change its settings, give them all again with --replace" % a.build
        )
    words = lambda x: re.sub(r"^cargo +([+]\S+ +)?", "", x.strip())
    if re.search(r" (--(lib|bins?|test|examples?|bench(es)?|package|exclude)|-p)(?![\w-])", " " + words(a.build_words)):
        raise Refused("--build must build every test program (`--tests` or `--all-targets`), without -p or --exclude")
    conf = {
        "source": a.source,
        "toolchain": a.toolchain,
        "image": a.image,
        "machine": a.machine,
        "build": words(a.build_words),
        "check": words(a.check or ""),
        "env": dict(e.split("=", 1) for e in a.env),
        "cargo_config": open(a.cargo_config).read() if a.cargo_config else "",
        "limit": a.limit,
    }
    if old:
        conf["replaces"] = old["branch"]
        if old["check"] and a.check is None:
            raise Refused("this project has a lint: give --check '%s' again, or --check '' to end it" % old["check"])
    print(
        "downloading and building everything; nothing is printed until a step ends. To watch: layerfs workspace exec main-%s:%s 'tail -n 3 ~/*.log'"
        % (a.build.split("/")[1], TGT),
        flush=True,
    )
    rc, ours = make(a.build, conf, a.source_branch)
    if not rc and not ours:
        raise Refused("another build was saved during this one, so these settings are not recorded: run setup again")
    return rc


def c_main(a):
    conf = settings(a.build)
    if not changed(conf["source"], head(conf["source"], a.source_branch), conf["built"], times=False):
        print("the saved build is current: source %s" % conf["built"][:14])
        return 0
    rc, ours = make(a.build, conf, a.source_branch)
    if changed(conf["source"], head(conf["source"], a.source_branch), settings(a.build)["built"], times=False):
        print("the saved build is behind %s: run main again" % a.source_branch)
        return rc or int(not ours)
    return rc


SETTINGS = ("build", "check", "env", "image", "toolchain", "machine", "cargo_config", "limit")


def shape(conf):
    """Names the settings: output of one shape is never saved as another's."""
    return hashlib.sha256(json.dumps([conf.get(k) for k in SETTINGS], sort_keys=True).encode()).hexdigest()[:16]


def say(text):
    print(time.strftime("%F %T ") + text, flush=True)


def published(project, branch):
    """The newest Commits of `branch`: Commit -> the Branch each came from."""
    got, cursor = {}, None
    for _ in range(4):
        page = lfs("commit", "list", project, branch, "--limit", "50", *(["--cursor", cursor] if cursor else []))
        got.update((c["commit"], c.get("source_branch") or c["commit"][:14]) for c in page["items"])
        cursor = page.get("next_cursor")
        if not cursor:
            break
    return got


def landed(project, branch, since, upto):
    """The Branches published after Commit <since>, up to and with <upto>, newest first; none when that is unknown."""
    got = published(project, branch)
    order = list(got)
    if since not in got or upto not in got:
        return []
    return [got[c] for c in order[order.index(upto) : order.index(since)]]


def note(build_, **what):
    record(build_, "/rust-main.json", lambda: {**(saved(build_, "/rust-main.json") or {}), **what}, "state of main")


def c_keep(a):
    """Its Sandbox stays, so incremental/ stays warm between builds. Tests run beside it, in a Sandbox of their own."""
    failures, tests, tries, source = 0, None, {}, settings(a.build)["source"]
    say("keeping %s current; end it with: kill %d" % (a.build, os.getpid()))
    try:
        while failures < 5:
            box = None
            try:
                conf = settings(a.build)
                box, mine = writer(a.build, conf)
                n, bad = 0, None
                while True:
                    if tests and tests.poll() is not None:
                        tests = None
                    now, kept, state = (
                        head(source, a.source_branch),
                        settings(a.build),
                        saved(a.build, "/rust-main.json") or {},
                    )
                    # before the next build, not after the last one: `main` may never stand still
                    n_tries, again_at = tries.get(kept["built"], (0, 0))
                    if (
                        not tests
                        and not a.no_tests
                        and state.get("tested") != kept["built"]
                        and n_tries < 3
                        and time.time() > again_at
                    ):
                        tries = {kept["built"]: (n_tries + 1, time.time() + 60)}
                        if n_tries == 2:
                            say(
                                "the full tests did not finish twice; this is the last try for source %s"
                                % kept["built"][:14]
                            )
                        tests = subprocess.Popen(
                            [
                                sys.executable,
                                os.path.abspath(__file__),
                                "tests",
                                a.build,
                                "--source-branch",
                                a.source_branch,
                            ]
                        )
                    if now == bad or not changed(source, now, kept["built"], times=False):
                        if now != bad and state.get("broken"):
                            note(a.build, broken=None)  # repaired by a revert, or by a build someone else saved
                        failures = 0
                        time.sleep(5)
                        continue
                    if shape(kept) != shape(conf):
                        break  # other settings: begin again from the build saved with them
                    conf.update(built=kept["built"], branch=kept["branch"])
                    t0, line = time.time(), pinned(source, a.source_branch, now)
                    rc, at, size = whole(conf, box, line)
                    if rc:
                        bad = at
                        who = landed(source, a.source_branch, kept.get("main", kept["built"]), at)
                        note(a.build, broken=at, step=size, since=who)
                        say(
                            "BROKEN: %s of main %s fails; published since the last good build: %s"
                            % (size, at[:14], ", ".join(who) or "?")
                        )
                        continue
                    n, t1, failures = n + 1, time.time(), 0
                    if keep(a.build, conf, "%s:%s" % (box, TGT), mine, line, at, size, at, "%s-%d" % (mine, n)):
                        say(
                            "KEPT %d: built in %.0f s, saved in %.0f s, source %s"
                            % (n, t1 - t0, time.time() - t1, at[:14])
                        )
                    passes("%s:%s" % (box, TGT), at, "build", "check", "base")
            except Refused as e:
                failures += 1
                say("STOPPED: %s; beginning again from the saved build in %d s" % (e, 10 * failures))
                if box is None and "exists" in str(e):
                    return 1
            finally:
                if box:
                    clear(box)
            time.sleep(10 * failures)
        return 1
    finally:
        if tests and tests.poll() is None:
            tests.terminate()
            tests.wait()


def c_tests(a):
    """A failure counts as new when the last full run did not have it and it fails again alone."""
    conf, t0 = settings(a.build), time.time()
    a.task = "tests-" + a.build.split("/")[1]
    was = saved(a.build, "/rust-main.json") or {}
    leftover(a.task)
    c_start(a)
    try:
        begin(a.task)
        at = passed(a.task, "build")
        conf = settings(a.build) if settings(a.build)["built"] == at else conf
        a.branch = pinned(conf["source"], conf.get("line", "main"), at)
        got = programs(conf, a, ["."], [], quiet=True)
        if got is None:
            return 1
        known = was.get("failing") or {}
        known = known if isinstance(known, dict) else dict.fromkeys(known)
        new, still, said = [x for x in got["failing"] if x not in known] if "failing" in was else [], [], ""
        named = [x.split(" ", 1) for x in new if " " in x and " (" not in x]
        whole_ = sorted({x.split(" ")[0] for x in new if " " not in x or " (" in x})
        for names, args in (
            (sorted({f for f, _ in named}), ["--exact", *sorted({one for _, one in named})]),
            (whole_, []),
        ):
            if names:
                again = programs(conf, a, [re.escape(f) for f in names], args)
                still, said = still + again["failing"], said + again["said"]
        # it also fails again when its program now dies or hangs, or when another test of a program that died fails now
        gone_ = {x.split(" ")[0] for x in still if " " not in x or " (" in x}
        worse = {x.split(" ")[0] for x in still if x not in known}
        fails = lambda x: (
            x in still or x.split(" ")[0] in gone_ or (" " not in x or " (" in x) and x.split(" ")[0] in worse
        )
        flaky = [x for x in new if not fails(x)]
        new = [x for x in new if fails(x)]
        main_ = conf.get("main", at)
        who = landed(conf["source"], a.source_branch, was.get("main"), main_)
        failing = {
            x: {"since": at, "landed": who} if x in new else known.get(x) for x in got["failing"] if x not in flaky
        }
        note(
            a.build,
            tested=at,
            main=main_,
            programs=got["programs"],
            passed=got["passed"],
            failed=len(failing),
            failing=failing,
            new=new,
            flaky=flaky,
            landed=who,
            output=said[:6000],
        )
        say(
            "TESTS of source %s: %d programs, %d passed, %d failed; %d new failures%s; %.0f s"
            % (
                at[:14],
                got["programs"],
                got["passed"],
                got["failed"],
                len(new),
                ", %d passed when run again" % len(flaky) if flaky else "",
                time.time() - t0,
            )
        )
        for x in new:
            print("NEW FAILURE: %s" % x)
        if new:
            print("published since the last full run: %s" % (", ".join(who) or "?"), flush=True)
        return int(bool(new))
    finally:
        end(a.task)
        clear(a.task)


def begin(box):
    """One step at a time in a task's Sandbox: a second one would end the first."""
    ws = "%s:%s" % (box, TGT)
    if run(ws, "true")[0]:
        raise Refused("task %s has no build mounted here: run `start` first" % box)
    for again in (True, False):
        if run(ws, "set -C; echo '%s %d' > ~/step" % (me(), time.time_ns()))[0] == 0:
            return
        who = must(ws, "cat ~/step 2>/dev/null; true").strip()
        if not gone(who) or not again:
            raise Refused(
                "another step of this task is running (%s): wait for it. If it was cut off elsewhere: "
                "layerfs workspace exec %s 'rm ~/step'" % (who or "?", ws)
            )
        # its process is gone: it was cut off. Only the one that moves this very file away may go on
        must(ws, "mkdir ~/step.%s 2>/dev/null && rm -f ~/step; true" % who.replace(" ", "."))


def end(box):
    run("%s:%s" % (box, TGT), "rm -f ~/step")


def c_start(a):
    conf, t0 = settings(a.build), time.time()
    source = conf["built"]
    sandbox(conf, a.task)
    try:
        resume()
        mine = "%s-%d" % (a.task, time.time() * 1000)  # a restarted task gets the newest saved build, not its old one
        lfs("branch", "fork", a.build, mine, conf.get("branch", "main"))
        mount(a.build, mine, a.task, TGT, "--writeback")
        must(
            "%s:%s" % (a.task, TGT),
            "mkdir -p ~/tmp ~/inc ~/target-tmp .task; rm -rf tmp; ln -s ~/target-tmp tmp; echo %s > .task/branch; echo %s > .task/shape; echo '%s' > ~/owner"
            % (mine, shape(conf), me()),
        )
        passes("%s:%s" % (a.task, TGT), source, "build", "check", "base")
    except BaseException:  # a stop too
        clear(a.task)
        raise
    print("ready in %.1f s: Sandbox %s" % (time.time() - t0, a.task))


def c_round(a):
    conf = settings(a.build)
    kinds = ["check", "build"] if a.both else ["check"] if a.check else ["build"]
    if not conf["check"]:
        if a.check:
            raise Refused("this project has no recorded check command, so there is nothing to run here")
        if a.both:
            print("no check command is recorded for this project: only the build runs")
        kinds = ["build"]
    for kind in kinds:
        rc, at = build(conf, a.task, a.branch or a.task, kind)
        if rc:
            return rc
    return 0


def picked(words, part):
    """The build command with its choice of targets replaced. `--workspace` stays: with -p Cargo picks other features and
    compiles a second copy of the dependencies."""
    words = re.sub(r" --(tests|all-targets|lib|bins|examples|benches)\b| --(test|bin|example|bench)[ =]\S+", "", words)
    return words + " " + part


def targets(conf, ws):
    """Every test program of the workspace, `<package>/<name>` -> the cargo options that pick it, and the packages by manifest.
    One that needs a feature is among them when Cargo turns that feature on, by the settings, by default or for another crate."""
    flags = re.findall(r"--all-features|--no-default-features|--features[ =](?:'[^']*'|\"[^\"]*\"|\S+)", conf["build"])
    rc, out, err = long(
        ws,
        cargo(conf, "metadata --offline --format-version 1 %s" % " ".join(flags))
        + " --filter-platform $(%s -vV | sed -n 's/^host: //p')" % cargo(conf, "").strip().replace("cargo", "rustc", 1),
        env=env_of(conf),
    )
    if rc:
        raise Refused("cargo could not list the test programs:\n" + err[-600:])
    d, got, names = json.loads(out), {}, {}
    on = {n["id"]: set(n["features"]) for n in d["resolve"]["nodes"]}
    for p in d["packages"]:
        if p["id"] not in d["workspace_members"]:
            continue
        names[p["manifest_path"]] = p["name"]
        for x in p["targets"]:
            kind = x["kind"][0]
            off = [f for f in x.get("required-features", []) if "/" not in f and f not in on.get(p["id"], ())]
            if x.get("test") and kind != "custom-build" and not off:
                got.setdefault("%s/%s" % (p["name"], x["name"]), set()).add(
                    "--%s %s" % (kind, x["name"]) if kind in ("test", "bin", "example", "bench") else "--lib"
                )
    return got, names


def chosen(names, wanted):
    alike = lambda want, x: re.fullmatch(want.replace("-", "_"), x.replace("-", "_"))
    return [f for f in names if any(w in (".", f) or alike(w, f) or alike(w, f.split("/", 1)[1]) for w in wanted)]


def programs(conf, a, wanted, args, quiet=False):
    """Build what is not built yet of the wanted test programs, and run them. None: it did not compile."""
    ws, t0 = "%s:%s" % (a.task, SRC), time.time()
    branch = a.branch or a.task
    drop(a.task, SRC)
    at = mount(conf["source"], branch, a.task, SRC)
    try:
        all_, names = targets(conf, ws)
    finally:
        drop(a.task, SRC)
    if not wanted:
        print("\n".join(sorted(all_)))
        return {}
    unknown = [w for w in wanted if not chosen(all_, [w])]
    if unknown:
        raise Refused("no test program is called %s; the names: test <build> <task>" % " or ".join(unknown))
    todo = chosen(all_, wanted)
    good = passed(a.task, "build")
    part = None if len(todo) == len(all_) else " ".join(sorted(set().union(*(all_[f] for f in todo))))
    same = "%s %s" % (at, part)  # the very same programs of the very same Commit were built last: only run them
    if (
        not (good and not changed(conf["source"], at, good, times=False))
        and must("%s:%s" % (a.task, TGT), "cat .task/part 2>/dev/null; true").strip() != same
    ):
        rc, at = build(conf, a.task, branch, "build", part)
        if rc:
            return None
        if part:
            must("%s:%s" % (a.task, TGT), "echo %s > .task/part" % shlex.quote("%s %s" % (at, part)))
    if mount(conf["source"], branch, a.task, SRC) != at:
        drop(a.task, SRC)
        raise Refused("the task's Branch moved during this step: run it again")
    try:
        set_times(conf, ws, at)
        env, words = env_of(conf), picked(conf["build"], part) if part else conf["build"]
        # Cargo names the programs it built and the package each belongs to; everything is built already
        rc, out, err = long(
            ws,
            cargo(conf, words)
            + ' --message-format=json 2>~/programs.err | grep \'"executable":"\' | grep \'"test":true\'; exit ${PIPESTATUS[0]}',
            env=env,
        )
        if rc:
            raise Refused("cargo could not name the test programs:\n" + err[-600:])
        files = {}
        for m in map(json.loads, out.splitlines()):
            name = "%s/%s" % (names.get(m["manifest_path"]), m["target"]["name"])
            if m["profile"]["test"] and name in todo:
                files[os.path.basename(m["executable"])] = name
        lacking = sorted(set(todo) - set(files.values()))
        if lacking and (part or not files):
            raise Refused("cargo built no program for %s" % ", ".join(lacking[:10]))
        if lacking:
            print("NOT RUN, for the project's settings do not build them: %s" % ", ".join(lacking))
        # cargo runs them itself, so folder, environment and .cargo/config.toml are the project's own; the runner it is
        # given skips every program that was not asked for
        runner = r"""#!/bin/bash
p=$1; shift; b=$(basename "$p"); grep -qxF "$b" ~/selected || exit 0
timeout LIMIT "$p" "$@" > ~/test.$b.log 2>&1; rc=$?
if [ $rc != 0 ]; then
  echo "BAD $b $rc"
  sed -nE "s#^test (.*) [.][.][.] FAILED\$#LOST $b \1#p" ~/test.$b.log | sed 's# - should panic$##'
  [ -n "$QUIET" ] || tail -30 ~/test.$b.log
fi
echo "RAN $b"
sed -nE "s#^test result: .*[.] ([0-9]+) passed; ([0-9]+) failed; ([0-9]+) ignored.*#RESULT \1 \2 \3#p" ~/test.$b.log
"""
        limit = conf.get("limit") or DEFAULT_LIMIT
        must(ws, "cat > ~/runner; chmod 755 ~/runner", stdin=runner.replace("LIMIT", str(limit)))
        must(ws, "cat > ~/selected", stdin="\n".join(files) + "\n")
        words = words.replace("--no-run", "") + ' --config \'target."cfg(all())".runner="%s/runner"\' -- %s' % (
            HOME,
            " ".join(shlex.quote(x) for x in args),
        )
        rc, out, err = run(
            ws,
            cargo(conf, words) + " 2>~/cargo-test.err",
            env={**env, **({"QUIET": "1"} if quiet else {})},
            logged=True,
        )
        got, said, lost = {"programs": 0, "passed": 0, "failed": 0, "ignored": 0}, [], {}
        for line in out.splitlines():
            word, _, rest = line.partition(" ")
            b, _, what = rest.partition(" ")
            if word == "RAN" and rest in files:
                got["programs"] += 1
            elif word == "RESULT":
                for k, x in zip(("passed", "failed", "ignored"), rest.split()):
                    got[k] += int(x)
            elif word == "BAD" and b in files:
                how = {"101": "", "124": "(stopped after %d s)" % limit}.get(
                    what, "(exit %s)" % what
                )  # 101: tests failed
                lost[files[b]] = [how] if how else []
                said.append(("FAILED %s %s" % (files[b], how)).rstrip())
            elif word == "LOST" and b in files:
                lost[files[b]].append(what)
            else:
                said.append(line)
        if got["programs"] != len(files):
            raise Refused(
                "only %d of %d programs ran:\n%s" % (got["programs"], len(files), must(ws, "tail -20 ~/cargo-test.err"))
            )
        got["failing"] = sorted(x for f, tests in lost.items() for x in ([f + " " + one for one in tests] or [f]))
        got["said"] = "\n".join(said)
        if not quiet and said:
            print(got["said"])
        print(
            "%d programs, %d failed; %d tests passed, %d failed, %d ignored; %.0f s, source %s"
            % (len(files), len(lost), got["passed"], got["failed"], got["ignored"], time.time() - t0, at[:14]),
            flush=True,
        )
        return got
    finally:
        drop(a.task, SRC)


def doc_tests(conf, a, args):
    ws, t0 = "%s:%s" % (a.task, SRC), time.time()
    drop(a.task, SRC)
    at = mount(conf["source"], a.branch or a.task, a.task, SRC)
    try:
        set_times(conf, ws, at)
        rc, out, err = run(
            ws,
            cargo(
                conf,
                picked(conf["build"], "--doc").replace("--no-run", "")
                + " -j %d -- %s" % (jobs(conf, ws), " ".join(map(shlex.quote, args))),
            )
            + " > ~/doc.log 2>&1; rc=$?; [ $rc = 0 ] || tail -60 ~/doc.log; grep '^test result' ~/doc.log | sed 's/^/=/'; exit $rc",
            env=env_of(conf),
            logged=True,
        )
        if rc >= 124:
            raise Refused("the documentation tests did not finish (exit %d):\n%s" % (rc, (out + err)[-900:]))
        if rc and "no library targets found" in out:
            print("no library here, so no documentation tests")
            return 0
        count = [
            sum(int(m) for m in re.findall(r"^=.* (\d+) %s;" % k, out, re.MULTILINE))
            for k in ("passed", "failed", "ignored")
        ]
        print(
            "\n".join([l for l in out.splitlines() if not l.startswith("=")] + [""]).lstrip("\n")
            + "documentation tests: %d passed, %d failed, %d ignored; %.0f s, source %s"
            % (*count, time.time() - t0, at[:14])
        )
        if not rc and not count[0]:
            print("FAILED: no test ran")
        return rc or int(not count[0])
    finally:
        drop(a.task, SRC)


def c_test(a):
    conf = settings(a.build)
    if a.doc:
        return doc_tests(conf, a, [x for x in [a.name, *a.args, *a.after] if x])
    got = programs(conf, a, [x for x in [a.name, *a.args] if x], a.after)
    if got is None or got == {}:
        return int(got is None)
    if got["failing"]:
        return 1
    if not got["passed"]:
        print("FAILED: no test ran; the filter matches nothing")
        return 1
    return 0


def c_files(a):
    script = (
        "cat debug/{deps,build/*}/*.d 2>/dev/null | grep -E '^[^ ]*[.]rs:$' | tr -d ':' | sed 's#^%s/%s/##' | grep -v '^/' | sort -u"
        % (
            ROOT,
            SRC,
        )
    )
    files = [f for f in long("%s:%s" % (a.task, TGT), script)[1].splitlines() if (a.name or "") in f]
    print("\n".join(files) if files else "none")
    return 0 if files else 1


def c_run(a):
    """What it compiles nobody can tell: it ends every pass, and once it wrote in the source nothing builds on what is left."""
    conf, ws = settings(a.build), "%s:%s" % (a.task, SRC)
    drop(a.task, SRC)
    at = mount(conf["source"], a.branch or a.task, a.task, SRC)
    try:
        set_times(conf, ws, at)
        # should anything cut this off, `set_times` finds the mark and refuses to build on what is left
        must(ws, "cd %s/%s/.task; rm -f build check part ~/wrote; touch running ~/before" % (ROOT, TGT))
        rc, out, err = run(
            ws,
            "exec 2>&1\n( %s\n)\nrc=$?; find . -path ./.git -prune -o \\( -newer ~/before -o -cnewer ~/before \\) -printf '%%P\\n' > ~/wrote.new; mv ~/wrote.new ~/wrote; exit $rc"
            % " ".join([a.name or "true", *a.args, *(["--", *a.after] if a.after else [])]),
            env={**env_of(conf), **({"RUSTUP_TOOLCHAIN": conf["toolchain"]} if conf["toolchain"] else {})},
            logged=True,
        )
        lost, wrote, _ = long(ws, "cat ~/wrote")
        if lost:
            raise Refused("the command did not come to its end (exit %d):\n%s" % (rc, (out + err)[-900:]))
        if not wrote:
            must(ws, "rm %s/%s/.task/running" % (ROOT, TGT))
        if (out + err).strip():
            print((out + err).rstrip())
        if wrote:
            print(
                "it wrote in the source (%s), and may have compiled that: before the next step, `done` and `start`"
                % ", ".join([p or "." for p in wrote.splitlines()][:5])
            )
        print("run: %s" % ("ok" if rc == 0 else "FAILED (exit %d)" % rc))
        return rc
    finally:
        drop(a.task, SRC)


def c_done(a):
    conf, ws, why = settings(a.build), "%s:%s" % (a.task, TGT), ""
    rc, mine, err = run(ws, "cat .task/branch")
    if (
        rc
    ):  # never remove what `start` did not make; after a machine restart its mount is gone, and only the person knows
        if "no Sandbox named" in err:
            print("%s: no such Sandbox, nothing to end" % a.task)
            return 0
        raise Refused(
            "Sandbox %s holds no build that `start` mounted, so it stays. If it was yours before a machine restart: "
            "layerfs sandbox remove %s" % (a.task, a.task)
        )
    drop(a.task, SRC)
    now, kinds = head(conf["source"], a.source_branch), ["build"] + (["check"] if conf["check"] else [])
    good = [passed(a.task, kind) for kind in kinds]
    at = good[0]
    if not all(good):
        why = (
            "it is not a full build and check of the task's last Commit; whoever keeps the build builds `%s`"
            % a.source_branch
        )
    elif must(ws, "cat .task/shape").strip() != shape(conf):
        why = "the project's settings changed meanwhile"
    elif changed(conf["source"], now, at, times=False):
        why = "%s is not what this task built" % a.source_branch
    elif not changed(conf["source"], now, conf["built"], times=False):
        why = "the saved build is current"
    elif conf["check"] and build(conf, a.task, a.branch or a.task, "build") != (0, at):  # see `whole`
        why = "its last build failed, or the task's Branch moved"
    else:
        size = int(must(ws, "du -sm . | cut -f1").strip())
        if size > 1.3 * conf["size_mb"] + 200:
            why = "it holds old variants (%d MB, was %d)" % (size, conf["size_mb"])
        elif not keep(a.build, conf, ws, mine.strip(), a.branch or a.task, at, size, now):
            why = "another was saved first"
    clear(a.task)
    print("%s: Sandbox removed, build %s" % (a.task, "discarded: " + why if why else "saved"))


def c_status(a):
    conf = settings(a.build)
    was, now, m = conf["built"], head(conf["source"], a.source_branch), saved(a.build, "/rust-main.json") or {}
    print(
        "saved build: source %s; %s is %s; %d paths differ"
        % (was[:14], a.source_branch, now[:14], len(changed(conf["source"], now, was, times=False)))
    )
    if m.get("broken") and changed(conf["source"], now, was, times=False):
        print(
            "BROKEN: the %s of %s %s fails; published since the last good build: %s"
            % (m["step"], a.source_branch, m["broken"][:14], ", ".join(m["since"]) or "?")
        )
    if m.get("tested"):
        failing = m["failing"] if isinstance(m["failing"], dict) else dict.fromkeys(m["failing"])
        print(
            "last full test run: source %s, %d programs, %d tests passed, %d failed"
            % (m["tested"][:14], m["programs"], m["passed"], len(failing))
        )
        for x, how in failing.items():
            if how:
                print(
                    "%s: %s; first in the run of source %s; published before it: %s"
                    % (
                        "NEW FAILURE" if x in m["new"] else "STILL FAILING",
                        x,
                        how["since"][:14],
                        ", ".join(how["landed"]) or "?",
                    )
                )
        old = [x for x, how in failing.items() if not how]
        if old:
            print(
                "%d failed in the first run already%s"
                % (len(old), ":\n  " + "\n  ".join(old) if a.all or len(old) <= 5 else "; --all names them")
            )
        if m["new"] and m.get("output"):
            print("what the new ones said:\n" + m["output"])
    else:
        print("no full test run is recorded")
    if a.task:
        got = published(conf["source"], a.source_branch)
        order = list(got)
        mine = next((i for i, c in enumerate(order) if got[c] == a.task), None)
        reached = lambda c: c in order and order.index(c) <= mine
        print(
            "%s: %s"
            % (
                a.task,
                "not among the newest publications to %s" % a.source_branch
                if mine is None
                else "published; %s; %s"
                % (
                    "in the saved build" if reached(conf.get("main", was)) else "not built yet",
                    "its tests have run" if reached(m.get("main")) else "the full tests have not run on it yet",
                ),
            )
        )


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("command", choices=[k[2:] for k in globals() if k.startswith("c_")])
    p.add_argument("build")
    p.add_argument("task", nargs="?")
    p.add_argument("name", nargs="?")
    p.add_argument("args", nargs="*")
    p.add_argument("--source")
    p.add_argument("--source-branch", default="main")
    p.add_argument("--image")
    p.add_argument("--machine", default="docker")
    p.add_argument("--toolchain", default="")
    p.add_argument("--cargo-config")
    p.add_argument("--env", action="append", default=[])
    p.add_argument("--branch")
    p.add_argument("--doc", action="store_true")
    p.add_argument("--both", action="store_true")
    p.add_argument("--build", dest="build_words", default="test --locked --workspace --tests --no-run")
    p.add_argument("--check", nargs="?", const="yes")
    p.add_argument("--no-tests", action="store_true")
    p.add_argument("--all", action="store_true")
    p.add_argument("--replace", action="store_true")
    p.add_argument("--limit", type=int, default=DEFAULT_LIMIT)
    argv = sys.argv[1:]
    cut = argv.index("--") if "--" in argv else len(argv)
    a = p.parse_intermixed_args(argv[:cut])
    a.after = argv[cut + 1 :]
    signal.signal(signal.SIGTERM, stop)
    signal.signal(signal.SIGINT, stop)
    if signal.getsignal(signal.SIGHUP) != signal.SIG_IGN:  # not under nohup
        signal.signal(signal.SIGHUP, stop)
    if not os.environ.get("LAYERFS_CALLER"):
        sys.exit("set LAYERFS_CALLER")
    if (
        a.command in ("start", "round", "test", "files", "run", "done")
        and not a.task
        or a.command == "setup"
        and not (a.source and a.image)
    ):
        sys.exit(__doc__)
    try:
        step = a.command in ("round", "test", "run", "done")
        if a.command == "done" and run("%s:%s" % (a.task, TGT), "true")[0]:
            step = False  # the mount is gone already (a machine restart): only clean up
        if step:
            begin(a.task)
        try:
            rc = globals()["c_" + a.command](a) or 0
        finally:
            if step and a.command != "done":
                end(a.task)
        sys.exit(rc)
    except Refused as e:
        sys.exit("STOPPED: %s" % e)


if __name__ == "__main__":
    main()
