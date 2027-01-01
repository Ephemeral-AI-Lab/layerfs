# Full-payload copies in #502 and #510

These counts track completed calls to dynamically linked memcpy for the
exact fixture length and contents in a Linux x86-64 Docker Sandbox. The
instrumentation is for attribution only. It changes memory and timing.
Each case ran three AA pairs then AB, BA, AB. All nine A observations
agreed, as did the three B observations. Each process first made an
explicit test copy to verify interception. That copy is excluded.

| Case | Payload | Matching calls A to B | Removed at the changed sites |
| --- | --- | --- | --- |
| Guest client fixture | 1 KiB per message | 10 to 5 | 5,120 bytes over five messages |
| SQLite Write step round trip | 1 KiB and 1 MiB | 2 to 0 | twice the payload length |
| CLI sending file.write | 1 KiB, 1 MiB and 100 MiB | 5 to 4 | one payload length |
| Worker receiving file.write | 1 KiB | 13 to 11 | 2,048 bytes |
| Worker receiving file.write | 1 MiB and 100 MiB | 2 to 0 | 2,097,152 and 209,715,200 bytes |

The guest, SQLite and CLI comparisons use 32ccb90bb8e6f0 to
32dca580ab56cf. The worker comparison uses 32c0d2e0c96cc2 to
32c2d3ba1507d1. Keep these comparisons separate. result.json identifies
the source snapshots and executables and gives the count at each site
per observation. The first LayerFS frame outside layerfs-protocol is the
attribution point, including inlined frames from addr2line.

- The guest fixture sends ordinary and diagnostic events and replies,
  then a diagnostic ping reply over three loopback connections. It checks
  bytes and event counts using the real clients. The sender uses synthetic
  payloads within the ping limit. Five frame encoding copies remain in the
  test server. The five client clones no longer appear.
- The SQLite probe compares StepFrame encode and decode with the owned
  pair used for transfers. The decoded Store, offset and bytes must match.
  This isolates the codec. It excludes move orchestration, including
  extraction of a read piece in move_phases.
- The CLI and worker cases use the real loopback worker with a new home,
  SQLite Store, project and branch per sample. Each write must return a
  commit, and the exported file must have the input SHA-256. The caller
  loses the copy in data/file/write.rs. The worker loses the copies in
  admin/route/call.rs and families/args.rs. Other copies still occur.
- This probe misses inlined copies, partial or bundled copies, memmove
  and other implementations. Zero means no matching memcpy was observed.
  These figures cannot establish total memory traffic, resident memory
  savings, live buffer counts or speed. The worker trace ends before export.

## Reproduction

Use a private LayerFS Rust build Sandbox, Rust 1.85.1, Python 3.11, glibc,
GCC and binutils. Mount the four source snapshots on separate Branches as
rev-<14-character id>. Run from this directory with the helper's build
environment. The recorded run reused release dependencies in a private
target and cleaned the affected packages between revisions. The commands
below isolate targets per revision to avoid carrying stale artifacts.
Build and profile paths can affect executable hashes. Never install these
binaries or preload the tracer outside these disposable fixtures.

    set -e
    for rev in 32ccb90bb8e6f0 32dca580ab56cf 32c0d2e0c96cc2 32c2d3ba1507d1; do
        bash build.sh "$rev"
    done
    d=$CARGO_TARGET_DIR
    gcc -Wall -Wextra -Werror -O2 -fno-builtin -fPIC -shared probe.c -ldl -o "$d/probe.so"
    pair() {
        timeout 119 python3 -B count.py "$1" "$d/$2-$3" "$d/$2-$4" "$d/probe.so" "$5"
    }
    pair guest guest 32ccb90bb8e6f0 32dca580ab56cf 1024
    for size in 1024 1048576; do
        pair step step 32ccb90bb8e6f0 32dca580ab56cf "$size"
    done
    for size in 1024 1048576 104857600; do
        pair caller copy 32ccb90bb8e6f0 32dca580ab56cf "$size"
        pair worker copy 32c0d2e0c96cc2 32c2d3ba1507d1 "$size"
    done
