#!/usr/bin/env python3
"""Mini benchmark for #1956: `backup list` piece-size discovery on large buckets.

    python3 perf/layerfs-1956/backup_list.py <main's layerfs> <the change's layerfs> [<main's Commit> <the change's Commit>]

Runs a local S3 HTTP/1.1 fixture in a separate helper process (so the fixture's
memory never contaminates `layerfs`'s peak RSS) serving sorted ListObjectsV2
pages (1,000 keys/page) and HEAD replies without `x-amz-meta-layerfs-bytes`.
Measures only `layerfs backup list --bucket bench --json` in a throwaway
LayerFS home across 3 alternating pairs (small, large, opposite) and checks
byte-identical JSON output between builds. Passing the same build twice
measures noise and writes no result.json.
"""
import hashlib
import json
import os
import platform
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from statistics import median
from urllib.parse import parse_qs, urlparse

# ---- THE CASE -------------------------------------------------------------
CASE = "backup_list_pieces"
GOAL = "time_ms"
SIZES = {"small": 1000, "large": 10000, "opposite": 1}
ITEM = "copy"
ITEMS_KEY = "copies"

PAIRS = 3
LIMIT = 120
HERE = Path(__file__).resolve().parent
PAGE_SIZE = 1000
PREFIX = "pfx/"


def build_pages(size):
    """Pre-render sorted ListObjectsV2 XML pages (3 objects per copy)."""
    entries = []
    for i in range(size):
        base = f"{PREFIX}c{i:05d}/store.sqlite"
        entries.append((base, 128))
        entries.append((f"{base}.piece-000000", 1000))
        entries.append((f"{base}.piece-000001", 2000))
    pages = {}
    for start in range(0, len(entries), PAGE_SIZE):
        chunk = entries[start : start + PAGE_SIZE]
        next_start = start + PAGE_SIZE
        truncated = next_start < len(entries)
        parts = [
            '<?xml version="1.0" encoding="UTF-8"?>',
            "<ListBucketResult>",
            f"<IsTruncated>{'true' if truncated else 'false'}</IsTruncated>",
        ]
        if truncated:
            parts.append(f"<NextContinuationToken>p{next_start}</NextContinuationToken>")
        for key, nbytes in chunk:
            parts.append(
                f"<Contents><Key>{key}</Key><Size>{nbytes}</Size>"
                "<LastModified>2026-12-01T00:00:00.000Z</LastModified></Contents>"
            )
        parts.append("</ListBucketResult>")
        token = "" if start == 0 else f"p{start}"
        pages[token] = "".join(parts).encode("utf-8")
    return pages


def serve_fixture_forever(size):
    """Run the S3 fixture in a separate process and print its listening port."""
    pages = build_pages(size)
    lock = threading.Lock()
    state = {"list": 0, "head": 0}

    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, _format, *_args):
            pass

        def do_GET(self):
            if self.path == "/__reset":
                with lock:
                    state["list"] = 0
                    state["head"] = 0
                self.send_response(200)
                self.send_header("Content-Length", "2")
                self.end_headers()
                self.wfile.write(b"ok")
                return
            if self.path == "/__counts":
                with lock:
                    body = json.dumps(
                        {
                            "s3_list_requests": state["list"],
                            "s3_head_requests": state["head"],
                            "s3_total_requests": state["list"] + state["head"],
                        }
                    ).encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)
                return
            parsed = urlparse(self.path)
            qs = parse_qs(parsed.query)
            token = qs.get("continuation-token", [""])[0]
            body = pages.get(token)
            with lock:
                state["list"] += 1
            if body is None:
                self.send_response(404)
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
            self.send_response(200)
            self.send_header("Content-Type", "application/xml")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def do_HEAD(self):
            with lock:
                state["head"] += 1
            self.send_response(200)
            self.send_header("Content-Length", "128")
            self.send_header("Last-Modified", "Tue, 01 Dec 2026 00:00:00 GMT")
            self.end_headers()

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    print(server.server_address[1], flush=True)
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass


class FixtureProcess:
    """Manages an isolated S3 fixture subprocess."""

    def __init__(self, size):
        self.proc = subprocess.Popen(
            [sys.executable, str(Path(__file__).resolve()), "--serve-fixture", str(size)],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        line = self.proc.stdout.readline().strip()
        if not line.isdigit():
            err = self.proc.stderr.read()
            self.proc.kill()
            raise RuntimeError(f"fixture failed to start: {line!r} {err}")
        self.port = int(line)

    def reset_counts(self):
        with urllib.request.urlopen(f"http://127.0.0.1:{self.port}/__reset", timeout=5) as r:
            r.read()

    def counts(self):
        with urllib.request.urlopen(f"http://127.0.0.1:{self.port}/__counts", timeout=5) as r:
            return json.loads(r.read().decode("utf-8"))

    def close(self):
        self.proc.terminate()
        try:
            self.proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            self.proc.kill()
            self.proc.wait(timeout=5)


def run_timed(cmd, env):
    """Run one CLI command with a timeout and return (stdout, wall_ms, cpu_ms, peak_mb).

    Peak RSS is read from `/proc/<pid>/status` (`VmHWM`) after exec on Linux so
    the Python parent's fork RSS never masks `layerfs`'s own peak memory.
    """
    t0 = time.perf_counter()
    proc = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=env)
    stdout_chunks = []
    stderr_chunks = []
    peak_kib = [0]
    done = threading.Event()

    def drain(stream, target):
        target.append(stream.read())

    def sample_vmhwm():
        status_path = Path(f"/proc/{proc.pid}/status")
        cmdline_path = Path(f"/proc/{proc.pid}/cmdline")
        while not done.is_set():
            try:
                if "layerfs" in cmdline_path.read_text():
                    m = re.search(r"VmHWM:\s+(\d+)\s+kB", status_path.read_text())
                    if m:
                        val = int(m.group(1))
                        if val > peak_kib[0]:
                            peak_kib[0] = val
            except OSError:
                break
            time.sleep(0.001)

    t_out = threading.Thread(target=drain, args=(proc.stdout, stdout_chunks))
    t_err = threading.Thread(target=drain, args=(proc.stderr, stderr_chunks))
    t_mem = threading.Thread(target=sample_vmhwm) if sys.platform.startswith("linux") else None
    t_out.start()
    t_err.start()
    if t_mem:
        t_mem.start()

    deadline = time.monotonic() + LIMIT
    rusage = None
    status = None
    while True:
        pid, st, ru = os.wait4(proc.pid, os.WNOHANG)
        if pid != 0:
            status, rusage = st, ru
            break
        if time.monotonic() > deadline:
            proc.kill()
            _, st, ru = os.wait4(proc.pid, 0)
            done.set()
            raise TimeoutError(f"command {cmd} exceeded {LIMIT}s limit")
        time.sleep(0.002)

    wall_ms = (time.perf_counter() - t0) * 1000.0
    done.set()
    t_out.join()
    t_err.join()
    if t_mem:
        t_mem.join()
    proc.stdout.close()
    proc.stderr.close()
    code = os.waitstatus_to_exitcode(status)
    out = b"".join(stdout_chunks).decode("utf-8")
    err = b"".join(stderr_chunks).decode("utf-8")
    if code != 0:
        raise RuntimeError(f"command {cmd} failed ({code}): {err}\n{out}")
    cpu_ms = (rusage.ru_utime + rusage.ru_stime) * 1000.0
    if peak_kib[0] > 0:
        peak_mb = peak_kib[0] / 1e3
    else:
        peak_mb = rusage.ru_maxrss / (1e6 if sys.platform == "darwin" else 1e3)
    return out, wall_ms, cpu_ms, peak_mb


def measure(build, fixture, size):
    root = Path(tempfile.mkdtemp(prefix="lfs-bench-1956-", dir="/tmp")).resolve()
    home = root / "home"
    home.mkdir()
    env = {
        **os.environ,
        "LAYERFS_ROOT": str(home),
        "LAYERFS_CALLER": "user_bench",
        "LAYERFS_LOGS": "0",
    }
    try:
        subprocess.run([str(build), "home", "init"], check=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=env, timeout=LIMIT)
        subprocess.run(
            [
                str(build),
                "backup",
                "connect",
                "bench",
                f"http://127.0.0.1:{fixture.port}/bucket/pfx",
                "--access-key",
                "AKIAEXAMPLE",
                "--key-stdin",
            ],
            input="secret-key\n",
            text=True,
            check=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            env=env,
            timeout=LIMIT,
        )
        fixture.reset_counts()
        out, wall_ms, cpu_ms, peak_mb = run_timed(
            [str(build), "backup", "list", "--bucket", "bench", "--json"],
            env=env,
        )
        counts = fixture.counts()
        parsed = json.loads(out)
        items = parsed.get("items", [])
        if len(items) != size:
            raise RuntimeError(f"expected {size} copies, got {len(items)}")
        if any(item.get("size") != 3000 for item in items):
            bad = next(item for item in items if item.get("size") != 3000)
            raise RuntimeError(f"unexpected pieced byte count: {bad}")
        canonical = json.dumps(parsed, sort_keys=True, separators=(",", ":")).encode("utf-8")
        return {
            "same": hashlib.sha256(canonical).hexdigest(),
            "time_ms": wall_ms,
            "cpu_ms": cpu_ms,
            "peak_memory_mb": peak_mb,
            "idle_memory_mb": 0.0,
            "disk_kb": 0.0,
            "counts": counts,
        }
    finally:
        shutil.rmtree(root, ignore_errors=True)


