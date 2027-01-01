# Issue 510 supplemental Linux validation

Review scope: local P1. The independently reviewed published source is
32c2d3ba1507d193bb24b5b45ecdbe4b93a5d11e6e1c070815a02159d07cabd41f
against 32c0d2e0c96cc2d1e5cf1b73e0172f13987921c75978d78a0cb51071207f0c0d2b.
The supplemental branch starts at 3222abb0f1b427 after #473.
It changes tests and evidence only. This is a local review record. No PR
or upstream sign-off. See REVIEW.md for the prior fixes and dependency
review. Compression reuse (#519) remains deferred.

## Measurements

Linux x86-64 Docker Sandbox, Rust 1.85.1, SQLite, no mount in the workload.
Build with the release command in README.md in four independent target
directories. The original dispatch change compares benchfinal510-a72
with final510-a72. The worker change compares base510-dec29 with
gate510-dec29. Full IDs and SHA-256 hashes are in the data. Neither
comparison attributes the intervening changes on main to #510.

Run from a fresh scratch output directory each time, with P the absolute
path to this folder. Use A and B for the corresponding release CLI files,
X and Y for their source IDs. First substitute A and X for B and Y, then
use both builds. Retain each result.json separately. The worker experiment
uses three simultaneous lanes, one pair per lane in AB, BA, AB order,
recorded as A,B. The CLI experiment uses the same orders serially.

    timeout 295 python3 -B "$P/steady.py" "$A" "$B" "$X" "$Y"
    gcc -O2 -fPIC -shared "$P/count.c" -o count.so
    gcc -O2 -Wall -Werror "$P/peak.c" -o peak
    ln "$A" cliA
    ln "$B" cliB
    python3 -B "$P/startup.py" "$PWD/cliA" "$PWD/cliB" "$X" "$Y" "$PWD/count.so" "$PWD/peak"

Use a scratch folder on the same filesystem for the hard links.
For the CLI baseline use cliA for both arguments. Compare the output
digests between groups. Keep these binaries private to the build task.

### Worker retention

validation.json noise and run store 12 fresh workers. Each performed
1,200 alternating 64 KiB writes to one path followed by 1,200 reads.
All responses within the read phase were identical, including across
builds. Every export matched the expected final content. Worker RSS
was sampled after each operation, grouped into medians of 100. Peak
is lifetime VmHWM. Tail delta compares calls 901-1200 with 601-900.
Values below are medians across three workers in MiB.

| Phase | Peak A / B | Idle 10 s A / B | Tail delta A / B |
| --- | --- | --- | --- |
| Write | 36.68 / 36.24 | 34.89 / 34.29 | +0.43 / +1.12 |
| Read | 40.12 / 39.63 | 39.69 / 33.36 | 0.00 / -0.78 |

No sustained rise on the fixed read workload in any candidate run.
Writes add history even on one path. Candidate write tails rose by
0.62, 2.18 and 1.12 MiB. The two baseline-only group medians were
+1.04 and +1.42 MiB. This cannot establish indefinitely flat memory
on a growing Store or a general reduction in idle RSS. Parallel lanes
are for memory checks only. Do not treat their durations as throughput.

### CLI startup and dispatch

Use startup.json. The preliminary startnoise and startrun in validation.json
used different length paths and inherited the Python process high-water
mark. Discard those RSS numbers. The corrected run uses equal length
paths and a small C parent for ten separate wait4 samples. Eighty timed
calls per fresh home, plus one separately instrumented allocation run.
All output digests matched. glibc request counts exclude inlined work.

| Command | Elapsed change / AA spread | CPU change / AA spread | Peak MiB A / B | Requests A / B |
| --- | --- | --- | --- | --- |
| --help | -10.0% / 7.0% | -9.9% / 9.1% | 7.13 / 6.94 | 214 / 214 |
| project list --json | +4.7% / 8.9% | +5.1% / 11.1% | 9.38 / 9.38 | 169 / 165 |

No repeatable timing regression established. Shared host load varied,
so no general speedup claim. Dispatch allocated 18,930 vs 18,882 bytes.
See ../layerfs-project-510-copy for nine direct copy comparisons and
../layerfs-project-510-fuse for the real mount runs. 256 of 257 previously
failing cases passed with FUSE, including one isolated pass. The remaining
seccomp listener refusal also occurred on the parent. The eight other
baseline failures are outside that comparison.

## Independent findings and retests

S2 resolved on 122ffbf7b81d2ed94b8d4676370999f79faafb19d8da895d28d432a6453f28187b.
A monitor panic left the diagnostic waiting on a lock without a deadline.
Shadowing pg_stat_activity caused a 9 s timeout on #510. The parent failed
promptly. Qualifying the view, setting a monitor statement timeout and
signalling even on unwind fixed the test and standalone probe. A forced
monitor query error now fails promptly in both. PostgreSQL 17.12 passed
46 tests plus 20 repetitions of the affected test. A stop at store.snapshot
returned Cancelled and confirmed release, then fresh and absent flags
worked on the same handle. The parent returned Uncertain and stayed
unusable. A PostgreSQL 15.18 fixture setup failed, so no claim for 15.

A second test hang occurred during the full live repeat at default
parallelism. The unchanged stalled-authentication test waited in accept
after the diagnostic finished. The run was stopped at 115 s. The reviewed
test-only correction 1260e35f50b55eff65fb16c99505e7a92ae493e24f9764dc5514b6f534c100e1fe
checks the queued connection with a nonblocking accept after return and
still requires EOF, Unknown and the original timing bounds.

At default parallelism this exposed a missing connection under contention
(45 passed, one explicit failure). With four test threads all 46 passed
20 times. The final reviewed change moves this server-free fixture into
the existing diagnostic program, preserving the 120 ms deadline and the
one-second return check. The numeric address does not use DNS. No new
test executable or product code.

Final tested tree before the review record:
12f00b0ac314910e1a07d2387e9d7ac8e8216b49db793608f26b8fa4b86e191ab5.
On Rust 1.85.1 in the Linux Sandbox with a private PostgreSQL 17.12 server,
JIT off and a scratch home, run the test binaries from the persistence crate.

- Run diagnostic with --exact connection::tcp_peer_that_stalls_authentication_is_bounded_and_closed
  and postgresql_diagnostic with --exact audit::cancellation_signal_without_deadline_releases_backend_work_and_snapshot.
  Each passed 100 times, four concurrent processes per test in 25 rounds,
  with a 20 s per-process timeout.
- Run both complete programs together 20 times with 115 s per program.
  diagnostic passed 63/63 each time. postgresql_diagnostic with
  --test-threads=4 passed 45/45 each time. The latter also passed once
  with default parallelism. The trust fixture skips four subcases.
- Run postgresql_diagnostic --test-threads=4 --nocapture with a fresh
  SCRAM primary with self-signed TLS and amcheck, a separate database
  without amcheck and a physical streaming standby. Set the primary,
  MISSING and REPLICA variants of LAYERFS_TEST_POSTGRES_URL as in the
  fixture. All 45 passed with no NOT_RUN notices, including wrong password
  and certificate rejection. Servers stopped after each run.

The independent reviewer found no further blocker in either test fix.
This record covers #510 and the two tests only. The larger maintainer
stress matrix, PostgreSQL 15 setup, remote latency, native macOS/NFS
and the blocked seccomp case remain outside the verified results.
The prior full workspace run and comparison are in REVIEW.md. No new
full-workspace green result is claimed.
