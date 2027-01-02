"""Guard one patch after an unrelated write. Linux, no mount.

Run guard_patch.py MAIN FIX MAIN_COMMIT FIX_COMMIT. For PostgreSQL set
GUARD_PG=1 and use a disposable PostgreSQL 17 on loopback:5432, trust for
postgres, pg_stat_statements in postgres and a 10 ms netem delay on replies.
Each arm has a fresh home and Store. The kernel cache after identical setup
is warm. Each new CLI uses its own home's worker warmed by the same setup.
"""

import json
import os
import platform
import secrets
import signal
import subprocess
import sys
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack, contextmanager
from pathlib import Path
from statistics import median

SIZES = {"small": 8, "large": 256, "opposite": 1}
PATCH = b"--- a/a\n+++ b/a\n@@ -1 +1 @@\n-old\n+new\n"
PG = os.getenv("GUARD_PG") == "1"
STORE = "postgresql" if PG else "sqlite"


def sql(statement):
    return subprocess.check_output(
        [
            "psql",
            "-XAtw",
            "-v",
            "ON_ERROR_STOP=1",
            "-h",
            "127.0.0.1",
            "-U",
            "postgres",
            "-d",
            "postgres",
            "-c",
            statement,
        ],
        text=True,
    ).strip()


def snapshot(home, db):
    if not PG:
        return (home / "home/store/t/store.sqlite").stat().st_size, 0
    row = sql(
        f"SELECT pg_database_size('{db}'), coalesce(sum(calls), 0) FROM pg_stat_statements "
        f"WHERE dbid = (SELECT oid FROM pg_database WHERE datname = '{db}')"
    )
    size, calls = row.split("|")
    return int(size), int(calls)


def worker_usage(home):
    """Match only our own host worker's lock, including device and inode."""
    lock = (home / "home/machine/linux-host/worker.lock").stat()
    key = f"{os.major(lock.st_dev):02x}:{os.minor(lock.st_dev):02x}:{lock.st_ino}"
    for record in Path("/proc/locks").read_text().splitlines():
        fields = record.split()
        if fields[5] != key:
            continue
        proc = Path("/proc") / fields[4]
        ticks = (proc / "stat").read_text().rsplit(")", 1)[1].split()
        cpu = (int(ticks[11]) + int(ticks[12])) * 1000 / os.sysconf("SC_CLK_TCK")
        rss = {}
        for line in (proc / "status").read_text().splitlines():
            if line.startswith(("VmRSS:", "VmHWM:")):
                field, kb, _ = line.split()
                rss[field] = int(kb) * 1024 / 1e6
        return proc.name, cpu, rss["VmRSS:"], rss["VmHWM:"]
    raise RuntimeError("no host worker for this sample")


def prepare(build, size, root, db):
    home, data, saved = root / "home", root / "data", root / "saved"
    home.mkdir()
    data.mkdir()
    names = ["a"] + [f"link{i}" for i in range(1, size)]
    (data / "a").write_bytes(b"old\n")
    for name in names[1:]:
        os.link(data / "a", data / name)
    env = dict(os.environ, LAYERFS_ROOT=str(home))

    def call(*args, stdin=b""):
        return subprocess.check_output([build, *args], env=env, input=stdin)

    call("home", "init")
    call("machine", "start", "linux-host")
    if PG:
        call(
            "store",
            "connect",
            "t",
            f"postgresql://127.0.0.1:5432/{db}",
            "--user",
            "postgres",
            "--password-stdin",
            stdin=b"unused\n",
        )
    else:
        call("store", "create", "t", "--machine", "linux-host")
    base = json.loads(call("project", "init", "t/p", data, "--json"))["commit"]
    call("branch", "fork", "t/p", "w", "main")
    call("file", "write", "t/p", "w", "/extra", "--create", stdin=b"marker\n")

    return build, db, home, env, base, call, saved, names


def measure(build, db, home, env, base, call, saved, names):
    before, calls = snapshot(home, db)
    pid, cpu, _, _ = worker_usage(home)
    args = [build, "file", "apply", "t/p", "w", "--patch", "-", "--unchanged-since", base, "--json"]
    with tempfile.TemporaryFile() as patch, tempfile.TemporaryFile() as out:
        patch.write(PATCH)
        patch.seek(0)
        start = time.monotonic_ns()
        with subprocess.Popen(args, env=env, stdin=patch, stdout=out) as proc:
            try:
                _, status, usage = os.wait4(proc.pid, 0)
            except BaseException:
                proc.kill()
                raise
            elapsed = time.monotonic_ns() - start
            proc.returncode = os.waitstatus_to_exitcode(status)
            if proc.returncode:
                raise subprocess.CalledProcessError(proc.returncode, args)
        current, end_cpu, idle, peak = worker_usage(home)
        if current != pid:
            raise RuntimeError("host worker changed during the sample")
        after, statements = snapshot(home, db)
        out.seek(0)
        reply = json.load(out)
    if not reply.pop("commit") or not reply["changed_lines"]:
        raise ValueError("missing patch result")
    call("project", "export", "t/p", saved, "--branch", "w")
    files = {f.name: f.read_bytes() for f in saved.iterdir()}
    if files != {**dict.fromkeys(names, b"new\n"), "extra": b"marker\n"}:
        raise ValueError("wrong exported files")
    metrics = {
        "time_ms": elapsed / 1e6,
        "cpu_ms": (usage.ru_utime + usage.ru_stime) * 1000 + end_cpu - cpu,
        "peak_memory_mb": usage.ru_maxrss * 1024 / 1e6 + peak,
        "idle_memory_mb": idle,
        "disk_kb": (after - before) / 1000,
    }
    if PG:
        metrics["pg_statements"] = statements - calls
    return reply, metrics