def cell(key, main_val, change_val):
    percent = f" ({(change_val - main_val) / main_val * 100:+.0f}%)" if main_val else ""
    text = f"{main_val:,.1f} → {change_val:,.1f}{percent}"
    return f"**{text}**" if key == GOAL else text


def table(head, rows):
    print("| " + " | ".join(head) + " |\n| --- |" + " ---: |" * (len(head) - 1))
    for row in rows:
        print("| " + " | ".join(row) + " |")
    print()


def main(words):
    if len(words) == 2 and words[0] == "--serve-fixture":
        serve_fixture_forever(int(words[1]))
        return
    if len(words) not in (2, 4):
        sys.exit(__doc__)
    builds = [Path(b).resolve() for b in words[:2]]
    busy = os.getloadavg()[0] > (os.cpu_count() or 1) / 2
    result, began = {}, time.monotonic()
    for name, size in SIZES.items():
        fixture = FixtureProcess(size)
        try:
            runs = [[], []]
            for pair in range(PAIRS):
                for arm in (0, 1) if pair % 2 == 0 else (1, 0):
                    if time.monotonic() - began > LIMIT:
                        sys.exit(f"stopped: over {LIMIT} seconds; make SIZES smaller")
                    runs[arm].append(measure(builds[arm], fixture, size))
                    if runs[arm][-1]["same"] != runs[0][0]["same"]:
                        sys.exit(f"stopped: {name} gives different results; a speedup must not change them")
            numbers = [k for k in runs[0][0] if k not in ("counts", "same")]
            pairs = {k: [[round(a[k], 1) + 0.0, round(b[k], 1) + 0.0] for a, b in zip(*runs)] for k in numbers}
            first = [arm[0]["counts"] for arm in runs]
            result[name] = {
                ITEMS_KEY: size,
                **{k: [round(median(p[arm] for p in pairs[k]), 1) for arm in (0, 1)] for k in numbers},
                "pairs": pairs,
                "counts": {k: [c.get(k) for c in first] for k in {**first[0], **first[1]}},
            }
        finally:
            fixture.close()

    names = {
        "time_ms": "Time, ms",
        "cpu_ms": "CPU, ms",
        "peak_memory_mb": "Peak memory, MB",
        "idle_memory_mb": "Idle memory, MB",
        "disk_kb": "Disk added, KB",
    }
    order = ["large", "small", "opposite"]
    table(
        [CASE] + [names[k] for k in numbers],
        [[f"{name}: {SIZES[name]:,}"] + [cell(k, *result[name][k]) for k in numbers] for name in order],
    )
    kept = [k for k in result["large"]["counts"] if any(any(r["counts"].get(k) or [0]) for r in result.values())]
    table(
        ["Count", "Small", "Large", f"For each {ITEM}"],
        [
            [k]
            + [f"{a:,} → {b:,}" for a, b in (result["small"]["counts"][k], result["large"]["counts"][k])]
            + [" → ".join(f"{n / SIZES['large']:.4f}" for n in result["large"]["counts"][k])]
            for k in kept
        ],
    )
    print(f"Same results on both builds. Took {time.monotonic() - began:.1f} s.")
    if busy:
        print("The machine was busy: say so in the pull request.")
    if builds[0] == builds[1]:
        print("The same build twice: these differences are noise. result.json is not written.")
        return

    path = HERE / "result.json"
    whole = json.loads(path.read_text()) if path.exists() else {"cases": {}}
    versions = [
        json.loads(subprocess.check_output([str(b), "--version", "--json"], text=True))["commit"]
        for b in builds
    ]
    whole["main"], whole["change"] = words[2:] or versions
    whole["cases"].setdefault(CASE, {})["no_mount"] = {
        "goal": GOAL,
        "env": {
            "os": platform.platform(terse=True),
            "cpu": f"{platform.machine()}, {os.cpu_count()} cores",
            "store": "none (isolated local HTTP S3 fixture process; SQLite Normal unused)",
            "cache_state": "cold CLI process per run; warm in-process HTTP fixture in separate process",
            "warnings": ["the machine was busy"] if busy else [],
        },
        **result,
    }
    path.write_text(json.dumps(whole, indent=2) + "\n")


if __name__ == "__main__":
    main(sys.argv[1:])
