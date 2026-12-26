"""Measure only the current user's declared SMB fixture, no file contents."""

import ctypes as c
import mmap
import os
import re
import sys
from pathlib import Path


def allocated(path):
    return path.stat().st_blocks * 512


def pages(db):
    size = db.stat().st_size
    assert size > 0
    lib = c.CDLL(None, use_errno=True)
    lib.mincore.argtypes = (c.c_void_p, c.c_size_t, c.c_void_p)
    n = (size + mmap.PAGESIZE - 1) // mmap.PAGESIZE
    vec = (c.c_ubyte * n)()
    with db.open("rb") as f:
        os.posix_fadvise(f.fileno(), 0, 0, os.POSIX_FADV_DONTNEED)
        with mmap.mmap(f.fileno(), 0, access=mmap.ACCESS_COPY) as mm:
            assert lib.mincore(c.addressof(c.c_char.from_buffer(mm)), size, vec) == 0
    count = sum(i & 1 for i in vec)
    print("MINCORE", db.name, n, count)
    assert count == 0


mode, key = sys.argv[1:3]
if mode not in ("cold", "ready", "active", "after") or not re.fullmatch("[0-9a-f]{32}", key):
    raise SystemExit("expected cold|ready|active|after KEY")
root = Path.home() / (".layerfs-smb-" + key)
if os.getuid() == 0 or root.resolve() != root or root.stat().st_uid != os.getuid() or root.stat().st_mode & 0o077:
    raise SystemExit("expected the private fixture directory")
home = root / "home"
data = home / "home" / "store" / "smb"
runs = home / "home" / "machine" / "linux-host" / "run"
if data.resolve() != data or runs.resolve() != runs:
    raise SystemExit("fixture paths must be local")
if mode == "cold":
    assert not runs.exists()
    assert not list(home.rglob("*.sock"))
    assert not (data / "store.sqlite-wal").exists()
    pages(data / "store.sqlite")
if mode == "ready":
    assert not runs.exists()
    assert (home / "home" / "machine" / "linux-host" / "worker.sock").is_socket()
    assert not (data / "store.sqlite-wal").exists()
    pages(data / "store.sqlite")
if mode == "active":
    ids = list(runs.glob("*/daemon/smb/daemon.process"))
    assert len(ids) == 1
    pid, stamp, _ = ids[0].read_text().split()
    process = Path("/proc") / str(int(pid))
    info = (process / "stat").read_text().split()
    assert info[1] == "(layerfs-daemon)" and info[21] == stamp and process.stat().st_uid == os.getuid()
    status = (process / "status").read_text()
    print("DAEMON", *[int(re.search(name + r":\s+(\d+) kB", status)[1]) * 1024 for name in ("VmRSS", "VmHWM")])
    dbdir = ids[0].parent / "overlay"
    template = dbdir / "template.sqlite"
    dbs = [p for p in dbdir.rglob("*") if p.is_file() and p != template]
    assert len(dbs) == 1 and dbs[0].suffix == ".sqlite"
    print("OVERLAY", allocated(dbs[0]), "TEMPLATE", allocated(template))
files = sorted(data.glob("store.sqlite*"))
assert files
print("DATABASE", sum(allocated(p) for p in files), [(p.name, p.stat().st_size) for p in files])
