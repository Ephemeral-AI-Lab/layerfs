#!/usr/bin/env python3
"""PostgreSQL compaction gate for layerfs-project#506 (Linux, no mount).

Use only a disposable PostgreSQL 18 server with pg_stat_statements loaded
and installed in postgres, work_mem=1MB, logging_collector=on, UTC,
log_line_prefix='%m|%p|%d|', log_rotation_size=50MB and log_parameter_max_length=0. Set PGHOST,
PGPORT, PGUSER and PGPASSWORD for it. Requires libpq and two release CLIs.

    python3 compact.py setup MAIN
    # Add 10ms egress delay on the disposable server before both comparisons.
    for n in 1 2 3; do python3 compact.py MAIN MAIN BASE_ID BASE_ID "$n" || exit; done
    for n in 1 2 3; do python3 compact.py MAIN CHANGE BASE_ID CHANGE_ID "$n" || exit; done

Prepare the immutable 5 GB input once, outside the timed script. Each arm
gets a new database from it, on the same RAM disk, and a new LayerFS home.
Run each pair separately (120 s limit), in order, in a fresh working
directory for each comparison. Keep result.json from the change. Discard
the server afterwards. The script never opens an existing sample.
"""
import ctypes as c
import json
import os
import platform
import random
import resource
import signal
import subprocess
import sys
import tempfile
import time
from contextlib import contextmanager
from datetime import datetime
from pathlib import Path
from statistics import median

SEED = "compact506_seed"
PG = c.CDLL("libpq.so.5")
PG.PQconnectdb.restype = PG.PQexec.restype = c.c_void_p
PG.PQgetvalue.restype = PG.PQerrorMessage.restype = c.c_char_p


def sql(query, db="postgres"):
    """Read one scalar. The timed step calls the product, never libpq."""
    conn = c.c_void_p(PG.PQconnectdb(f"dbname={db}".encode()))
    result = c.c_void_p(PG.PQexec(conn, query.encode()))
    try:
        if not result or PG.PQresultStatus(result) not in (1, 2):
            raise RuntimeError(PG.PQerrorMessage(conn).decode())
        if PG.PQntuples(result):
            return PG.PQgetvalue(result, 0, 0).decode()
    finally:
        PG.PQclear(result)
        PG.PQfinish(conn)


@contextmanager
def home(binary, db, deadline=None):
    with tempfile.TemporaryDirectory() as root:
        env = dict(os.environ, LAYERFS_ROOT=root, LAYERFS_CALLER="user_bench506")
        url = f"postgresql://{env['PGHOST']}:{env['PGPORT']}/{db}"

        def call(*args, stdin=""):
            # check_output kills and reaps a timed-out CLI before the home
            # and the sample database are removed.
            remaining = 120 if deadline is None else deadline - time.monotonic()
            if remaining <= 0:
                raise TimeoutError("Compaction pair ran out of time")
            return subprocess.check_output(
                [binary, *args], text=True, input=stdin, env=env, timeout=remaining
            )

        call("home", "init")
        call("store", "connect", "t", url, "--user", env["PGUSER"], "--password-stdin",
             stdin=env["PGPASSWORD"] + "\n")
        yield call


def setup(binary):
    sql(f"CREATE DATABASE {SEED}")
    rng = random.Random(506)
    with home(binary, SEED) as call:
        for name, files in [("live", 445), ("obsolete", 55)]:
            with tempfile.TemporaryDirectory() as root:
                for i in range(files):
                    (Path(root) / str(i)).write_bytes(rng.randbytes(10_000_000))
                print(call("project", "init", f"t/{name}", root), flush=True)
        call("project", "delete", "t/obsolete")
    sql(f"ALTER DATABASE {SEED} ALLOW_CONNECTIONS false")


def switch_ms(db):
    """From acquisition of the lane through swap commit, server log timestamps at 1 ms."""
    lines = sql("SELECT pg_read_file(pg_current_logfile())").splitlines()
    start = None
    swapped = False
    for line in lines:
        if f"|{db}|" not in line:
            continue
        timestamp, pid, _, query = line.split("|", 3)
        if "statement: SET LOCAL lock_timeout" in query and "FROM store_lane" in query:
            start = datetime.fromisoformat(timestamp[:-4])
            owner = pid
        if start and owner == pid:
            if "execute " in query and "SET phase='swap'" in query:
                swapped = True
            if swapped and "statement: SELECT 1; COMMIT" in query:
                return round((datetime.fromisoformat(timestamp[:-4]) - start).total_seconds() * 1000)
    raise RuntimeError("No swap commit in database log")