@contextmanager
def sample(build, size):
    db = "guard_" + secrets.token_hex(8)
    with tempfile.TemporaryDirectory() as tmp:
        if PG:
            sql(f"CREATE DATABASE {db} TEMPLATE template0")
        try:
            yield build, size, Path(tmp), db
        finally:
            home = Path(tmp) / "home"
            if (home / "home/machine/linux-host/record.json").exists():
                subprocess.check_output(
                    [build, "machine", "stop", "linux-host"], env=dict(os.environ, LAYERFS_ROOT=str(home))
                )
            if PG:
                sql(f"DROP DATABASE {db}")


def paired(builds, size, order):
    if not PG:
        for arm in order:
            with sample(builds[arm], size) as args:
                yield arm, measure(*prepare(*args))
        return
    # Prepare two independent remote Stores together. Both finish setup
    # before either timer starts. The two measured calls always run alone.
    with ExitStack() as stack:
        args = [stack.enter_context(sample(build, size)) for build in builds]
        with ThreadPoolExecutor(max_workers=2) as pool:
            ready = [pool.submit(prepare, *values) for values in args]
        for arm in order:
            yield arm, measure(*ready[arm].result())


def run():
    _, main, change, base, head = sys.argv
    builds = [Path(main).resolve(), Path(change).resolve()]
    path = Path(__file__).with_name("result.json")
    noise = builds[0].samefile(builds[1])
    report = (
        json.loads(path.read_text()) if path.exists() and not noise else {"main": base, "change": head, "cases": {}}
    )
    cases = report["cases"].setdefault("guard_patch", {})
    if (report["main"], report["change"]) != (base, head) or STORE in cases:
        sys.exit("use matching commits and a fresh output for this Store")
    warnings = ["busy at start"] if os.getloadavg()[0] > os.cpu_count() else []
    env = {
        "os": platform.system() + " " + platform.release(),
        "cpu": f"{platform.machine()}, {os.cpu_count()} cores",
        "store": STORE,
        "warnings": warnings,
        "mount": "none",
        "cache": "own worker after setup, warm OS cache",
    }
    result = cases[STORE] = {"goal": "time_ms", "env": env}
    for name, size in SIZES.items():
        pairs = {}
        reference = None
        for order in ((0, 1), (1, 0), (0, 1)):
            pair = {}
            for arm, (reply, metrics) in paired(builds, size, order):
                pair[arm] = metrics
                if reference is not None and reply != reference:
                    sys.exit("different normalized patch replies")
                reference = reply
            for key in pair[0]:
                pairs.setdefault(key, []).append([round(pair[i][key], 3) for i in (0, 1)])
        row = {key: [median(column) for column in zip(*values)] for key, values in pairs.items()}
        counts = {"pg_statements": row.pop("pg_statements")} if PG else {}
        result[name] = dict(names=size, **row, pairs=pairs, counts=counts)
    print(STORE, "main/main" if noise else "main/change", warnings)
    print("| Names | ms | CPU ms | Peak MB | Idle MB | Added KB | SQL calls |")
    print("|---|---|---|---|---|---|---|")
    for name, size in SIZES.items():
        row = result[name]
        print(
            "|",
            size,
            "|",
            " | ".join(
                f"{a} → {b}"
                for a, b in [row[k] for k in ("time_ms", "cpu_ms", "peak_memory_mb", "idle_memory_mb", "disk_kb")]
                + [row["counts"].get("pg_statements", ["n/a", "n/a"])]
            ),
            "|",
        )
        print(f"{size} pairs: {json.dumps(row['pairs'], separators=(',', ':'))}", file=sys.stderr)
    if not noise:
        path.write_text(json.dumps(report, indent=2) + "\n")


def expired(*_):
    raise TimeoutError("guard patch benchmark")


if __name__ == "__main__":
    signal.signal(signal.SIGALRM, expired)
    signal.alarm(117)
    run()
