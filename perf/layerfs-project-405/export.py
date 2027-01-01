#!/usr/bin/env python3
"""`project export` from a PostgreSQL Store that is 10 ms away.

    python3 perf/layerfs-project-405/export.py <main's layerfs> <the change's layerfs> [<main's Commit> <the change's Commit>]

On Linux with Docker, with two release builds and no mount. It starts its own
PostgreSQL container and puts a relay before it that holds back each answer for
10 ms and counts the round trips. Both builds export the same Commits; the
folders, contents, modes and file times must be the same. It uses a throwaway
home on TMPDIR, prints a table and writes result.json next to itself. With the
same build twice it shows the noise and writes nothing.

An export from PostgreSQL runs in the calling process, so CPU and memory are
that process's own. It ends with the call: no idle memory is left to measure.
"""
import asyncio, hashlib, json, multiprocessing, os, platform, secrets, shutil, socket, subprocess, sys, tempfile, time
from pathlib import Path
from statistics import median

DELAY = 0.010  # seconds
# name: files, bytes of each
SIZES = {"large": (500, 2_000), "small": (50, 2_000), "opposite": (6, 5 << 20), "medium_files": (150, 120_000)}
PAIRS = 3
LIMIT = 120  # seconds for the whole script
IMAGE = os.environ.get("PG_IMAGE", "postgres:17-bookworm")
HERE = Path(__file__).resolve().parent


def output(*command, **options):
    return subprocess.run(command, check=True, text=True, stdout=subprocess.PIPE, timeout=LIMIT, **options).stdout


def relay(listener, port, delay, trips, sent):
    """A client message after a server message on one connection is a new round trip."""

    async def serve(reader, writer):
        from_pg, to_pg = await asyncio.open_connection("127.0.0.1", port)
        clock, answers, answered = asyncio.get_running_loop().time, asyncio.Queue(), True

        async def ask():
            nonlocal answered
            while data := await reader.read(1 << 18):
                trips.value, answered = trips.value + answered, False
                to_pg.write(data)
                await to_pg.drain()
            to_pg.close()

        async def answer():
            nonlocal answered
            while data := await from_pg.read(1 << 18):
                answered, sent.value = True, sent.value + len(data)
                await answers.put((clock() + delay.value, data))
            await answers.put((0, b""))

        async def forward():
            while (due := await answers.get())[1]:
                await asyncio.sleep(max(0, due[0] - clock()))
                writer.write(due[1])
                await writer.drain()
            writer.close()

        await asyncio.gather(ask(), answer(), forward(), return_exceptions=True)

    async def forever():
        await (await asyncio.start_server(serve, sock=listener)).serve_forever()

    asyncio.run(forever())


def setup(data, files, size):
    """The same bytes every time; no two files alike."""
    for i in range(files):
        folder = data / f"d{i // 25}"
        folder.mkdir(parents=True, exist_ok=True)
        (folder / f"f{i}").write_bytes(hashlib.shake_256(f"{size} {i}".encode()).digest(size))


def exported(folder):
    tree = hashlib.sha256()
    for path in sorted(folder.rglob("*")):
        kept, content = path.lstat(), path.read_bytes() if path.is_file() else b""
        tree.update(repr((str(path.relative_to(folder)), kept.st_mode, kept.st_mtime_ns, len(content))).encode() + content)
    return tree.hexdigest()


def measure(build, environment, project, out, database_size, trips, sent):
    before, disk = (trips.value, sent.value), database_size()
    started = time.perf_counter()
    call = subprocess.Popen([build, "project", "export", project, out], env=environment, stdout=subprocess.DEVNULL)
    peak = 0
    while not (ended := os.wait4(call.pid, os.WNOHANG))[0]:
        for line in Path(f"/proc/{call.pid}/status").read_text().splitlines():
            if line.startswith("VmHWM:"):  # ru_maxrss would count this script's own memory
                peak = max(peak, int(line.split()[1]))
        time.sleep(0.002)
    took, call.returncode = (time.perf_counter() - started) * 1000, os.waitstatus_to_exitcode(ended[1])
    if call.returncode:
        sys.exit(f"stopped: {build} answered {call.returncode} for {project}")
    time.sleep(0.05)  # the relay's last count
    answer = exported(out)
    shutil.rmtree(out)
    return {
        "same": answer,
        "time_ms": took,
        "cpu_ms": (ended[2].ru_utime + ended[2].ru_stime) * 1000,
        "peak_memory_mb": peak / 1e3,
        "idle_memory_mb": 0.0,
        "disk_kb": (database_size() - disk) / 1e3,
        "counts": {"pg_round_trips": trips.value - before[0], "pg_kb": round((sent.value - before[1]) / 1e3)},
    }