def counters(db):
    return json.loads(sql(f"""
        SELECT json_build_array(temp_bytes, pg_database_size(datname),
          (SELECT coalesce(sum(calls),0) FROM pg_stat_statements WHERE dbid=datid AND toplevel),
          (SELECT coalesce(sum(calls),0) FROM pg_stat_statements WHERE dbid=datid AND toplevel
             AND query ILIKE 'DELETE FROM lfs_gc%'),
          (SELECT coalesce(sum(calls),0) FROM pg_stat_statements WHERE dbid=datid AND toplevel
             AND query ILIKE '%count(DISTINCT object_id)%'))
        FROM pg_stat_database WHERE datname='{db}'"""))


def measure(binary, deadline):
    db = "c506_" + os.urandom(6).hex()
    sql(f"CREATE DATABASE {db} TEMPLATE {SEED} STRATEGY FILE_COPY")
    try:
        sql(f"ALTER DATABASE {db} SET log_min_duration_statement=0")
        with home(binary, db, deadline) as call:
            before = counters(db)
            usage = resource.getrusage(resource.RUSAGE_CHILDREN)
            start = time.perf_counter()
            answer = call("store", "compact", "t", "--detail", "--json")
            elapsed = (time.perf_counter() - start) * 1000
            after = resource.getrusage(resource.RUSAGE_CHILDREN)
            temp, disk, count, deletes, scans = [a - b for a, b in zip(counters(db), before)]
            report = json.loads(answer)
            if report["outcome"] != "compacted":
                raise RuntimeError(report)
            # WAL position and physical file sizes vary. Compare the rest of
            # the receipt and the ordered set of live object ids and lengths.
            for field in ("peak_temp_bytes", "freed_bytes"):
                report.pop(field)
            live = sql("""SELECT md5(string_agg(object_id::text || ':' || canonical_length::text,
                          ',' ORDER BY object_id)) FROM layerfs.object_location""", db)
            return [report, live], dict(
                time_ms=round(elapsed, 2), switch_ms=switch_ms(db),
                temp_bytes=temp, pg_statements=count, batch_deletes=deletes, full_counts=scans,
                cpu_ms=round((after.ru_utime + after.ru_stime - usage.ru_utime - usage.ru_stime) * 1000, 2),
                disk_kb=round(disk / 1000, 2),
            )
    finally:
        sql(f"DROP DATABASE {db} WITH (FORCE)")


def pair(left, right, reverse):
    # libpq can block in C, including in cleanup. Keep a hard outer
    # deadline and give the CLI five seconds less so subprocess can kill
    # and reap it first. Discard the disposable server on an alarm.
    signal.alarm(120)
    deadline = time.monotonic() + 115
    samples = {}
    for arm in ((1, 0) if reverse else (0, 1)):
        samples[arm] = measure((left, right)[arm], deadline)
        if time.monotonic() > deadline:
            raise TimeoutError("Compaction pair ran out of time")
        print(arm, samples[arm][1], flush=True)
    if samples[0][0] != samples[1][0]:
        raise RuntimeError("Compaction answers differ")
    return samples[0][0], [samples[i][1] for i in range(2)]


def compare(left, right, base, change, number):
    n = int(number)
    if n not in (1, 2, 3):
        sys.exit("Expected pair 1, 2 or 3")
    records = [json.loads(Path(f"pair{i}.json").read_text()) for i in range(1, n)]
    if any(record["heads"] != [base, change] for record in records) or Path(f"pair{n}.json").exists():
        sys.exit("Use a fresh working directory for each comparison")
    answer, samples = pair(left, right, n == 2)
    if any(record["answer"] != answer for record in records):
        raise RuntimeError("Compaction answers differ across pairs")
    record = dict(heads=[base, change], answer=answer, samples=samples)
    with open(f"pair{n}.json", "x") as f:
        json.dump(record, f)
    if n != 3:
        return
    all_samples = [row["samples"] for row in [*records, record]]
    pairs = {k: [[a[k], b[k]] for a, b in all_samples] for k in samples[0]}
    medians = {k: list(map(median, zip(*v))) for k, v in pairs.items()}
    print("Metric | Main | Change")
    for key, (a, b) in medians.items():
        print(key, a, b, sep=" | ")
    large = dict(input_bytes=5_000_000_000, **medians, pairs=pairs)
    env = dict(os=platform.system(), cpu=f"{platform.machine()}, {os.cpu_count()} CPUs",
               store="PostgreSQL " + sql("SHOW server_version"), cache="fresh template copy on tmpfs",
               warnings=["Round trips and memory not measured", "Shared host"])
    case = dict(goal="time_ms", env=env, large=large)
    result = dict(main=base, change=change, cases={"compact": {"none": case}})
    if base != change:
        with open("result.json", "x") as f:
            json.dump(result, f, indent=2)
            f.write("\n")


if __name__ == "__main__":
    for key in ("PGHOST", "PGPORT", "PGUSER", "PGPASSWORD"):
        if not os.environ.get(key):
            sys.exit(f"Set {key} for a disposable server")
    if sys.argv[1] == "setup":
        setup(sys.argv[2])
    else:
        try:
            compare(*sys.argv[1:])
        finally:
            signal.alarm(0)
