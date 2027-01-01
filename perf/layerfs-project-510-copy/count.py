"""Observe whole-payload memcpy calls in a loopback guest worker on Linux."""
import collections
import hashlib
import json
import os
from pathlib import Path
import random
import subprocess
import sys
import tempfile

sys.path.insert(0, str(Path(__file__).resolve().parent.parent / "layerfs-project-510"))
from calls import call, guest


def sample(exe, library, size, mode):
    with tempfile.TemporaryDirectory(dir=Path.home()) as home:
        root = Path(home)
        env = dict(os.environ, LAYERFS_ROOT=home, TMPDIR=home, LAYERFS_CALLER="codex_510copy")
        seed = root / "seed"
        seed.mkdir()
        source = root / "input"
        rng = random.Random(510)
        with source.open("wb") as out:
            for i in range(0, size, 1 << 20):
                out.write(rng.randbytes(min(size - i, 1 << 20)))
        trace = root / "trace"
        trace.touch()
        worker = dict(env, LD_PRELOAD=str(library), COPY_INPUT=str(source), COPY_LOG=str(trace))
        if mode in ("guest", "step"):
            subprocess.run([exe], check=True, env=worker, timeout=15)
            return records(trace, size)
        call(exe, env, "home", "init")
        with guest(exe, worker if mode == "worker" else env, root):
            call(exe, env, "store", "create", "s", "--machine", "docker")
            call(exe, env, "project", "init", "s/p", seed)
            call(exe, env, "branch", "fork", "s/p", "work", "main")
            if mode == "worker":
                assert trace.read_text().splitlines() == [str(size)]
            reply = call(exe, worker if mode == "caller" else env, "file", "write", "s/p", "work", "/item", "--create",
                         "--from", source, "--json")
            assert json.loads(reply)["commit"]
            hits = records(trace, size)
            out = root / "out"
            call(exe, env, "project", "export", "s/p", out, "--branch", "work")
            with source.open("rb") as actual, (out / "item").open("rb") as saved:
                assert hashlib.file_digest(actual, "sha256").digest() == hashlib.file_digest(saved, "sha256").digest()
        return hits


def records(trace, size):
    control, *lines = trace.read_text().splitlines()
    assert control == str(size)
    hits = []
    for line in lines:
        n, *frames = line.split()
        assert int(n) == size
        hits.append(frames)
    return hits


def symbolize(exe, hits):
    addresses = sorted({pc for stack in hits for pc in stack})
    if not addresses:
        return {}
    output = subprocess.check_output(["addr2line", "-a", "-C", "-f", "-i", "-e", exe, *addresses], text=True)
    frames = {}
    for line in output.splitlines():
        if line.startswith("0x"):
            key = format(int(line, 16), "x")
            frames[key] = []
        else:
            frames[key].append(line)
    return frames


def sites(frames, hits):
    count = collections.Counter()
    for hit in hits:
        paths = [line.split("/crates/")[1] for pc in hit for line in frames[pc]
                 if "/crates/layerfs-" in line]
        leaf = next((path for path in paths if not path.startswith("layerfs-protocol/")), "other")
        count[leaf] += 1
    return dict(sorted(count.items()))


def measure(mode, left, right, library, size):
    assert mode in ("guest", "step", "worker", "caller")
    binaries = [Path(path).resolve() for path in (left, right)]
    observed = []
    for order in [(0, 0)] * 3 + [(0, 1), (1, 0), (0, 1)]:
        for side in order:
            observed.append((side, sample(binaries[side], Path(library).resolve(), size, mode)))
    result = dict(mode=mode, size=size)
    for side, exe in enumerate(binaries):
        stacks = [hits for i, hits in observed if i == side]
        frames = symbolize(exe, [trace for group in stacks for trace in group])
        rows = [sites(frames, hits) for hits in stacks]
        assert all(row == rows[0] for row in rows), rows
        with exe.open("rb") as stream:
            digest = hashlib.file_digest(stream, "sha256").hexdigest()
        result["AB"[side]] = dict(executable=exe.name, sha256=digest, repetitions=len(rows), sites=rows[0])
    return result


if __name__ == "__main__":
    print(json.dumps(measure(*sys.argv[1:5], int(sys.argv[5]))))