def run(builds, root, container):
    password = secrets.token_hex(16)
    output("docker", "run", "-d", "--rm", "--name", container, "-e", "POSTGRES_PASSWORD", "-p", "127.0.0.1::5432", IMAGE,
           env={**os.environ, "POSTGRES_PASSWORD": password})
    port = int(output("docker", "port", container, "5432").split(":")[-1])
    while subprocess.run(["docker", "exec", container, "pg_isready", "-qh", "127.0.0.1"]).returncode:
        time.sleep(0.2)
    output("docker", "exec", container, "createdb", "-U", "postgres", "bench")

    def database_size():
        return int(output("docker", "exec", container, "psql", "-U", "postgres", "-Atc", "SELECT pg_database_size('bench')"))

    fork = multiprocessing.get_context("fork")
    delay, trips, sent = fork.Value("d", 0.0), fork.Value("q", 0), fork.Value("q", 0)
    listener = socket.create_server(("127.0.0.1", 0))
    before_it = fork.Process(target=relay, args=(listener, port, delay, trips, sent), daemon=True)
    before_it.start()
    address = f"postgresql://127.0.0.1:{listener.getsockname()[1]}/bench?sslmode=disable"
    environments = []
    for arm, build in enumerate(builds):  # one Store; a home for each build, which learns the projects when it connects
        environments.append({**os.environ, "LAYERFS_ROOT": str(root / f"home{arm}"), "LAYERFS_CALLER": "user_bench"})
        output(build, "store", "connect", "s", address, "--user", "postgres", "--password-stdin", env=environments[arm], input=password)
        for name, (files, size) in SIZES.items() if arm == 0 else ():
            setup(root / name, files, size)
            output(build, "project", "init", f"s/{name}", str(root / name), env=environments[0])
    delay.value = DELAY

    result = {}
    for name, (files, size) in SIZES.items():
        runs = [[], []]
        for pair in range(PAIRS):
            for arm in (0, 1) if pair % 2 == 0 else (1, 0):  # take turns going first
                runs[arm].append(measure(builds[arm], environments[arm], f"s/{name}", root / "out", database_size, trips, sent))
                if runs[arm][-1]["same"] != runs[0][0]["same"]:
                    sys.exit(f"stopped: {name} gives different results; a speedup must not change them")
        numbers = [key for key in runs[0][0] if key not in ("counts", "same")]
        pairs = {key: [[round(a[key], 1), round(b[key], 1)] for a, b in zip(*runs)] for key in numbers}
        result[name] = {
            "files": files, "file_bytes": size,
            **{key: [median(pair[arm] for pair in pairs[key]) for arm in (0, 1)] for key in numbers},
            "pairs": pairs,
            "counts": {key: [arm[0]["counts"][key] for arm in runs] for key in runs[0][0]["counts"]},
        }
    before_it.terminate()
    return result


def show(result):
    names = {"time_ms": "Time, ms", "cpu_ms": "CPU, ms", "peak_memory_mb": "Peak memory, MB",
             "idle_memory_mb": "Idle memory, MB", "disk_kb": "Disk added, KB"}
    print("| export | " + " | ".join(names.values()) + " |\n| --- |" + " ---: |" * len(names))
    for name, row in result.items():
        cells = []
        for key in names:
            main, change = row[key]
            text = f"{main:,} → {change:,}" + (f" ({(change - main) / main * 100:+.0f}%)" if main else "")
            cells.append(f"**{text}**" if key == "time_ms" else text)
        print(f"| {name}: {row['files']:,} of {row['file_bytes']:,} bytes | " + " | ".join(cells) + " |")
    print("\n| Count | " + " | ".join(result) + " | For each file, large |\n| --- |" + " ---: |" * (len(result) + 1))
    for key in result["large"]["counts"]:
        cells = ["{:,} → {:,}".format(*row["counts"][key]) for row in result.values()]
        cells.append(" → ".join(f"{n / result['large']['files']:.2f}" for n in result["large"]["counts"][key]))
        print(f"| {key} | " + " | ".join(cells) + " |")


def main(words):
    if len(words) not in (2, 4) or sys.platform != "linux":
        sys.exit(__doc__)
    builds, busy, began = [str(Path(build).resolve()) for build in words[:2]], os.getloadavg()[0] > os.cpu_count() / 2, time.monotonic()
    root, container = Path(tempfile.mkdtemp(prefix="lfs-bench-")).resolve(), f"lfs-bench-405-{os.getpid()}"
    try:
        result = run(builds, root, container)
    finally:
        subprocess.run(["docker", "rm", "-fv", container], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        shutil.rmtree(root)
    show(result)
    took = time.monotonic() - began
    print(f"\nSame results on both builds. Took {took:.0f} s." + (" The machine was busy." if busy else ""))
    if took > LIMIT:
        sys.exit(f"over {LIMIT} seconds: make SIZES smaller")
    if builds[0] == builds[1]:
        print("The same build twice: these differences are noise. result.json is not written.")
        return
    version = [json.loads(output(build, "--version", "--json"))["commit"] for build in builds]
    commits = words[2:] or version
    whole = {"main": commits[0], "change": commits[1], "cases": {"export": {"none": {
        "goal": "time_ms",
        "env": {"os": platform.platform(terse=True), "cpu": f"{platform.machine()}, {os.cpu_count()} cores", "store": "postgresql",
                "image": IMAGE, "delay_ms": DELAY * 1000, "warnings": ["the machine was busy"] if busy else []},
        **result,
    }}}}
    (HERE / "result.json").write_text(json.dumps(whole, indent=2) + "\n")


if __name__ == "__main__":
    main(sys.argv[1:])
